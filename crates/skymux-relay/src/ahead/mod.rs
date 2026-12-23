//! Asking ahead for a device that is about to open a page. Here on the ground it takes a few
//! milliseconds to find out what the front page of a site needs, so the device can ask for it, and
//! finish connecting to other hosts, before the page has even reached it. The wire format is in
//! `skymux_proto::ahead`.
//!
//! Nothing is kept for longer than one page takes to load, and nothing is shared between people:
//! otherwise someone could tell from the time an answer takes which sites others have opened.

mod files;
mod hello;

use crate::edge::OriginFetcher;
use crate::express::cpu::on_cpu;
use crate::express::html::decode;
use crate::express::loader::Loader;
use crate::owner::Owner;
use crate::session::RelayStream;
use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use files::Found;
use futures_util::StreamExt;
use skymux_proto::ahead::{
    AheadFile, AheadRequest, FileKind, MAX_AHEAD_BLOCK_BYTES, MAX_AHEAD_HOSTS,
    MAX_AHEAD_REQUEST_BYTES, MAX_HELLO_BYTES,
};
use skymux_proto::flow::Received;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Semaphore};
use url::Url;

/// A page that takes longer than this has reached the device before the answer would.
const DEADLINE: Duration = Duration::from_secs(8);
/// How long the requests for one page may be apart.
const KEPT: Duration = Duration::from_secs(15);
const MAX_SITES: usize = 256;
/// Pages one person can open at once, so that nobody can use up all of [`MAX_SITES`].
const MAX_SITES_PER_OWNER: usize = 8;
/// Pages to load at the same time, each of which may take a few megabytes.
static LOADING: Semaphore = Semaphore::const_new(32);
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CSS_BYTES: usize = 1024 * 1024;
const MAX_STYLESHEETS: usize = 6;
const ZSTD_LEVEL: i32 = 12;

/// Sites answer phones and computers differently. Which browser it is stays on the device.
const PHONE: &str = "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) \
                     Chrome/143.0.0.0 Mobile Safari/537.36";
const COMPUTER: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
                        Chrome/143.0.0.0 Safari/537.36";

/// What is known about a page so far. Both lists only grow.
#[derive(Default)]
struct Page {
    files: Vec<AheadFile>,
    /// Where they are, without the site itself.
    hosts: Vec<String>,
    done: bool,
}

struct Site {
    page: watch::Receiver<Page>,
    owner: Owner,
    since: Instant,
}

/// By session, name and whether it is for a phone.
type SiteKey = (u64, String, bool);

static SITES: LazyLock<Mutex<HashMap<SiteKey, Site>>> = LazyLock::new(Mutex::default);

fn sites() -> MutexGuard<'static, HashMap<SiteKey, Site>> {
    SITES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A connection to make for the device.
pub(crate) struct Connection {
    pub(crate) host: String,
    /// What to send there first.
    pub(crate) hello: Vec<u8>,
}

/// Answers one request. Returns the connection that the stream should carry from now on, if any.
pub(crate) async fn answer(
    stream: &RelayStream,
    session: u64,
    owner: Owner,
    origin: &OriginFetcher,
) -> Result<Option<Connection>> {
    let mut input = Input {
        stream,
        unread: Vec::new(),
    };
    let len = input.take(4).await?;
    let len = u32::from_le_bytes(len.as_slice().try_into()?) as usize;
    ensure!(len <= MAX_AHEAD_REQUEST_BYTES, "request too long");
    match serde_json::from_slice(&input.take(len).await?)? {
        AheadRequest::Files { site, mobile } => {
            let page = open((session, site, mobile), owner, origin)?;
            send_files(stream, page).await?;
            Ok(None)
        }
        AheadRequest::Connect {
            site,
            mobile,
            place,
            hello_len,
        } => {
            ensure!(hello_len <= MAX_HELLO_BYTES, "hello too long");
            ensure!(place < MAX_AHEAD_HOSTS, "no page needs that many hosts");
            let hello = input.take(hello_len).await?;
            ensure!(input.unread.is_empty(), "more than a hello");
            let mut page = open((session, site, mobile), owner, origin)?;
            let page = page.wait_for(|p| p.done || p.hosts.len() > place).await?;
            let Some(host) = page.hosts.get(place).cloned() else {
                return Ok(None);
            };
            drop(page);
            let hello = hello::with_server_name(&hello, &host).context("not a client hello")?;
            Ok(Some(Connection { host, hello }))
        }
    }
}

/// Reads fields of known length from a stream.
struct Input<'a> {
    stream: &'a RelayStream,
    unread: Vec<u8>,
}

impl Input<'_> {
    async fn take(&mut self, len: usize) -> Result<Vec<u8>> {
        while self.unread.len() < len {
            let received = tokio::time::timeout(DEADLINE, self.stream.recv.next()).await?;
            let Some(Received::Data(data)) = received else {
                bail!("the request broke off");
            };
            self.unread.extend_from_slice(&data);
            self.stream.open_window();
        }
        let rest = self.unread.split_off(len);
        Ok(std::mem::replace(&mut self.unread, rest))
    }
}

/// Joins the others that wait for this page, or starts loading it.
fn open(key: SiteKey, owner: Owner, origin: &OriginFetcher) -> Result<watch::Receiver<Page>> {
    let mut sites = sites();
    sites.retain(|_, site| site.since.elapsed() < KEPT);
    if let Some(site) = sites.get(&key) {
        return Ok(site.page.clone());
    }
    let theirs = sites.values().filter(|site| site.owner == owner).count();
    ensure!(
        sites.len() < MAX_SITES && theirs < MAX_SITES_PER_OWNER,
        "too many pages at once"
    );
    let name = &key.1;
    let url = Url::parse(&format!("https://{name}/"))?;
    ensure!(url.domain() == Some(name), "not the name of a site");
    let (tx, rx) = watch::channel(Page::default());
    let agent = if key.2 { PHONE } else { COMPUTER };
    let loader = Loader {
        origin: origin.clone(),
        headers: [
            ("User-Agent", agent),
            ("Accept", "text/html,application/xhtml+xml,*/*;q=0.8"),
            ("Accept-Language", "en-US,en;q=0.9"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .to_vec(),
    };
    let since = Instant::now();
    let page = rx.clone();
    sites.insert(key, Site { page, owner, since });
    drop(sites);
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::timeout(DEADLINE, look_into(url, loader, &tx)) => {}
            // Only the list above still waits for it.
            () = abandoned(&tx) => {}
        }
        tx.send_modify(|page| page.done = true);
    });
    Ok(rx)
}

/// Returns once nobody has been waiting for a while.
async fn abandoned(page: &watch::Sender<Page>) {
    let mut idle = 0;
    while idle < 3 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        idle = if page.receiver_count() > 1 {
            0
        } else {
            idle + 1
        };
    }
}

async fn look_into(url: Url, loader: Loader, page: &watch::Sender<Page>) -> Option<()> {
    let _place = LOADING.acquire().await.ok()?;
    let site = url.domain()?.to_string();
    // Experiment: the right answer.
    if let Ok(path) = std::env::var("SKYMUX_RIGHT") {
        let text = std::fs::read_to_string(path).ok()?;
        let mut found = Found::default();
        found.files = serde_json::from_str(&text).ok()?;
        publish(page, &found, &site, None);
        return Some(());
    }
    let (url, resp) = loader.load(url, MAX_PAGE_BYTES).await.ok()?;
    let content_type = resp.header("content-type").to_string();
    if resp.status != 200 || !content_type.contains("html") {
        return None;
    }
    let address = url.clone();
    let reading = on_cpu(move || {
        let html = decode(&resp.body, &content_type);
        files::in_page(&html, &address)
    });
    let mut found = reading.await?;
    // The page is there, not at the name that was asked for.
    let moved_to = url.domain().map(str::to_string);
    publish(page, &found, &site, moved_to);

    let sheets = found.files.iter().filter(|f| f.kind == FileKind::Style);
    let sheets = sheets.filter_map(|f| Url::parse(&f.url).ok());
    let sheets: Vec<Url> = sheets.take(MAX_STYLESHEETS).collect();
    let load = |url: Url| {
        let loader = loader.clone();
        async move { (url.clone(), loader.load_part(url, MAX_CSS_BYTES).await) }
    };
    let mut loading = futures_util::stream::iter(sheets)
        .map(load)
        .buffer_unordered(MAX_STYLESHEETS);
    while let Some((url, sheet)) = loading.next().await {
        let Some(sheet) = sheet else { continue };
        found = on_cpu(move || {
            files::in_styles(&String::from_utf8_lossy(&sheet.body), &url, &mut found);
            found
        })
        .await?;
        publish(page, &found, &site, None);
    }
    Some(())
}

/// Shows what was found to everyone who waits for it.
fn publish(page: &watch::Sender<Page>, found: &Found, site: &str, first: Option<String>) {
    let mut by_need: Vec<&AheadFile> = found.files.iter().collect();
    by_need.sort_by_key(|file| file.kind);
    let of_files = by_need.iter().filter_map(|file| {
        let url = Url::parse(&file.url).ok()?;
        url.domain().map(str::to_string)
    });
    let hosts = first.into_iter().chain(of_files);
    let hosts: Vec<String> = hosts.chain(found.hosts.iter().cloned()).collect();
    page.send_modify(|page| {
        let new = &found.files[page.files.len()..];
        page.files.extend_from_slice(new);
        for host in hosts {
            if page.hosts.len() < MAX_AHEAD_HOSTS && host != site && !page.hosts.contains(&host) {
                page.hosts.push(host);
            }
        }
    });
}

async fn send_files(stream: &RelayStream, mut page: watch::Receiver<Page>) -> Result<()> {
    let mut sent = 0;
    loop {
        let (new, done) = {
            let page = page.wait_for(|p| p.done || p.files.len() > sent).await?;
            (page.files[sent..].to_vec(), page.done)
        };
        if !new.is_empty() {
            sent += new.len();
            let json = serde_json::to_vec(&new)?;
            ensure!(json.len() <= MAX_AHEAD_BLOCK_BYTES, "too many files");
            let packed = zstd::bulk::compress(&json, ZSTD_LEVEL)?;
            let len = u32::try_from(packed.len())?.to_le_bytes();
            stream.send.ready().await;
            stream
                .send
                .write(Bytes::from([&len[..], &packed].concat()))?;
        } else if done {
            return Ok(());
        }
    }
}

/// The start of a stream that carries a connection to `host`.
pub(crate) fn announcement(host: &str) -> Option<Bytes> {
    let len = u8::try_from(host.len()).ok()?;
    Some(Bytes::from([&[len], host.as_bytes()].concat()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_keep_their_places() {
        let address = Url::parse("https://www.a.example/").unwrap();
        let html = "<img src=//i.example/a.png><script src=//s.example/a.js></script>\
                    <link rel=preconnect href=//p.example><script src=/own.js></script>\
                    <link rel=stylesheet href=//c.example/a.css>";
        let mut found = files::in_page(html, &address);
        let (tx, rx) = watch::channel(Page::default());
        publish(&tx, &found, "a.example", Some("www.a.example".to_string()));
        let expected = [
            "www.a.example",
            "c.example",
            "s.example",
            "i.example",
            "p.example",
        ];
        assert_eq!(rx.borrow().hosts, expected);

        let css = "@import '//d.example/b.css'; @font-face{src:url(//f.example/f.woff2)}";
        files::in_styles(css, &address, &mut found);
        publish(&tx, &found, "a.example", None);
        assert_eq!(rx.borrow().hosts[..5], expected);
        assert_eq!(rx.borrow().hosts[5..], ["d.example", "f.example"]);
        assert_eq!(rx.borrow().files.len(), 6);
    }
}
