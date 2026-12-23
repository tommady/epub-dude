use html5ever::tokenizer::TokenSink;
use http::Uri;

pub mod czbooksnet;

pub trait Provider {
    type Link: Default + TokenSink<Handle = ()> + TryInto<BookInfo, Error = anyhow::Error>;
    type Chapter: Default + TokenSink<Handle = ()> + TryInto<ChapterInfo, Error = anyhow::Error>;
}

pub struct BookInfo {
    pub author: String,
    pub title: String,
    pub links: Vec<Uri>,
}

pub struct ChapterInfo {
    pub title: String,
    pub text: String,
}
