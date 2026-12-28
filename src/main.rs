use std::{env, fs::File, io::Cursor, thread, time::Duration};

use anyhow::{Context, Result, bail};
use epub_builder::{EpubBuilder, EpubContent, EpubVersion, ReferenceType, ZipCommand};
use http::Uri;
use indicatif::{ProgressBar, ProgressStyle};
use ureq::{Agent, unversioned::multipart::Form};

use crate::fetch::Fetcher;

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
        "fetch" => run_fetch(&args, &agent),
        "send" => run_send(&args, &agent),
        _ => {
            eprintln!("Unknown command: {command}");
            print_usage(&args[0]);
            std::process::exit(1);
        }
    }
}

fn run_fetch(args: &[String], agent: &Agent) {
    let mut opts = getopts::Options::new();
    opts.optflag("h", "help", "print this help menu");

    opts.optopt(
        "i",
        "interval-ms",
        "Initial chapter interval in milliseconds (default 900)",
        "MS",
    );
    opts.optopt(
        "d",
        "retry-delay-secs",
        "Initial HTTP 429 retry delay in seconds (default 30)",
        "SECS",
    );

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

    let positive = |name: &str, default: u64| match matches.opt_get_default(name, default) {
        Ok(n) if n > 0 => n,
        _ => {
            eprintln!("--{name} must be a positive integer");
            std::process::exit(1);
        }
    };
    let interval = Duration::from_millis(positive("interval-ms", 900));
    let retry_delay = Duration::from_secs(positive("retry-delay-secs", 30));

    if matches.free.is_empty() {
        eprintln!("Error: Missing URL for fetch command");
        std::process::exit(1);
    }

    let mut failed = false;
    for url in &matches.free {
        let mut fetcher = Fetcher {
            agent,
            bar: &ProgressBar::new_spinner(),
            interval,
            retry_delay,
        };

        if let Err(e) = process_book(url, &mut fetcher) {
            eprintln!("Failed to process {url}: {e:#}");
            failed = true;
        }
    }
    if failed {
        std::process::exit(1);
    }
}

fn run_send(args: &[String], agent: &Agent) {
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
        if let Err(e) = send_to_bookdrop(agent, file, &key, kepubify, kindlegen) {
            eprintln!("Failed to send {file}: {e}");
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

fn send_to_bookdrop(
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

    let response_result = agent
        .post("https://bookdrop.cc/upload")
        .header("X-Requested-With", "XMLHttpRequest")
        .config()
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .send(form)
        .context("bookdrop upload failed");

    let mut response = match response_result {
        Ok(resp) => resp,
        Err(e) => {
            let error_msg = e.to_string();
            // The bookdrop server sends a malformed 100-continue response *after* receiving the body.
            // ureq strictly crashes on this, but the file was actually uploaded.
            if error_msg.contains("received headers with 100-continue response") {
                println!(
                    "Successfully sent to Bookdrop! (Note: Server returned a malformed HTTP response, but upload is complete)"
                );
                return Ok(());
            }
            return Err(e).context("Failed to send request to Djazz");
        }
    };

    let status = response.status();
    let body = response.body_mut().read_to_string()?;

    if !status.is_success() {
        bail!("bookdrop returned {status}: {body}")
    }

    println!("Successfully sent to Bookdrop: {body}");

    Ok(())
}

fn process_book(url: &str, fetcher: &mut Fetcher) -> Result<()> {
    let uri: Uri = url.parse().context("Invalid URL")?;
    match uri.host() {
        Some("czbooks.net") => {
            process_book_with_provider::<fetch::czbooksnet::CzBooksProvider>(&uri, fetcher)
        }
        _ => bail!("Unsupported domain: {uri}"),
    }
}

fn process_book_with_provider<P: fetch::Provider>(uri: &Uri, fetcher: &mut Fetcher) -> Result<()> {
    let mut book = EpubBuilder::new(ZipCommand::new()?)?;
    book.epub_version(EpubVersion::V33);
    let info: fetch::BookInfo = fetcher.process::<P::Link>(uri)?.try_into()?;

    book.add_author(info.author);
    let title = info.title;
    book.set_title(title.clone());
    let links = info.links;

    fetcher.bar.set_length(links.len() as u64);
    fetcher.bar.set_style(
        ProgressStyle::default_bar()
            .template(
                "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} ({eta}) {msg}",
            )?
            .progress_chars("#>-"),
    );
    fetcher.bar.set_message(format!("Processing {title}"));

    for (i, item) in links.iter().enumerate() {
        thread::sleep(fetcher.interval);
        let content: fetch::ChapterInfo = fetcher
            .process::<P::Chapter>(item)
            .and_then(TryInto::try_into)
            .with_context(|| {
                fetcher.bar.finish_and_clear();
                format!("Failed to process chapter {item}")
            })?;
        let (chapter_title, xhtml) = render_chapter(&title, &content);

        book.add_content(
            EpubContent::new(format!("{i}.xhtml"), Cursor::new(xhtml))
                .title(chapter_title)
                .reftype(ReferenceType::Text),
        )?;
        fetcher.bar.inc(1);
    }

    fetcher.bar.finish_with_message("Done");
    book.inline_toc();

    let mut output_file = File::create(format!("{title}.epub"))?;
    book.generate(&mut output_file)?;

    Ok(())
}

fn render_chapter<'a>(book: &str, chapter: &'a fetch::ChapterInfo) -> (&'a str, String) {
    fn escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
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
