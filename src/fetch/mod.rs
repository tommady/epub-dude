use anyhow::{Result, bail};
use html5ever::{
    tendril::{ByteTendril, ReadExt},
    tokenizer::{BufferQueue, TokenSink, Tokenizer, TokenizerOpts},
};
use http::Uri;
use indicatif::ProgressBar;
use ureq::{Agent, BodyReader};

use std::{thread, time::Duration};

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

pub struct Fetcher<'a> {
    pub agent: &'a Agent,
    pub bar: &'a ProgressBar,
    pub interval: Duration,
    pub retry_delay: Duration,
}

impl Fetcher<'_> {
    pub fn process<T: Default + TokenSink<Handle = ()>>(&mut self, path: &Uri) -> Result<T> {
        let mut resp = self.fetch_with_backoff(path, thread::sleep)?;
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

    fn fetch_with_backoff(
        &mut self,
        path: &Uri,
        mut sleep: impl FnMut(Duration),
    ) -> Result<BodyReader<'static>> {
        const MAX_RETRIES: u32 = 3;
        let mut retries = 0;

        loop {
            let status = match self.agent.get(path).call() {
                Ok(resp) => return Ok(resp.into_body().into_reader()),
                Err(ureq::Error::StatusCode(status)) => status,
                Err(e) => return Err(e.into()),
            };

            let base = match status {
                429 => {
                    let cap = Duration::from_secs(5).max(self.interval);
                    self.interval = (self.interval * 2).min(cap);
                    self.retry_delay
                }
                408 | 500 | 502..=504 => Duration::from_secs(3),
                _ => return Err(ureq::Error::StatusCode(status).into()),
            };

            if retries == MAX_RETRIES {
                bail!("HTTP {status} after {retries} retries")
            }

            let delay = base.saturating_mul(2_u32.pow(retries)).max(self.interval);
            retries += 1;

            self.bar.suspend(|| {
                eprintln!("HTTP {status} for {path}. Retry {retries}/{MAX_RETRIES} in {delay:.0?}");
            });

            sleep(delay);
        }
    }
}
