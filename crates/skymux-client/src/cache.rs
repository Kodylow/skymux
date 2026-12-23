//! Response cache for the opt-in 1-RTT edge gateway (RFC 9111).
//!
//! One cache serves everyone using this client, including other devices in Cabin Hub mode, so it
//! behaves as a *shared* cache: `private` and `Set-Cookie` responses are never stored.

use bytes::Bytes;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::watch;

const MAX_LIFETIME: Duration = Duration::from_secs(86_400);
/// Cap on the guessed lifetime of responses that carry only `Last-Modified` (RFC 9111 §4.2.2).
const MAX_HEURISTIC_LIFETIME: Duration = Duration::from_secs(3_600);
const MIN_STALE_WINDOW: Duration = Duration::from_secs(30);

/// Total response bytes kept. An iOS network extension is killed at about 50 MB in all.
const MAX_CACHE_BYTES: usize = if cfg!(any(target_os = "ios", target_os = "android")) {
    16 * 1024 * 1024
} else {
    64 * 1024 * 1024
};
const MAX_UNSHAREABLE_KEYS: usize = 1024;

pub(crate) type Headers = [(String, String)];

/// What a request allows the cache to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheMode {
    /// Answer from the cache when possible.
    Use,
    /// Ask the origin whether the stored copy is still current (a browser reload).
    Revalidate,
    /// Neither read nor write the cache.
    Bypass,
}

impl CacheMode {
    pub(crate) fn for_request(method: &str, headers: &Headers, has_body: bool) -> Self {
        if method != "GET" || has_body {
            return Self::Bypass;
        }
        let mut mode = Self::Use;
        for (name, value) in headers {
            match name.to_ascii_lowercase().as_str() {
                "cache-control" | "pragma" => {
                    for (directive, arg) in directives(value) {
                        match directive.as_str() {
                            "no-store" => return Self::Bypass,
                            "no-cache" => mode = Self::Revalidate,
                            "max-age" if arg.as_deref() == Some("0") => mode = Self::Revalidate,
                            _ => {}
                        }
                    }
                }
                name if !is_impersonal(name) => return Self::Bypass,
                _ => {}
            }
        }
        mode
    }
}

/// How a complete response may be stored and reused.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Policy {
    /// Time from now during which the response is served without contacting the origin.
    fresh: Duration,
    /// Further time during which it is served at once while a refresh runs in the background.
    stale: Duration,
    /// May stand in for the origin when the origin cannot be reached.
    serve_on_error: bool,
    /// Age the response already had when it arrived here.
    initial_age: Duration,
    /// Request headers this response depends on, in lower case.
    vary: Vec<String>,
    etag: Option<String>,
    last_modified: Option<String>,
}

impl Policy {
    /// `None` when the response must not be stored, or storing it could never help.
    fn for_response(raw: &[u8], now: SystemTime) -> Option<Self> {
        let (head, body) = split_response(raw)?;
        let head = std::str::from_utf8(head).ok()?;
        let mut lines = head.split("\r\n");
        if lines.next()?.split(' ').nth(1) != Some("200") {
            return None;
        }

        let mut length = None;
        let (mut max_age, mut shared_max_age, mut swr) = (None, None, None);
        let (mut no_cache, mut must_revalidate) = (false, false);
        let (mut date, mut expires) = (None, None);
        let mut policy = Self {
            fresh: Duration::ZERO,
            stale: Duration::ZERO,
            serve_on_error: false,
            initial_age: Duration::ZERO,
            vary: Vec::new(),
            etag: None,
            last_modified: None,
        };
        for (name, value) in lines.filter_map(|l| l.split_once(':')) {
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => length = value.parse::<usize>().ok(),
                "set-cookie" => return None,
                "age" => policy.initial_age = seconds(value).unwrap_or_default(),
                "date" => date = httpdate::parse_http_date(value).ok(),
                // An unparseable date such as "0" or "-1" means "already expired".
                "expires" => {
                    expires =
                        Some(httpdate::parse_http_date(value).unwrap_or(SystemTime::UNIX_EPOCH));
                }
                "etag" => policy.etag = Some(value.to_string()),
                "last-modified" => policy.last_modified = Some(value.to_string()),
                "vary" => {
                    for field in value.split(',').map(|f| f.trim().to_ascii_lowercase()) {
                        match field.as_str() {
                            "*" => return None,
                            // The relay never forwards Accept-Encoding, so it cannot matter.
                            "" | "accept-encoding" => {}
                            _ => policy.vary.push(field),
                        }
                    }
                }
                "cache-control" => {
                    for (directive, arg) in directives(value) {
                        // An invalid lifetime counts as zero, the safe reading.
                        let secs = || Some(arg.as_deref().and_then(seconds).unwrap_or_default());
                        match directive.as_str() {
                            "no-store" | "private" => return None,
                            "no-cache" => no_cache = true,
                            "must-revalidate" | "proxy-revalidate" => must_revalidate = true,
                            "max-age" => max_age = secs(),
                            // Meant for CDNs the site can purge. Never extends a lifetime here.
                            "s-maxage" => {
                                shared_max_age = secs();
                                must_revalidate = true;
                            }
                            "stale-while-revalidate" => swr = secs(),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        // A missing or wrong length may mean a cut-off body, which must not be replayed.
        if length != Some(body.len()) {
            return None;
        }

        let since = |earlier: Option<SystemTime>| {
            earlier.and_then(|t| date.unwrap_or(now).duration_since(t).ok())
        };
        let explicit = match (max_age, shared_max_age) {
            (Some(own), Some(shared)) => Some(own.min(shared)),
            (Some(own), None) => Some(own),
            (None, Some(_)) => Some(Duration::ZERO),
            (None, None) => expires.map(|at| {
                at.duration_since(date.unwrap_or(now))
                    .unwrap_or(Duration::ZERO)
            }),
        };
        let lifetime = if no_cache {
            Duration::ZERO
        } else {
            explicit
                .unwrap_or_else(|| {
                    let modified = policy.last_modified.as_deref();
                    let modified = modified.and_then(|v| httpdate::parse_http_date(v).ok());
                    since(modified)
                        .map(|age| (age / 10).min(MAX_HEURISTIC_LIFETIME))
                        .unwrap_or_default()
                })
                .min(MAX_LIFETIME)
        };
        policy.fresh = lifetime.saturating_sub(policy.initial_age);
        policy.serve_on_error = !no_cache && !must_revalidate;
        policy.stale = match swr {
            _ if !policy.serve_on_error => Duration::ZERO,
            Some(window) => window.min(MAX_LIFETIME),
            // Default grace period for sites that set a lifetime of their own choosing.
            None if explicit.is_some() && !policy.fresh.is_zero() => policy
                .fresh
                .max(MIN_STALE_WINDOW.saturating_sub(policy.fresh)),
            None => Duration::ZERO,
        };

        let can_validate = policy.etag.is_some() || policy.last_modified.is_some();
        (can_validate || !(policy.fresh + policy.stale).is_zero()).then_some(policy)
    }
}

/// A stored response, ready to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredResponse {
    /// The complete response, without any `Age` header.
    raw: Bytes,
    age: Duration,
    etag: Option<String>,
    last_modified: Option<String>,
    serve_on_error: bool,
}

impl StoredResponse {
    /// The response as two buffers to write in order. The first carries an up-to-date `Age`, so a
    /// browser's own cache does not restart the clock on a response that is already old.
    pub(crate) fn wire_parts(&self) -> (Bytes, Bytes) {
        let secs = self.age.as_secs();
        if secs == 0 {
            return (Bytes::new(), self.raw.clone());
        }
        let status_end = find(&self.raw, b"\r\n").map_or(0, |i| i + 2);
        let mut start = self.raw[..status_end].to_vec();
        start.extend_from_slice(format!("Age: {secs}\r\n").as_bytes());
        (start.into(), self.raw.slice(status_end..))
    }

    pub(crate) fn serve_on_error(&self) -> bool {
        self.serve_on_error
    }

    /// Turn a request into one that asks only whether this response is still current. Returns
    /// false, leaving the request alone, when the origin gave nothing to compare.
    pub(crate) fn make_conditional(&self, headers: &mut Vec<(String, String)>) -> bool {
        if self.etag.is_none() && self.last_modified.is_none() {
            return false;
        }
        headers.retain(|(name, _)| !is_conditional(name));
        if let Some(etag) = &self.etag {
            headers.push(("If-None-Match".to_string(), etag.clone()));
        }
        if let Some(date) = &self.last_modified {
            headers.push(("If-Modified-Since".to_string(), date.clone()));
        }
        true
    }

    /// Apply a `304 Not Modified`: the stored body with the metadata the origin just sent.
    pub(crate) fn refreshed_by(&self, not_modified: &[u8]) -> Option<Bytes> {
        let (new_head, _) = split_response(not_modified)?;
        let (old_head, body) = split_response(&self.raw)?;
        let updates: Vec<(String, &[u8])> = header_lines(new_head)
            .filter(|(name, _)| {
                !matches!(
                    name.as_str(),
                    "content-length" | "content-encoding" | "transfer-encoding" | "connection"
                )
            })
            .collect();
        let replaced: HashSet<&str> = updates.iter().map(|(name, _)| name.as_str()).collect();

        let mut out = Vec::with_capacity(self.raw.len() + new_head.len());
        out.extend_from_slice(&old_head[..find(old_head, b"\r\n").unwrap_or(old_head.len())]);
        out.extend_from_slice(b"\r\n");
        let kept = header_lines(old_head).filter(|(name, _)| !replaced.contains(name.as_str()));
        for (_, line) in kept.chain(updates.iter().map(|(name, line)| (name.clone(), *line))) {
            out.extend_from_slice(line);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(body);
        Some(out.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// Serve as is.
    Fresh(StoredResponse),
    /// Serve now, then refresh in the background.
    Stale(StoredResponse),
    /// Too old to serve unchecked, but useful for a conditional request or if the origin is down.
    Expired(StoredResponse),
    Miss,
}

struct Entry {
    raw: Bytes,
    policy: Policy,
    /// Values the storing request had for each header in `policy.vary`.
    vary_values: Vec<String>,
    stored_at: Instant,
    last_used: Instant,
}

#[derive(Default)]
struct Store {
    entries: HashMap<String, Entry>,
    bytes: usize,
    in_flight: HashMap<String, watch::Receiver<Option<Bytes>>>,
    /// Requests whose last response could not be shared. Making others wait for the next one would
    /// only delay them, so these always go straight to the origin.
    unshareable: HashSet<String>,
}

impl Store {
    fn remove(&mut self, url: &str) {
        if let Some(old) = self.entries.remove(url) {
            self.bytes -= old.raw.len();
        }
    }
}

pub(crate) struct EdgeCache {
    store: Mutex<Store>,
    max_entries: usize,
    max_bytes: usize,
}

impl EdgeCache {
    pub(crate) fn new(max_entries: usize) -> Self {
        Self::with_max_bytes(max_entries, MAX_CACHE_BYTES)
    }

    fn with_max_bytes(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            store: Mutex::new(Store::default()),
            max_entries,
            max_bytes,
        }
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn get(&self, url: &str, headers: &Headers) -> Lookup {
        self.get_at(url, headers, Instant::now())
    }

    fn get_at(&self, url: &str, headers: &Headers, now: Instant) -> Lookup {
        let mut store = self.store();
        let Some(entry) = store.entries.get_mut(url) else {
            return Lookup::Miss;
        };
        if vary_values(&entry.policy.vary, headers) != entry.vary_values {
            return Lookup::Miss;
        }
        entry.last_used = now;
        let resident = now.saturating_duration_since(entry.stored_at);
        let policy = &entry.policy;
        let stored = StoredResponse {
            raw: entry.raw.clone(),
            age: policy.initial_age + resident,
            etag: policy.etag.clone(),
            last_modified: policy.last_modified.clone(),
            serve_on_error: policy.serve_on_error,
        };
        if resident < policy.fresh {
            Lookup::Fresh(stored)
        } else if resident < policy.fresh + policy.stale {
            Lookup::Stale(stored)
        } else {
            Lookup::Expired(stored)
        }
    }

    /// Store `raw` if its headers allow it. Returns whether they did.
    pub(crate) fn insert(&self, url: &str, headers: &Headers, raw: &Bytes) -> bool {
        self.insert_at(url, headers, raw, Instant::now(), SystemTime::now())
    }

    fn insert_at(
        &self,
        url: &str,
        headers: &Headers,
        raw: &Bytes,
        now: Instant,
        wall: SystemTime,
    ) -> bool {
        let policy = Policy::for_response(raw, wall);
        let mut store = self.store();
        // Whatever was stored before is superseded, even by a response that cannot be stored.
        store.remove(url);
        let Some(policy) = policy else {
            return false;
        };
        let raw = without_age(raw);
        // One huge response is not worth evicting everything else for.
        if self.max_entries == 0 || raw.len() > self.max_bytes / 4 {
            return true;
        }
        while store.entries.len() >= self.max_entries || store.bytes + raw.len() > self.max_bytes {
            let oldest = store.entries.iter().min_by_key(|(_, e)| e.last_used);
            let Some(oldest) = oldest.map(|(url, _)| url.clone()) else {
                break;
            };
            store.remove(&oldest);
        }
        store.bytes += raw.len();
        let entry = Entry {
            vary_values: vary_values(&policy.vary, headers),
            raw,
            policy,
            stored_at: now,
            last_used: now,
        };
        store.entries.insert(url.to_string(), entry);
        true
    }

    /// Forget `url`, because a request that may have changed it succeeded.
    pub(crate) fn invalidate(&self, url: &str) {
        self.store().remove(url);
    }

    /// Become the one request that fetches `url`, or wait for an identical one under way.
    pub(crate) fn begin_fetch(self: &Arc<Self>, url: &str, headers: &Headers) -> Fetch {
        let key = request_key(url, headers);
        let mut store = self.store();
        if store.unshareable.contains(&key) {
            return Fetch::Lead(FetchLead {
                cache: self.clone(),
                key,
                done: None,
            });
        }
        if let Some(rx) = store.in_flight.get(&key) {
            return Fetch::Follow(FetchFollower(rx.clone()));
        }
        let (tx, rx) = watch::channel(None);
        store.in_flight.insert(key.clone(), rx);
        Fetch::Lead(FetchLead {
            cache: self.clone(),
            key,
            done: Some(tx),
        })
    }
}

pub(crate) enum Fetch {
    Lead(FetchLead),
    Follow(FetchFollower),
}

/// Held by the request doing the fetch. Dropping it releases any followers to fetch themselves.
pub(crate) struct FetchLead {
    cache: Arc<EdgeCache>,
    key: String,
    done: Option<watch::Sender<Option<Bytes>>>,
}

impl FetchLead {
    /// Hand a cacheable response to every waiting follower.
    pub(crate) fn share(self, raw: &Bytes) {
        self.cache.store().unshareable.remove(&self.key);
        if let Some(done) = &self.done {
            let _ = done.send(Some(raw.clone()));
        }
    }

    /// The response is only for the request that asked for it.
    pub(crate) fn keep_private(self) {
        // `self` is dropped after this guard, which matters because dropping it locks the store again.
        let mut store = self.cache.store();
        if store.unshareable.len() >= MAX_UNSHAREABLE_KEYS {
            store.unshareable.clear();
        }
        store.unshareable.insert(self.key.clone());
    }
}

impl Drop for FetchLead {
    fn drop(&mut self) {
        if self.done.is_some() {
            self.cache.store().in_flight.remove(&self.key);
        }
    }
}

pub(crate) struct FetchFollower(watch::Receiver<Option<Bytes>>);

impl FetchFollower {
    /// The leader's response, or `None` if the follower has to make its own request.
    pub(crate) async fn wait(mut self) -> Option<Bytes> {
        let shared = self.0.wait_for(Option::is_some).await.ok()?;
        shared.clone()
    }
}

/// Identifies requests that are certain to get the same response. Which headers matter is unknown
/// until the response arrives, so all of them count, except validators the gateway replaces.
fn request_key(url: &str, headers: &Headers) -> String {
    let mut key = url.to_string();
    for (name, value) in headers.iter().filter(|(name, _)| !is_conditional(name)) {
        key.push('\n');
        key.push_str(&name.to_ascii_lowercase());
        key.push(':');
        key.push_str(value);
    }
    key
}

fn is_conditional(name: &str) -> bool {
    name.eq_ignore_ascii_case("if-none-match") || name.eq_ignore_ascii_case("if-modified-since")
}

/// Headers (in lower case) that describe the browser or the navigation, never who is asking.
///
/// This is an allowlist on purpose. Sites invent their own sign-in headers (`X-API-Key`,
/// `X-Auth-Token`) and often forget to mark the responses `private`, so a request with any header
/// we do not recognize skips the cache.
fn is_impersonal(name: &str) -> bool {
    matches!(
        name,
        "accept"
            | "accept-charset"
            | "accept-encoding"
            | "accept-language"
            | "connection"
            | "dnt"
            | "host"
            | "if-modified-since"
            | "if-none-match"
            | "keep-alive"
            | "origin"
            | "priority"
            | "referer"
            | "save-data"
            | "te"
            | "upgrade-insecure-requests"
            | "user-agent"
    ) || name.starts_with("sec-ch-")
        || name.starts_with("sec-fetch-")
        || name == "sec-gpc"
}

fn vary_values(vary: &[String], headers: &Headers) -> Vec<String> {
    vary.iter()
        .map(|field| {
            let values: Vec<&str> = headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(field))
                .map(|(_, value)| value.as_str())
                .collect();
            values.join(",")
        })
        .collect()
}

/// `Cache-Control` directives in lower case with their arguments. Quoted arguments may themselves
/// contain commas (`no-cache="a, b"`); the pieces that yields match no directive we act on.
fn directives(value: &str) -> impl Iterator<Item = (String, Option<String>)> + '_ {
    value.split(',').map(|part| match part.split_once('=') {
        Some((name, arg)) => (
            name.trim().to_ascii_lowercase(),
            Some(arg.trim().trim_matches('"').to_string()),
        ),
        None => (part.trim().to_ascii_lowercase(), None),
    })
}

fn seconds(value: &str) -> Option<Duration> {
    value.parse().ok().map(Duration::from_secs)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Head, without the blank line that ends it, and body.
fn split_response(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = find(raw, b"\r\n\r\n")?;
    Some((&raw[..end], &raw[end + 4..]))
}

/// Header lines after the status line, each with its name in lower case.
fn header_lines(head: &[u8]) -> impl Iterator<Item = (String, &[u8])> {
    head.split(|b| *b == b'\n').skip(1).filter_map(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let colon = line.iter().position(|b| *b == b':')?;
        let name = String::from_utf8_lossy(&line[..colon]);
        Some((name.trim().to_ascii_lowercase(), line))
    })
}

/// A right-sized copy of `raw` minus any `Age` header, which is recomputed whenever it is served.
fn without_age(raw: &Bytes) -> Bytes {
    let Some((head, _)) = split_response(raw) else {
        return raw.clone();
    };
    let mut out = Vec::with_capacity(raw.len());
    out.extend_from_slice(&head[..find(head, b"\r\n").unwrap_or(head.len())]);
    for (_, line) in header_lines(head).filter(|(name, _)| name != "age") {
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(line);
    }
    out.extend_from_slice(&raw[head.len()..]);
    out.into()
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
