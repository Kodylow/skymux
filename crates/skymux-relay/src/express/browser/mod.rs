//! Runs a page's scripts, for pages that show nothing without them.
//!
//! Every page gets a headless Chromium (the `chrome-headless-shell` build) of its own, which lives a few seconds and is then killed, so
//! nothing passes from one page or person to another. The browser has no network (see [`jail`]).
//! It asks this module for each thing the page wants, and the module loads it the way it loads
//! everything else: through the egress policy, and with no cookies of the reader's.

mod cdp;
mod jail;
#[cfg(test)]
mod tests;

use crate::config::RelayConfig;
use crate::express::answers::{sought_word, ENOUGH_MENTIONS};
use crate::express::loader::{BrowserRequest, Loader, Response};
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use cdp::{Commands, Messages};
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use jail::{Jailed, BROWSER_BYTES};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::{info, warn};
use url::Url;

/// How long a page may take to open.
const LOAD_TIME: Duration = Duration::from_secs(8);
/// How long it may keep changing after that before it is taken as it is.
const CHANGING_TIME: Duration = Duration::from_secs(4);
/// A page that has asked for nothing for this long is taken to be finished.
const QUIET_TIME: Duration = Duration::from_millis(500);
/// A page with less text than this may still be starting, so it gets longer.
const ENOUGH_CHARS: u64 = 600;
/// How long a page with little text must stay the same, and load nothing, to be taken as finished.
const SHORT_PAGE_TIME: Duration = Duration::from_millis(1500);
/// Counts the text of a page that is not hidden, inside its web components too.
const COUNT_TEXT: &str = "(function count(node) {
    if (node.nodeType === 3) {
        if (word) mentions += node.data.toLowerCase().split(word).length - 1;
        return node.data.trim().length;
    }
    if (/^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE)$/.test(node.nodeName)) return 0;
    if (node.nodeType === 1 && getComputedStyle(node).display === 'none') return 0;
    let sum = node.shadowRoot ? count(node.shadowRoot) : 0;
    for (const child of node.childNodes) sum += count(child);
    return sum;
})(document.body || document)";

/// A script that counts the page's text. The answer to a search for `word` counts as short until it
/// shows results.
fn count_text(word: Option<&str>) -> String {
    let word = json!(word);
    let short = ENOUGH_CHARS - 1;
    format!(
        "{{ const word = {word}; let mentions = 0; const length = {COUNT_TEXT};
        word && mentions < {ENOUGH_MENTIONS} ? Math.min(length, {short}) : length }}"
    )
}

/// The same while an answer is still outstanding. Some never come, such as a wait for chat messages.
const STALLED_TIME: Duration = Duration::from_millis(2500);
/// For what a page loads only once it is scrolled to.
const SCROLL_TIME: Duration = Duration::from_secs(2);
const SCROLL_HEIGHT: u32 = 6000;
const COMMAND_TIME: Duration = Duration::from_secs(5);
/// For all of it. Leaves time to send what the page shows without scripts instead.
const RENDER_TIME: Duration = Duration::from_secs(12);
/// How long a page waits for its turn. After that it opens without Express.
const QUEUE_TIME: Duration = Duration::from_secs(4);

const MAX_REQUESTS: usize = 400;
/// The rest wait. With the size limit per file, this bounds what the relay holds for a page.
const MAX_PARALLEL_REQUESTS: usize = 8;
/// What a page may send and receive.
const MAX_LOADED_BYTES: usize = 32 * 1024 * 1024;

/// Hosts that only measure or advertise. Skipping them saves the relay time and changes nothing
/// the reader sees.
const UNWANTED_HOSTS: [&str; 16] = [
    "google-analytics.com",
    "googletagmanager.com",
    "googletagservices.com",
    "googlesyndication.com",
    "doubleclick.net",
    "facebook.net",
    "scorecardresearch.com",
    "chartbeat.com",
    "hotjar.com",
    "segment.com",
    "segment.io",
    "amazon-adsystem.com",
    "adnxs.com",
    "criteo.com",
    "taboola.com",
    "outbrain.com",
];

/// Endings of sound and video that scripts load piece by piece. No copy of a page can play them.
const MEDIA: [&str; 9] = [
    ".m3u8", ".mpd", ".ts", ".m4s", ".mp4", ".webm", ".mp3", ".m4a", ".aac",
];

/// Stands in for every image while the page loads. The real ones are fetched afterwards.
const EMPTY_GIF: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

const FLAGS: [&str; 17] = [
    "--headless",
    "--remote-debugging-pipe",
    // Chromium's own sandbox needs privileges that a relay may lack. The jail replaces it.
    "--no-sandbox",
    "--no-zygote",
    "--in-process-gpu",
    "--disable-gpu",
    "--disable-dev-shm-usage",
    "--disable-extensions",
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-breakpad",
    "--no-first-run",
    "--hide-scrollbars",
    "--mute-audio",
    "--renderer-process-limit=1",
    "--disable-features=IsolateOrigins,site-per-process,Translate,MediaRouter",
    // The browser holds one page and no cookies of anyone's, and answers come from the relay, so
    // there is nothing for one site to steal from another.
    "--disable-web-security",
];

/// Browsers that may run at once: one per 512 MB of memory, at least one, at most one per core.
static TURNS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let by_memory = usize::try_from(memory_limit() / BROWSER_BYTES).unwrap_or(cores);
    Arc::new(Semaphore::new(by_memory.clamp(1, cores)))
});

/// What this machine or container may use, or 0 when that is unknown.
fn memory_limit() -> u64 {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let machine = read("/proc/meminfo")
        .split_whitespace()
        .nth(1)
        .and_then(|kb| kb.parse::<u64>().ok())
        .map_or(0, |kb| kb * 1024);
    let container = read("/sys/fs/cgroup/memory.max").trim().parse();
    container.unwrap_or(machine).min(machine)
}

/// A page after its scripts have run.
pub(super) struct Rendered {
    pub(super) html: String,
    /// Where the page ended up. Scripts can move to another address.
    pub(super) url: Url,
}

/// Check that `express_browser` starts, is confined and runs scripts, and take it out of the settings
/// if not. Call this once, before the relay starts. It also reads the browser from disk, so that the
/// first page does not have to wait for that.
pub async fn prepare(mut config: RelayConfig) -> RelayConfig {
    let Some(program) = &config.express_browser else {
        return config;
    };
    match check(program).await {
        Ok(()) => info!("Express can run scripts"),
        Err(e) => {
            warn!(
                "Express cannot run scripts, so pages that need them open directly: {e:#}. \
                 It needs chrome-headless-shell, because a full Chromium does not start without \
                 opening a socket"
            );
            config.express_browser = None;
        }
    }
    config
}

async fn check(program: &Path) -> Result<()> {
    let mut browser = Browser::start(program).await?;
    let sum = browser.evaluate("20 + 22", None).await?;
    if sum != 42 {
        bail!("the browser answered {sum}");
    }
    Ok(())
}

/// Run the scripts of `page`, which was loaded from `url`. They choose what `loader` loads, so it
/// must be one [for scripts](Loader::for_scripts).
pub(super) async fn render(
    program: &Path,
    url: &Url,
    page: Response,
    loader: &Loader,
) -> Result<Rendered> {
    let turn = tokio::time::timeout(QUEUE_TIME, TURNS.clone().acquire_owned());
    let _turn = turn.await.context("other pages are waiting")??;
    let render = async {
        let mut browser = Browser::start(program).await?;
        browser.show(url, page, loader).await?;
        browser.snapshot().await
    };
    let rendered = tokio::time::timeout(RENDER_TIME, render).await;
    rendered.context("the page took too long")?
}

struct Browser {
    /// First, so that it is ended before the pipes close. It would crash while closing down.
    _jailed: Jailed,
    commands: Commands,
    messages: Messages,
}

impl Browser {
    async fn start(program: &Path) -> Result<Self> {
        let (their_commands, commands) = std::io::pipe()?;
        let (answers, their_answers) = std::io::pipe()?;
        let folder = new_folder()?;
        let profile = format!("--user-data-dir={}", folder.display());
        let args: Vec<_> = FLAGS
            .map(String::from)
            .into_iter()
            .chain([profile])
            .collect();
        let jailed = {
            let program = program.to_path_buf();
            tokio::task::spawn_blocking(move || {
                Jailed::start(&program, &args, folder, their_commands, their_answers)
            })
            .await??
        };
        let mut browser = Self {
            commands: Commands::new(commands)?,
            messages: Messages::new(answers)?,
            _jailed: jailed,
        };
        // A private window, which keeps what it loads in memory.
        let private = browser
            .call("Target.createBrowserContext", json!({}))
            .await?;
        let private = &private["browserContextId"];
        let target = json!({ "url": "about:blank", "browserContextId": private });
        let target = browser.call("Target.createTarget", target).await?;
        let attach = json!({ "targetId": target["targetId"], "flatten": true });
        let session = browser.call("Target.attachToTarget", attach).await?;
        let session = session["sessionId"].as_str().context("no session")?;
        browser.commands.session = Some(session.to_string());
        Ok(browser)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let answer = async {
            let id = self.commands.send(method, params).await?;
            self.messages.answer(id).await
        };
        tokio::time::timeout(COMMAND_TIME, answer)
            .await
            .context("the browser did not answer")?
    }

    /// The value of a script, in the page itself or in the world with id `context`.
    async fn evaluate(&mut self, script: &str, context: Option<&Value>) -> Result<Value> {
        let mut params = json!({ "expression": script, "returnByValue": true });
        if let Some(context) = context {
            params["contextId"] = context.clone();
        }
        let mut answer = self.call("Runtime.evaluate", params).await?;
        if let Some(problem) = answer.get("exceptionDetails") {
            bail!("a script failed: {problem}");
        }
        Ok(answer["result"]["value"].take())
    }

    /// Load the page and wait until it has settled, first as it opens and then scrolled through.
    async fn show(&mut self, url: &Url, page: Response, loader: &Loader) -> Result<()> {
        let mobile = loader.user_agent().contains("Mobi");
        let screen = |height: u32| {
            let width = if mobile { 412 } else { 1280 };
            json!({ "width": width, "height": height, "deviceScaleFactor": 1, "mobile": mobile })
        };
        let agent = json!({
            "userAgent": loader.user_agent(),
            "acceptLanguage": loader.accept_language(),
        });
        if !loader.user_agent().is_empty() {
            self.call("Emulation.setUserAgentOverride", agent).await?;
        }
        let set_screen = "Emulation.setDeviceMetricsOverride";
        self.call(set_screen, screen(915)).await?;
        self.call("Page.enable", json!({})).await?;
        let everything = json!({ "patterns": [{ "urlPattern": "*" }] });
        self.call("Fetch.enable", everything).await?;

        let mut visit = Visit {
            browser: self,
            loader,
            count_text: count_text(sought_word(url).as_deref()),
            first: Some((url.clone(), page)),
            main_frame: None,
            requests: 0,
            bytes: 0,
        };
        let go = json!({ "url": url.as_str() });
        visit.browser.commands.send("Page.navigate", go).await?;
        visit.settle(LOAD_TIME, false).await?;
        let scrolled = screen(SCROLL_HEIGHT);
        visit.browser.commands.send(set_screen, scrolled).await?;
        visit.settle(SCROLL_TIME, true).await
    }

    async fn snapshot(&mut self) -> Result<Rendered> {
        let tree = self.call("Page.getFrameTree", json!({})).await?;
        let world = json!({ "frameId": tree["frameTree"]["frame"]["id"] });
        let world = self.call("Page.createIsolatedWorld", world).await?;
        let context = &world["executionContextId"];
        let script = include_str!("snapshot.js");
        let page = self.evaluate(script, Some(context)).await?;
        let text = |name: &str| page[name].as_str().context("the page sent no copy");
        Ok(Rendered {
            html: text("html")?.to_string(),
            url: Url::parse(text("url")?)?,
        })
    }
}

fn new_folder() -> Result<PathBuf> {
    let mut id = [0u8; 8];
    if SystemRandom::new().fill(&mut id).is_err() {
        bail!("no random numbers available");
    }
    let name = format!("skymux-express-{:016x}", u64::from_ne_bytes(id));
    Ok(std::env::temp_dir().join(name))
}

/// Answers a page's requests while it loads.
struct Visit<'a> {
    browser: &'a mut Browser,
    loader: &'a Loader,
    /// The script that counts its text.
    count_text: String,
    /// The page itself, which is already here.
    first: Option<(Url, Response)>,
    main_frame: Option<String>,
    requests: usize,
    bytes: usize,
}

impl Visit<'_> {
    /// Serve the page until it is quiet, or until `limit` has passed.
    async fn settle(&mut self, limit: Duration, mut loaded: bool) -> Result<()> {
        let end = Instant::now() + limit;
        let scrolling = loaded;
        let mut deadline = end;
        let mut quiet_since = Instant::now();
        let mut counting = None;
        let mut text = (0, Instant::now());
        // When the page last asked for something or got it.
        let mut last_load = Instant::now();
        let mut waiting = VecDeque::new();
        let mut loading = FuturesUnordered::new();
        loop {
            while loading.len() < MAX_PARALLEL_REQUESTS {
                let Some((id, request)) = waiting.pop_front() else {
                    break;
                };
                let loader = self.loader.clone();
                loading.push(async move { (id, loader.load_for_browser(request).await) });
            }
            let until = match (loaded, loading.is_empty()) {
                _ if counting.is_some() => end,
                (true, true) => deadline.min(quiet_since + QUIET_TIME),
                (true, false) => deadline.min(quiet_since + STALLED_TIME),
                _ => deadline,
            };
            tokio::select! {
                () = tokio::time::sleep_until(until) => {
                    if scrolling || Instant::now() >= end {
                        return Ok(());
                    }
                    let count = json!({ "expression": self.count_text, "returnByValue": true });
                    let commands = &mut self.browser.commands;
                    counting = Some(commands.send("Runtime.evaluate", count).await?);
                }
                Some((id, response)) = loading.next(), if !loading.is_empty() => {
                    quiet_since = Instant::now();
                    last_load = quiet_since;
                    self.answer(id, response).await?;
                }
                message = self.browser.messages.next() => {
                    let message = message?;
                    if message["method"] == "Fetch.requestPaused" {
                        tracing::debug!("DIAG asks {} {}", message["params"]["requestId"], message["params"]["request"]["url"].as_str().unwrap_or("").chars().take(200).collect::<String>());
                    }
                    if counting.is_some_and(|id| message["id"] == id) {
                        counting = None;
                        let count = message["result"]["result"]["value"].as_u64().unwrap_or(0);
                        if count != text.0 {
                            text = (count, Instant::now());
                        }
                        // Many small files can come one after the other before any text does.
                        let steady = loading.is_empty()
                            && text.1.max(last_load).elapsed() >= SHORT_PAGE_TIME;
                        if count >= ENOUGH_CHARS || (count > 0 && steady) {
                            return Ok(());
                        }
                        quiet_since = Instant::now();
                        deadline = end.min(quiet_since + QUIET_TIME);
                        continue;
                    }
                    match message["method"].as_str() {
                        Some("Page.domContentEventFired") => {
                            loaded = true;
                            quiet_since = Instant::now();
                            deadline = deadline.min(quiet_since + CHANGING_TIME);
                        }
                        Some("Fetch.requestPaused") => {
                            quiet_since = Instant::now();
                            last_load = quiet_since;
                            let params = &message["params"];
                            let id = params["requestId"].as_str().unwrap_or("").to_string();
                            match self.decide(params) {
                                Decision::Load(request) => waiting.push_back((id, request)),
                                Decision::Give(response) => {
                                    self.answer(id, Some(*response)).await?;
                                }
                                Decision::GiveImage => self.give_image(id).await?,
                                Decision::Refuse => self.answer(id, None).await?,
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn decide(&mut self, params: &Value) -> Decision {
        let kind = params["resourceType"].as_str().unwrap_or("");
        let frame = params["frameId"].as_str();
        let request = &params["request"];
        let Ok(url) = Url::parse(request["url"].as_str().unwrap_or("")) else {
            return Decision::Refuse;
        };
        match kind {
            "Image" => return Decision::GiveImage,
            "Document" => {
                if let Some((_, page)) = self.first.take() {
                    self.main_frame = frame.map(str::to_string);
                    return Decision::Give(Box::new(page));
                }
                // Embedded pages are not part of the copy.
                if frame != self.main_frame.as_deref() {
                    return Decision::Refuse;
                }
            }
            "Script" | "Stylesheet" | "XHR" | "Fetch" | "Other" => {}
            // Fonts, media, pings and the like.
            _ => return Decision::Refuse,
        }
        self.requests += 1;
        let host = url.host_str().unwrap_or("");
        let unwanted = UNWANTED_HOSTS.iter().any(|unwanted| {
            let rest = host.strip_suffix(unwanted);
            rest.is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        });
        let headers = request["headers"].as_object().into_iter().flatten();
        let request = BrowserRequest {
            method: request["method"].as_str().unwrap_or("GET").to_string(),
            url,
            headers: headers
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect(),
            body: request["postData"].as_str().unwrap_or("").into(),
        };
        let headers = request.headers.iter().map(|(k, v)| k.len() + v.len());
        self.bytes += request.url.as_str().len() + headers.sum::<usize>() + request.body.len();
        let path = request.url.path().to_ascii_lowercase();
        let unwanted = unwanted || MEDIA.iter().any(|ending| path.ends_with(ending));
        if unwanted || self.requests > MAX_REQUESTS || self.bytes > MAX_LOADED_BYTES {
            return Decision::Refuse;
        }
        Decision::Load(request)
    }

    /// Hand over a response, or say that there is none.
    async fn answer(&mut self, id: String, response: Option<Response>) -> Result<()> {
        let commands = &mut self.browser.commands;
        let Some(response) = response else {
            tracing::debug!("DIAG no answer {id}");
            let refusal = json!({ "requestId": id, "errorReason": "Failed" });
            commands.send("Fetch.failRequest", refusal).await?;
            return Ok(());
        };
        self.bytes += response.body.len();
        if response.status >= 400 { tracing::debug!("DIAG {id} status {} {}", response.status, String::from_utf8_lossy(&response.body[..response.body.len().min(200)])); }
        let headers: Vec<_> = response
            .head
            .headers()
            .filter(|(name, value)| !is_about_transfer(name) && value.is_ascii())
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect();
        let params = json!({
            "requestId": id,
            "responseCode": response.status,
            "responseHeaders": headers,
            "body": BASE64.encode(&response.body),
        });
        commands.send("Fetch.fulfillRequest", params).await?;
        Ok(())
    }

    async fn give_image(&mut self, id: String) -> Result<()> {
        let params = json!({
            "requestId": id,
            "responseCode": 200,
            "responseHeaders": [{ "name": "Content-Type", "value": "image/gif" }],
            "body": EMPTY_GIF,
        });
        let commands = &mut self.browser.commands;
        commands.send("Fetch.fulfillRequest", params).await?;
        Ok(())
    }
}

enum Decision {
    Load(BrowserRequest),
    Give(Box<Response>),
    GiveImage,
    Refuse,
}

/// Headers that described the response on its way here, and policies meant for a real visit, which
/// could stop the page from being copied.
fn is_about_transfer(name: &str) -> bool {
    [
        "content-length",
        "content-encoding",
        "transfer-encoding",
        "connection",
        "content-security-policy",
        "x-frame-options",
    ]
    .iter()
    .any(|n| name.eq_ignore_ascii_case(n))
}
