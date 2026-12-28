use std::{env, fs::File, io::Cursor, thread, time::Duration};

use anyhow::{Context, Result, bail};
use core::time;
use epub_builder::{EpubBuilder, EpubContent, EpubVersion, ReferenceType, TocElement, ZipCommand};
use html5ever::{
    tendril::{ByteTendril, ReadExt},
    tokenizer::{BufferQueue, TokenSink, Tokenizer, TokenizerOpts},
};
use http::Uri;
use indicatif::{ProgressBar, ProgressStyle};
use ureq::{Agent, BodyReader, unversioned::multipart::Form};

mod fetch;

fn main() {
    let args: Vec<String> = env::args().collect();
    let agent = Agent::new_with_defaults();

    if args.len() < 2 {
        print_usage(&args[0]);
        return;
    }

    let command = &args[1];

    match command.as_str() {
        "fetch" => {
            let mut opts = getopts::Options::new();
            opts.optflag("h", "help", "print this help menu");

            let matches = match opts.parse(&args[2..]) {
                Ok(m) => m,
                Err(f) => {
                    eprintln!("{f}");
                    std::process::exit(1);
                }
            };

            if matches.opt_present("h") {
                let brief = format!("Usage: {} fetch [options] <URL>...", args[0]);
                print!("{}", opts.usage(&brief));
                return;
            }

            if matches.free.is_empty() {
                eprintln!("Error: Missing URL for fetch command");
                std::process::exit(1);
            }

            let mut failed = false;
            for url in &matches.free {
                if let Err(e) = process_book(url, &agent) {
                    eprintln!("Failed to process {url}: {e:#}");
                    failed = true;
                }
            }
            if failed {
                std::process::exit(1);
            }
        }
        "send" => {
            let mut opts = getopts::Options::new();
            opts.optflag("h", "help", "print this help menu");
            opts.optopt("k", "key", "4-character key for send.djazz.se", "KEY");
            opts.optflag("", "no-kepubify", "disable Kepubify conversion (Kobo only)");
            opts.optflag(
                "",
                "no-kindlegen",
                "disable KindleGen conversion (Kindle only)",
            );

            let matches = match opts.parse(&args[2..]) {
                Ok(m) => m,
                Err(f) => {
                    eprintln!("{f}");
                    std::process::exit(1);
                }
            };

            if matches.opt_present("h") {
                let brief = format!("Usage: {} send [options] <FILE.epub>...", args[0]);
                print!("{}", opts.usage(&brief));
                return;
            }

            let Some(key) = matches.opt_str("k") else {
                eprintln!("Error: -k/--key is required for the send command");
                std::process::exit(1);
            };

            if matches.free.is_empty() {
                eprintln!("Error: Missing file path for send command");
                std::process::exit(1);
            }

            let kepubify = !matches.opt_present("no-kepubify");
            let kindlegen = !matches.opt_present("no-kindlegen");

            for file in &matches.free {
                if let Err(e) = send_to_djazz(&agent, file, &key, kepubify, kindlegen) {
                    eprintln!("Failed to send {file}: {e}");
                }
            }
        }
        _ => {
            eprintln!("Unknown command: {command}");
            print_usage(&args[0]);
            std::process::exit(1);
        }
    }
}

fn print_usage(program: &str) {
    println!("Usage: {program} <command> [args]...");
    println!();
    println!("Commands:");
    println!("  fetch <URL>...    Fetch a book from a supported URL and build an epub");
    println!(
        "  send [options] <FILE.epub>...  Send an existing epub to a Kobo/Kindle using send.djazz.se"
    );
    println!();
    println!("Run `{program} <command> --help` for more information on a command.");
}

fn send_to_djazz(
    agent: &Agent,
    epub_path: &str,
    key: &str,
    kepubify: bool,
    kindlegen: bool,
) -> Result<()> {
    println!("Sending {epub_path} to Djazz (key: {key})...");

    let mut form = Form::new().text("key", key);

    if kepubify {
        form = form.text("kepubify", "on"); // Kobo conversion
    }

    if kindlegen {
        form = form.text("kindlegen", "on"); // Kindle conversion
    }

    let form = form
        .file("file", epub_path)
        .context("Failed to attach file to multipart form")?;

    let response_result = agent.post("https://send.djazz.se/upload").send(form);

    let mut response = match response_result {
        Ok(resp) => resp,
        Err(e) => {
            let error_msg = e.to_string();
            // The djazz server sends a malformed 100-continue response *after* receiving the body.
            // ureq strictly crashes on this, but the file was actually uploaded.
            if error_msg.contains("received headers with 100-continue response") {
                println!(
                    "Successfully sent to Djazz! (Note: Server returned a malformed HTTP response, but upload is complete)"
                );
                return Ok(());
            }
            return Err(e).context("Failed to send request to Djazz");
        }
    };

    let status = response.status();
    let body = response.body_mut().read_to_string()?;

    if status == http::StatusCode::OK {
        println!("Successfully sent to Djazz: {body}");
    } else {
        eprintln!("Failed to send to Djazz (Status {status}): {body}");
    }

    Ok(())
}

fn process_book(url: &str, agent: &Agent) -> Result<()> {
    let uri: Uri = url.parse().context("Invalid URL")?;
    match uri.host() {
        Some("czbooks.net") => {
            process_book_with_provider::<fetch::czbooksnet::CzBooksProvider>(&uri, agent)
        }
        _ => bail!("Unsupported domain: {uri}"),
    }
}

fn process_book_with_provider<P: fetch::Provider>(uri: &Uri, agent: &Agent) -> Result<()> {
    let mut book = EpubBuilder::new(ZipCommand::new()?)?;

    book.epub_version(EpubVersion::V33);

    let bar = ProgressBar::new_spinner();
    let mut fetcher = fetch::Fetcher {
        agent,
        bar: &bar,
        interval: Duration::from_millis(900),
    };
    let info: fetch::BookInfo = process::<P::Link>(agent, uri)?.try_into()?;

    book.add_author(info.author);
    let title = info.title;
    book.set_title(title.clone());
    let links = info.links;

    bar.set_length(links.len() as u64);
    bar.set_style(
        ProgressStyle::default_bar()
            .template(
                "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} ({eta}) {msg}",
            )?
            .progress_chars("#>-"),
    );
    bar.set_message(format!("Processing {title}"));

    for (i, item) in links.iter().enumerate() {
        thread::sleep(fetcher.interval);
        let content: fetch::ChapterInfo = fetcher
            .process::<P::Chapter>(item)
            .and_then(TryInto::try_into)
            .with_context(|| {
                bar.finish_and_clear();
                format!("Failed to process chapter {item}")
            })?;
        let (chapter_title, xhtml) = render_chapter(&title, &content);

        book.add_content(
            EpubContent::new(format!("{i}.xhtml"), Cursor::new(xhtml))
                .title(chapter_title)
                .reftype(ReferenceType::Text)
                .child(TocElement::new(format!("{i}.xhtml#1"), chapter_title)),
        )?;
        bar.inc(1);
    }

    bar.finish_with_message("Done");
    book.inline_toc();

    let mut output_file = File::create(format!("{title}.epub"))?;
    book.generate(&mut output_file)?;

    Ok(())
}

fn process<T: Default + TokenSink<Handle = ()>>(agent: &Agent, path: &Uri) -> Result<T> {
    let mut resp = fetch_with_backoff(agent, path)?;
    let mut chunk = ByteTendril::new();

    resp.read_to_tendril(&mut chunk)?;

    let input = BufferQueue::default();
    input.push_back(
        chunk
            .try_reinterpret()
            .map_err(|e| anyhow::Error::msg(format!("invalid UTF-8 at {path}: {e:?}")))?,
    );

    let sinker = T::default();
    let tok = Tokenizer::new(sinker, TokenizerOpts::default());
    let _ = tok.feed(&input);
    tok.end();

    Ok(tok.sink)
}

fn fetch_with_backoff(agent: &Agent, path: &Uri) -> Result<BodyReader<'static>> {
    let mut retries = 3;
    let mut delay = time::Duration::from_secs(3);

    loop {
        match agent.get(path).call() {
            Ok(resp) => {
                thread::sleep(time::Duration::from_millis(900));
                return Ok(resp.into_body().into_reader());
            }
            Err(ureq::Error::StatusCode(400..=499)) if retries > 0 => {
                thread::sleep(delay);
                delay *= 3;
                retries -= 1;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn render_chapter<'a>(book: &str, chapter: &'a fetch::ChapterInfo) -> (&'a str, String) {
    fn escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt")
    }

    let heading = chapter.title.trim();
    let title = heading
        .strip_prefix(book)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(heading);
    let text = chapter.text.trim_matches('\n');
    let text = match text.split_once('\n') {
        Some((first, rest)) if first.trim() == title || first.trim() == heading => {
            rest.trim_start_matches('\n')
        }
        _ => text,
    };
    let escaped = escape(title);
    let body = escape(text)
        .replace("\n\n", "</p><p>")
        .replace('\n', "<br />");
    let xhtml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
        <html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
        <head><title>{escaped}</title></head>
        <body><h1>{escaped}</h1><p>{body}</p></body>
        </html>"#
    );

    (title, xhtml)
}
