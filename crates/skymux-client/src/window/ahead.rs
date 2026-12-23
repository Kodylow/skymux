//! Asks for a page's files before the browser does.
//!
//! When the browser opens a page of a site for the first time, the relay says which files the front
//! page of that site needs. This module asks the sites for them over connections that only this
//! device can read, and keeps the answers until the browser wants them. A file is asked for without
//! cookies. If the browser has cookies for it, the answer is only handed over if a shared cache
//! could do so. It never is if it depends on anything that the browser's own request says
//! differently.
//!
//! The link is busy with one page at a time, so what shows first has to arrive first. The relay
//! cannot put files in order, because it cannot tell them apart. So the files wait here, sorted, and
//! go out as fast as the link can probably bring the answers.

use super::origins::{pipe, Body, BoxError, Lane, Origins};
use anyhow::{ensure, Context as _, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::body::Frame;
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::http::response;
use hyper::{header, Request, StatusCode};
use serde::Serialize;
use skymux_core::{MuxStream, StreamEvent};
use skymux_proto::ahead::{
    AheadFile, AheadRequest, FileKind, AHEAD_HOST, AHEAD_PORT, MAX_AHEAD_BLOCK_BYTES,
    MAX_AHEAD_FILES,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, oneshot};
use tracing::debug;
use url::Url;

/// Connections to let the relay start. Each costs about 300 bytes.
const EARLY_CONNECTIONS: usize = 6;
/// How long an answer waits for the browser. Slow links take this long for a page.
const KEPT: Duration = Duration::from_secs(60);
/// How long after a page the browser asks for its styles. It finds them at once, but is busy.
const ASKS_WITHIN: Duration = Duration::from_millis(700);
/// Files whose address the browser had, so that it probably still has them. When full, all are
/// forgotten, which costs a few files twice.
const MAX_SEEN: usize = 20_000;

/// Bytes to ask for in the first round trip. Eight connections that were idle carry about 100 KB in
/// it, and a little more than arrives keeps the link busy.
const FIRST_ROUND: u64 = 160 * 1024;
/// After that, how much more than what arrived in the last round trip.
const HEADROOM: u64 = 3;
/// How often to look whether more may go out.
const TICK: Duration = Duration::from_millis(10);
/// Pieces of one answer that wait for the browser.
const HELD_PIECES: usize = 1024;

/// Headers that say which browser it is, or what it would like, the same for every file of a page.
const FROM_PAGE: [&str; 6] = [
    "user-agent",
    "accept-language",
    "accept-encoding",
    "sec-ch-ua",
    "sec-ch-ua-mobile",
    "sec-ch-ua-platform",
];

/// An answer from the site, and the headers it answers.
struct Answer {
    asked: HeaderMap,
    head: response::Parts,
    body: HeldBody,
}

enum Wait {
    /// Still in line. If the browser asks first, it asks the site by itself.
    Queued,
    Asked(oneshot::Receiver<Answer>),
}

struct Waiting {
    /// The page's.
    site: String,
    kind: FileKind,
    answer: Wait,
}

#[derive(Default)]
struct State {
    /// Sites whose front page was looked into.
    sites: HashSet<String>,
    waiting: HashMap<String, Waiting>,
    /// Hosts of each site's stylesheets, which ask for files too.
    style_hosts: HashMap<String, HashSet<String>>,
    seen: HashSet<String>,
}

impl State {
    /// Whether a page of `site`, or one of its stylesheets, sends this request. Any other website
    /// could tell from a quick answer that `site` was opened, so without a referrer it is not.
    fn is_from(&self, site: &str, headers: &HeaderMap) -> bool {
        let referer = headers.get(header::REFERER).and_then(|v| v.to_str().ok());
        let Some(from) = referer.and_then(host_of) else {
            return false;
        };
        let bare = |host: &str| host.strip_prefix("www.").unwrap_or(host).to_string();
        let styles = self.style_hosts.get(site);
        bare(&from) == bare(site) || styles.is_some_and(|hosts| hosts.contains(&from))
    }
}

#[derive(Default)]
pub(super) struct Ahead {
    state: Mutex<State>,
}

/// The page being opened.
struct Page {
    site: String,
    headers: HeaderMap,
    is_mobile: bool,
}

impl Ahead {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Call it when the browser opens a page.
    pub(super) fn page_opened(
        self: &Arc<Self>,
        site: &str,
        headers: &HeaderMap,
        origins: &Arc<Origins>,
    ) {
        // The files of other pages of a site are mostly those the browser already has.
        if !self.state().sites.insert(site.to_string()) {
            return;
        }
        let mobile = headers.get("sec-ch-ua-mobile").is_some_and(|v| v == "?1");
        let agent = headers.get(header::USER_AGENT);
        let agent = agent.and_then(|v| v.to_str().ok()).unwrap_or("");
        let page = Page {
            site: site.to_string(),
            headers: headers.clone(),
            is_mobile: mobile || agent.contains("Mobi"),
        };
        let (ahead, origins) = (self.clone(), origins.clone());
        origins.prepare(site, Lane::Ahead);
        tokio::spawn(async move {
            let page = Arc::new(page);
            for place in 0..EARLY_CONNECTIONS {
                let (origins, page) = (origins.clone(), page.clone());
                tokio::spawn(async move {
                    if let Err(e) = connect_early(&origins, &page, place).await {
                        debug!("no connection ahead: {e:#}");
                    }
                });
            }
            let mut mine = Vec::new();
            if let Err(e) = ahead.ask(&origins, &page, &mut mine).await {
                debug!("not asking ahead: {e:#}");
            }
            tokio::time::sleep(KEPT).await;
            let mut state = ahead.state();
            for url in mine {
                state.waiting.remove(&url);
            }
        });
    }

    /// Call it when all of the page is here. From now on the browser asks for what it needs by
    /// itself, in the right order, and what it leaves was a wrong guess.
    pub(super) fn page_arrived(self: &Arc<Self>, site: &str) {
        self.give_up(site, |file| {
            // The page does not name its fonts.
            file.kind != FileKind::Font && matches!(file.answer, Wait::Queued)
        });
        let (ahead, site) = (self.clone(), site.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(ASKS_WITHIN).await;
            // Browsers hold back scripts and images until the styles are there.
            ahead.give_up(&site, |file| file.kind == FileKind::Style);
        });
    }

    /// Stops the files that `which` is true for.
    fn give_up(&self, site: &str, which: impl Fn(&Waiting) -> bool) {
        let mut state = self.state();
        let before = state.waiting.len();
        state
            .waiting
            .retain(|_, file| file.site != site || !which(file));
        let given_up = before - state.waiting.len();
        debug!(given_up, "the page is here");
    }

    /// The answer to a request of the browser, if it was asked for ahead and fits.
    pub(super) async fn take(
        &self,
        url: &str,
        headers: &HeaderMap,
    ) -> Option<hyper::Response<Body>> {
        let wait = {
            let mut state = self.state();
            if state.seen.len() >= MAX_SEEN {
                state.seen.clear();
            }
            state.seen.insert(url.to_string());
            if !state.is_from(&state.waiting.get(url)?.site, headers) {
                return None;
            }
            state.waiting.remove(url)?.answer
        };
        debug!(
            "WANT {} {}",
            matches!(wait, Wait::Asked(_)),
            &url[8..url.len().min(90)]
        );
        let Wait::Asked(answer) = wait else {
            return None;
        };
        let answer = answer.await.ok()?;
        let fits = answers(&answer, headers);
        debug!(fits, "the browser wants a file that was asked for ahead");
        let mut head = fits.then_some(answer.head)?;
        if headers.contains_key(header::COOKIE) {
            // They were made for someone new, and would replace what the browser has.
            head.headers.remove(header::SET_COOKIE);
        }
        Some(hyper::Response::from_parts(
            head,
            answer.body.boxed_unsync(),
        ))
    }

    /// Asks for the files of a page, the most urgent first. Notes their addresses in `mine`.
    async fn ask(
        &self,
        origins: &Arc<Origins>,
        page: &Arc<Page>,
        mine: &mut Vec<String>,
    ) -> Result<()> {
        let tunnel = origins.pool().open_stream(AHEAD_HOST, AHEAD_PORT).await?;
        let request = AheadRequest::Files {
            site: page.site.clone(),
            mobile: page.is_mobile,
        };
        let (tx, mut blocks) = mpsc::channel(4);
        // Reading goes on while files go out.
        let reading = tokio::spawn(read_blocks(tunnel, request, tx));
        origins.connected(&page.site).await.ok();
        let round_trip = origins.pool().avg_rtt_ms().await.clamp(50.0, 2000.0);
        let mut pace = Pace::new(Duration::from_secs_f64(round_trip / 1000.0));
        let mut queue: VecDeque<AheadFile> = VecDeque::new();
        let mut is_open = true;
        while is_open || !queue.is_empty() {
            tokio::select! {
                block = blocks.recv(), if is_open => match block {
                    Some(files) => {
                        self.enqueue(&page.site, files, &mut queue, mine);
                        for file in &queue {
                            if let Some(host) = host_of(&file.url) {
                                origins.prepare(&host, Lane::Ahead);
                                origins.prepare(&host, Lane::Browser);
                            }
                        }
                    }
                    None => is_open = false,
                },
                () = tokio::time::sleep(TICK), if !queue.is_empty() => {}
            }
            while queue.front().is_some_and(|file| pace.has_room(file.kind)) {
                let Some(file) = queue.pop_front() else { break };
                // Otherwise the browser has asked for it by itself.
                let answer = {
                    let mut state = self.state();
                    let Some(waiting) = state.waiting.get_mut(&file.url) else {
                        continue;
                    };
                    let (tx, rx) = oneshot::channel();
                    waiting.answer = Wait::Asked(rx);
                    tx
                };
                let load = pace.asked(file.kind);
                debug!(
                    "ASK {:?} {}",
                    file.kind,
                    &file.url[8..file.url.len().min(90)]
                );
                spawn_fetch(origins.clone(), page.clone(), file, load, answer);
            }
        }
        reading.await?
    }

    fn enqueue(
        &self,
        site: &str,
        files: Vec<AheadFile>,
        queue: &mut VecDeque<AheadFile>,
        mine: &mut Vec<String>,
    ) {
        let mut state = self.state();
        for file in files {
            let is_new = !state.seen.contains(&file.url) && !state.waiting.contains_key(&file.url);
            if is_new && mine.len() < MAX_AHEAD_FILES {
                if let Some(host) = host_of(&file.url).filter(|_| file.kind == FileKind::Style) {
                    let hosts = state.style_hosts.entry(site.to_string()).or_default();
                    hosts.insert(host);
                }
                let waiting = Waiting {
                    site: site.to_string(),
                    kind: file.kind,
                    answer: Wait::Queued,
                };
                state.waiting.insert(file.url.clone(), waiting);
                mine.push(file.url.clone());
                queue.push_back(file);
            }
        }
        // Keeps the page's own order within each kind.
        queue.make_contiguous().sort_by_key(|file| file.kind);
    }
}

fn host_of(url: &str) -> Option<String> {
    Some(Url::parse(url).ok()?.domain()?.to_string())
}

/// Sends `request`, and whatever follows it, on a stream to the relay.
async fn send(tunnel: &mut MuxStream, request: &impl Serialize, more: &[u8]) -> Result<()> {
    let json = serde_json::to_vec(request)?;
    let len = u32::try_from(json.len())?.to_le_bytes();
    tunnel.send_data(&[&len[..], &json, more].concat()).await
}

async fn read_blocks(
    mut tunnel: MuxStream,
    request: AheadRequest,
    blocks: mpsc::Sender<Vec<AheadFile>>,
) -> Result<()> {
    send(&mut tunnel, &request, &[]).await?;
    let mut unread = Vec::new();
    while let Some(StreamEvent::Data(data)) = tunnel.recv().await {
        unread.extend_from_slice(&data);
        while let Some((len, rest)) = unread.split_first_chunk() {
            let len = u32::from_le_bytes(*len) as usize;
            ensure!(len <= MAX_AHEAD_BLOCK_BYTES, "too much at once");
            let Some(packed) = rest.get(..len) else { break };
            let json = zstd::bulk::decompress(packed, MAX_AHEAD_BLOCK_BYTES)?;
            unread.drain(..4 + len);
            blocks.send(serde_json::from_slice(&json)?).await?;
        }
    }
    Ok(())
}

/// Lets the relay start a connection to the page's next host, and finishes it here.
async fn connect_early(origins: &Arc<Origins>, page: &Page, place: usize) -> Result<()> {
    let hello = origins.early.hello()?;
    let request = AheadRequest::Connect {
        site: page.site.clone(),
        mobile: page.is_mobile,
        place,
        hello_len: hello.bytes.len(),
    };
    let mut tunnel = origins.pool().open_stream(AHEAD_HOST, AHEAD_PORT).await?;
    send(&mut tunnel, &request, &hello.bytes).await?;
    let mut connection = pipe(tunnel);
    let len = connection.read_u8().await.context("no more hosts")?;
    let mut host = vec![0; len.into()];
    connection.read_exact(&mut host).await?;
    let host = String::from_utf8(host)?;
    // The name comes from the relay. TLS checks that the other end is that host, and nothing goes
    // there that the relay could not have asked for itself.
    let url = Url::parse(&format!("https://{host}/"))?;
    ensure!(url.domain() == Some(&host), "not the name of a host");
    origins.adopt(&host, hello, connection);
    Ok(())
}

/// How much may be on its way.
struct Pace {
    started: Instant,
    round_trip: Duration,
    /// What was asked for and has not arrived, as far as anyone can tell.
    expected: Arc<AtomicU64>,
    arrived: Arc<AtomicU64>,
    /// `arrived` at some earlier times, the oldest first.
    history: VecDeque<(Instant, u64)>,
}

impl Pace {
    fn new(round_trip: Duration) -> Self {
        Self {
            started: Instant::now(),
            round_trip,
            expected: Arc::default(),
            arrived: Arc::default(),
            history: VecDeque::new(),
        }
    }

    fn has_room(&mut self, kind: FileKind) -> bool {
        let now = Instant::now();
        let arrived = self.arrived.load(Ordering::Relaxed);
        self.history.push_back((now, arrived));
        while self.history.len() > 1 && now - self.history[0].0 > self.round_trip {
            self.history.pop_front();
        }
        let lately = arrived - self.history[0].1;
        // On a slow link, an image can hold up the text for seconds.
        if kind >= FileKind::Image && lately == 0 {
            return false;
        }
        self.expected.load(Ordering::Relaxed)
            < allowed(self.started.elapsed() < 2 * self.round_trip, lately)
    }

    fn asked(&self, kind: FileKind) -> Load {
        // Typical sizes. Nobody knows the real ones before they arrive.
        let size = match kind {
            FileKind::Style => 12 * 1024,
            FileKind::BlockingScript | FileKind::Script | FileKind::LateScript => 32 * 1024,
            FileKind::Font => 28 * 1024,
            FileKind::Image => 40 * 1024,
        };
        self.expected.fetch_add(size, Ordering::Relaxed);
        Load {
            expected: self.expected.clone(),
            arrived: self.arrived.clone(),
            left: size,
        }
    }
}

/// Bytes that may be on their way, given what arrived in the last round trip.
fn allowed(is_opening: bool, lately: u64) -> u64 {
    // The first answers take a round trip, and a slow link shows after another one.
    let least = if is_opening {
        FIRST_ROUND
    } else {
        FIRST_ROUND / 2
    };
    least.max(lately * HEADROOM)
}

/// Counts one file, also when it never arrives.
struct Load {
    expected: Arc<AtomicU64>,
    arrived: Arc<AtomicU64>,
    left: u64,
}

impl Load {
    fn arrived(&mut self, bytes: usize) {
        self.arrived.fetch_add(bytes as u64, Ordering::Relaxed);
        let known = self.left.min(bytes as u64);
        self.left -= known;
        self.expected.fetch_sub(known, Ordering::Relaxed);
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.expected.fetch_sub(self.left, Ordering::Relaxed);
    }
}

fn spawn_fetch(
    origins: Arc<Origins>,
    page: Arc<Page>,
    file: AheadFile,
    load: Load,
    answer: oneshot::Sender<Answer>,
) {
    tokio::spawn(async move {
        if let Err(e) = fetch(&origins, &page, &file, load, answer).await {
            debug!("a file asked for ahead did not load: {e:#}");
        }
    });
}

async fn fetch(
    origins: &Arc<Origins>,
    page: &Page,
    file: &AheadFile,
    mut load: Load,
    answer: oneshot::Sender<Answer>,
) -> Result<()> {
    let url = Url::parse(&file.url)?;
    let host = url.domain().context("no host")?;
    let is_usual = url.scheme() == "https" && url.port().is_none();
    ensure!(is_usual, "only https on its usual port");
    let headers = headers_for(file, host, page)?;
    let mut request = Request::get(&url[url::Position::BeforePath..url::Position::AfterQuery]);
    if let Some(to) = request.headers_mut() {
        to.clone_from(&headers);
    }
    let empty = Empty::new().map_err(|never| match never {}).boxed_unsync();
    let sent = origins.send(host, Lane::Ahead, request.body(empty)?).await;
    let response = sent.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let (head, mut body) = response.into_parts();
    ensure!(head.status == StatusCode::OK, "not found");
    debug!("GOT {}", &file.url[8..file.url.len().min(90)]);
    let (tx, held) = mpsc::channel(HELD_PIECES);
    let given = answer.send(Answer {
        asked: headers,
        head,
        body: HeldBody(held),
    });
    ensure!(given.is_ok(), "nobody waits for it any more");
    while let Some(frame) = body.frame().await {
        if let Ok(frame) = &frame {
            load.arrived(frame.data_ref().map_or(0, Bytes::len));
        }
        if tx.send(frame).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// What a browser would send for `file`, except cookies.
fn headers_for(file: &AheadFile, host: &str, page: &Page) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for name in FROM_PAGE {
        if let Some(value) = page.headers.get(name) {
            headers.insert(HeaderName::from_static(name), value.clone());
        }
    }
    let (accept, dest, priority) = match file.kind {
        FileKind::Style => ("text/css,*/*;q=0.1", "style", "u=0"),
        FileKind::BlockingScript => ("*/*", "script", "u=1"),
        FileKind::Script => ("*/*", "script", "u=2"),
        FileKind::Font => ("*/*", "font", "u=2"),
        FileKind::Image => (
            "image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8",
            "image",
            "u=4, i",
        ),
        FileKind::LateScript => ("*/*", "script", "u=5"),
    };
    let from = if host == page.site {
        "same-origin"
    } else if site_of(host) == site_of(&page.site) {
        "same-site"
    } else {
        "cross-site"
    };
    let mode = if file.cors { "cors" } else { "no-cors" };
    for (name, value) in [
        ("accept", accept),
        ("sec-fetch-dest", dest),
        ("sec-fetch-mode", mode),
        ("sec-fetch-site", from),
        ("priority", priority),
    ] {
        headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    let origin = format!("https://{}", page.site);
    if file.cors {
        headers.insert(header::ORIGIN, HeaderValue::from_str(&origin)?);
    }
    let referer = HeaderValue::from_str(&format!("{origin}/"))?;
    headers.insert(header::REFERER, referer);
    Ok(headers)
}

/// A guess at the part of a name that one owner has. Only sites that look at where a request comes
/// from see a difference.
fn site_of(host: &str) -> &str {
    let last_two = host.rmatch_indices('.').nth(1);
    last_two.map_or(host, |(at, _)| &host[at + 1..])
}

fn cache_control(head: &response::Parts) -> String {
    let values = head.headers.get_all(header::CACHE_CONTROL).iter();
    let values: Vec<&str> = values.filter_map(|v| v.to_str().ok()).collect();
    values.join(",").to_ascii_lowercase()
}

/// Whether a cache that several people share could keep this answer to a request without cookies.
fn may_be_kept(head: &response::Parts) -> bool {
    let control = cache_control(head);
    let words = || control.split(',').map(str::trim);
    let forbids = ["no-store", "no-cache", "private"];
    let is_forbidden = words().any(|w| forbids.iter().any(|f| w.starts_with(f)));
    let age = |name: &str| {
        let value = words().find_map(|w| w.strip_prefix(name)?.strip_prefix('='))?;
        value.trim_matches('"').parse::<u64>().ok()
    };
    let lasts = match age("s-maxage").or_else(|| age("max-age")) {
        Some(seconds) => seconds > 0,
        // Many sites write a date long ago, or 0, to forbid it.
        None => head.headers.get(header::EXPIRES).is_some_and(|date| {
            let date = date
                .to_str()
                .ok()
                .and_then(|d| httpdate::parse_http_date(d).ok());
            date.is_some_and(|date| date > SystemTime::now())
        }),
    };
    !is_forbidden && lasts
}

/// Whether the site would have given the same answer to the browser's own request.
fn answers(answer: &Answer, wanted: &HeaderMap) -> bool {
    let same = |name: &str| {
        let ours = answer.asked.get_all(name).iter();
        ours.eq(wanted.get_all(name).iter())
    };
    let vary = answer.head.headers.get_all(header::VARY).iter();
    let mut varies = vary.flat_map(|v| v.to_str().unwrap_or("*").split(','));
    // Asks for part of a file, for a new copy, or whether it changed, or shows who the person is.
    let special = [
        "range",
        "authorization",
        "if-none-match",
        "if-modified-since",
        "cache-control",
        "pragma",
    ];
    // Without cookies, the browser asks just what was asked for ahead.
    (!wanted.contains_key(header::COOKIE) || may_be_kept(&answer.head))
        && !special.iter().any(|name| wanted.contains_key(*name))
        && same("origin")
        // Not what a script fetches, which can add headers of its own and expect fresh data.
        && same("sec-fetch-dest")
        && same("sec-fetch-mode")
        && varies.all(|name| {
            let name = name.trim();
            name.is_empty() || name != "*" && same(name)
        })
}

/// The rest of an answer, which is still arriving.
struct HeldBody(mpsc::Receiver<Result<Frame<Bytes>, BoxError>>);

impl hyper::body::Body for HeldBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        self.0.poll_recv(cx)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::window) fn file(url: &str, kind: FileKind) -> AheadFile {
        AheadFile {
            url: url.to_string(),
            kind,
            cors: false,
        }
    }

    impl Ahead {
        /// Asks for one file without a relay to name it.
        pub(in crate::window) fn ask_now(
            &self,
            file: AheadFile,
            site: &str,
            headers: &HeaderMap,
            origins: &Arc<Origins>,
        ) {
            let page = Page {
                site: site.to_string(),
                headers: headers.clone(),
                is_mobile: false,
            };
            let (tx, rx) = oneshot::channel();
            let mut state = self.state();
            let waiting = Waiting {
                site: site.to_string(),
                kind: file.kind,
                answer: Wait::Asked(rx),
            };
            state.waiting.insert(file.url.clone(), waiting);
            let load = Pace::new(Duration::from_millis(100)).asked(file.kind);
            spawn_fetch(origins.clone(), Arc::new(page), file, load, tx);
        }
    }

    fn head(headers: &[(&'static str, &str)]) -> response::Parts {
        let mut response = hyper::Response::new(());
        for (name, value) in headers {
            let value = HeaderValue::from_str(value).unwrap();
            response.headers_mut().append(*name, value);
        }
        response.into_parts().0
    }

    #[test]
    fn only_what_everyone_gets_is_kept() {
        for (control, expected) in [
            ("max-age=60", true),
            ("public, max-age=31536000, immutable", true),
            ("private, max-age=60", false),
            ("max-age=60, no-store", false),
            ("no-cache", false),
            ("max-age=0", false),
            ("max-age=0, s-maxage=60", true),
            ("public", false),
        ] {
            let head = head(&[("cache-control", control)]);
            assert_eq!(may_be_kept(&head), expected, "{control}");
        }
        assert!(!may_be_kept(&head(&[])));
        for (expires, expected) in [
            ("0", false),
            ("Thu, 01 Jan 1970 00:00:00 GMT", false),
            ("Fri, 01 Jan 2100 00:00:00 GMT", true),
        ] {
            let head = head(&[("expires", expires)]);
            assert_eq!(may_be_kept(&head), expected, "{expires}");
        }
    }

    #[test]
    fn an_answer_fits_only_the_request_it_would_have_had() {
        type Headers<'a> = &'a [(&'static str, &'a str)];
        let fits_if = |control: &str, vary: &str, asked: Headers, wanted: Headers| {
            let answer = Answer {
                asked: head(asked).headers,
                head: head(&[("vary", vary), ("cache-control", control)]),
                body: HeldBody(mpsc::channel(1).1),
            };
            answers(&answer, &head(wanted).headers)
        };
        let fits = |vary: &str, asked: Headers, wanted: Headers| {
            fits_if("max-age=60", vary, asked, wanted)
        };
        assert!(fits_if("no-store", "", &[], &[]));
        assert!(!fits_if("no-store", "", &[], &[("cookie", "a=1")]));
        assert!(fits("", &[], &[("cookie", "a=1")]));
        assert!(!fits("Accept, Cookie", &[], &[("cookie", "a=1")]));
        assert!(fits("Accept", &[("accept", "x")], &[("accept", "x")]));
        assert!(!fits("accept", &[("accept", "x")], &[("accept", "y")]));
        assert!(!fits("*", &[], &[]));
        assert!(!fits("", &[], &[("origin", "https://a.example")]));
        assert!(!fits("", &[], &[("authorization", "Bearer x")]));
        assert!(!fits("", &[], &[("if-none-match", "x")]));
    }

    #[test]
    fn a_slow_link_is_not_flooded() {
        // The first round trip brings nothing on any link.
        assert_eq!(allowed(true, 0), FIRST_ROUND);
        // Then 27 KB in a round trip is what a link of 0.36 Mbps carries.
        assert!(allowed(false, 27 * 1024) < FIRST_ROUND);
        assert!(allowed(false, 400 * 1024) >= 800 * 1024);
        let mut pace = Pace::new(Duration::from_secs(600));
        assert!(pace.has_room(FileKind::Script));
        assert!(!pace.has_room(FileKind::Image));
    }

    #[test]
    fn a_file_counts_until_it_has_arrived() {
        let pace = Pace::new(Duration::from_millis(100));
        let mut first = pace.asked(FileKind::Script);
        let second = pace.asked(FileKind::Style);
        first.arrived(100 * 1024);
        let expected = || pace.expected.load(Ordering::Relaxed);
        assert_eq!(expected(), 12 * 1024);
        drop(second);
        assert_eq!(expected(), 0);
        drop(first);
        assert_eq!(expected(), 0);
        assert_eq!(pace.arrived.load(Ordering::Relaxed), 100 * 1024);
    }
}
