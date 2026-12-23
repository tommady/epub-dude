use super::{BookInfo, ChapterInfo, Provider};

use anyhow::{Result, ensure};
use html5ever::tokenizer::{
    Tag,
    TagKind::{EndTag, StartTag},
    Token, TokenSink, TokenSinkResult,
    states::RawKind,
};
use http::Uri;

use std::cell::{Cell, RefCell};

pub struct CzBooksProvider;

impl Provider for CzBooksProvider {
    type Link = LinksSink;
    type Chapter = ChapterSink;
}

#[derive(Default)]
pub struct ChapterSink {
    detail_depth: Cell<usize>,
    in_title: Cell<bool>,
    content_depth: Cell<usize>,
    in_script: Cell<bool>,
    after_break: Cell<bool>,
    title: RefCell<String>,
    text: RefCell<String>,
}

impl TryFrom<ChapterSink> for ChapterInfo {
    type Error = anyhow::Error;

    fn try_from(sink: ChapterSink) -> Result<Self> {
        let title = sink.title.into_inner();
        let text = sink.text.into_inner();
        ensure!(!title.trim().is_empty(), "missing chapter title");
        ensure!(!text.trim().is_empty(), "empty chapter content");

        Ok(Self { title, text })
    }
}

#[derive(Default, Clone, Copy)]
enum Field {
    #[default]
    Outside,
    Title,
    SpanTitle,
    Author,
    AuthorLink,
    Chapters,
}

#[derive(Default)]
pub struct LinksSink {
    info_depth: Cell<usize>,
    field: Cell<Field>,
    links: RefCell<Vec<Result<Uri>>>,
    author: RefCell<String>,
    title: RefCell<String>,
}

impl TryFrom<LinksSink> for BookInfo {
    type Error = anyhow::Error;

    fn try_from(sink: LinksSink) -> Result<Self> {
        let author = sink.author.into_inner();
        let title = sink.title.into_inner();
        let links = sink.links.into_inner();
        ensure!(!author.trim().is_empty(), "missing book author");
        ensure!(!title.trim().is_empty(), "missing book title");
        ensure!(!links.is_empty(), "no chapter links found");

        Ok(Self {
            author,
            title,
            links: links.into_iter().collect::<Result<_>>()?,
        })
    }
}

impl TokenSink for ChapterSink {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        if let Token::TagToken(tag) = &token {
            track_div(tag, "chapter-detail", &self.detail_depth);
            if self.detail_depth.get() > 0 {
                track_div(tag, "content", &self.content_depth);
            }
        }
        let in_content = self.content_depth.get() > 0;

        match token {
            Token::TagToken(tag) => match (tag.kind, tag.name.as_ref()) {
                (StartTag, "script") => {
                    self.in_script.set(true);
                    return TokenSinkResult::RawData(RawKind::ScriptData);
                }
                (StartTag, "style") => {
                    self.in_script.set(true);
                    return TokenSinkResult::RawData(RawKind::Rawtext);
                }
                (EndTag, "script" | "style") => self.in_script.set(false),
                (StartTag, "h1" | "div")
                    if self.detail_depth.get() > 0 && !in_content && has_class(&tag, "name") =>
                {
                    self.in_title.set(true);
                }
                (EndTag, "h1" | "div") if self.in_title.get() => self.in_title.set(false),
                (StartTag, "br") | (EndTag, "p") if in_content => {
                    self.text
                        .borrow_mut()
                        .push_str(if tag.kind == EndTag { "\n\n" } else { "\n" });
                    self.after_break.set(true);
                }
                _ => {}
            },
            Token::CharacterTokens(text) if !self.in_script.get() => {
                if self.in_title.get() {
                    self.title.borrow_mut().push_str(&text);
                } else if in_content {
                    let text = if self.after_break.replace(false) {
                        text.strip_prefix('\n').unwrap_or(&text)
                    } else {
                        &text
                    };
                    self.text.borrow_mut().push_str(text);
                }
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

impl TokenSink for LinksSink {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        use Field::{Author, AuthorLink, Chapters, Outside, SpanTitle, Title};

        if let Token::TagToken(tag) = &token {
            track_div(tag, "info", &self.info_depth);
        }
        let in_info = self.info_depth.get() > 0;

        match token {
            Token::TagToken(tag) => match (self.field.get(), tag.kind, tag.name.as_ref()) {
                (_, StartTag, "script") => return TokenSinkResult::RawData(RawKind::ScriptData),
                (_, StartTag, "style") => return TokenSinkResult::RawData(RawKind::Rawtext),
                (Outside, StartTag, "h1") if in_info && has_class(&tag, "title") => {
                    self.field.set(Title);
                }
                (Outside, StartTag, "span")
                    if in_info && has_class(&tag, "title") && self.title.borrow().is_empty() =>
                {
                    self.field.set(SpanTitle);
                }
                (Outside, StartTag, "span") if in_info && has_class(&tag, "author") => {
                    self.field.set(Author);
                }
                (Author, StartTag, "a") => self.field.set(AuthorLink),
                (Outside, StartTag, "ul") if attr(&tag, "id") == Some("chapter-list") => {
                    self.field.set(Chapters);
                }
                (Chapters, StartTag, "a") => {
                    if let Some(href) = attr(&tag, "href") {
                        self.links.borrow_mut().push(chapter_uri(href));
                    }
                }
                (Title, EndTag, "h1")
                | (SpanTitle | Author, EndTag, "span")
                | (AuthorLink, EndTag, "a")
                | (Chapters, EndTag, "ul") => self.field.set(Outside),
                _ => {}
            },
            Token::CharacterTokens(text) => match self.field.get() {
                Title | SpanTitle => self.title.borrow_mut().push_str(&text),
                AuthorLink => self.author.borrow_mut().push_str(&text),
                _ => {}
            },
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

fn attr<'a>(tag: &'a Tag, name: &str) -> Option<&'a str> {
    tag.attrs
        .iter()
        .find(|a| a.name.local.as_ref() == name)
        .map(|a| a.value.as_ref())
}

fn has_class(tag: &Tag, class: &str) -> bool {
    attr(tag, "class").is_some_and(|s| s.split_ascii_whitespace().any(|c| c == class))
}

fn track_div(tag: &Tag, class: &str, depth: &Cell<usize>) {
    if tag.name.as_ref() == "div" {
        match tag.kind {
            StartTag if depth.get() > 0 || has_class(tag, class) => depth.set(depth.get() + 1),
            EndTag if depth.get() > 0 => depth.set(depth.get() - 1),
            _ => {}
        }
    }
}

fn chapter_uri(href: &str) -> Result<Uri> {
    let href = href.trim();
    let path = href
        .strip_prefix("//czbooks.net")
        .or_else(|| href.strip_prefix("https://czbooks.net"))
        .unwrap_or(href);

    ensure!(path.starts_with("/n/"), "unexpected chapter link: {href}");
    Ok(format!("https://czbooks.net{path}").parse()?)
}
