//! Works out which versions of npm packages an install needs, so that the lists of all versions stay
//! on the ground. The messages, and why the device doesn't have to trust them much, are in
//! `skymux_proto::packages`.

mod list;
mod range;

use crate::edge::{build_edge_http_request, check_allowed_addrs, OriginFetcher};
use crate::origin::Way;
use crate::owner::Owner;
use crate::session::RelayStream;
use anyhow::{anyhow, ensure, Context, Result};
use bytes::Bytes;
use list::PackageList;
use semver::Version;
use skymux_net::Head;
use skymux_proto::packages::{
    Need, PackageVersions, PackagesReply, PackagesRequest, MAX_REQUEST_BYTES, PACKAGES, WANTED,
};
use skymux_proto::{EdgeRequest, Frame, MAX_CHUNK_LEN};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::warn;

/// Leaves out what only the package's page needs.
const SHORT_LIST: &str = "application/vnd.npm.install-v1+json";
/// Installs to work out at once, for everyone and for one person.
const PARALLEL: usize = 8;
const PARALLEL_PER_PERSON: usize = 2;
const DEADLINE: Duration = Duration::from_secs(60);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(6);
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// Lists that one install loads at once. The relay keeps 16 idle connections to a website.
const LOADS: usize = 16;
/// Most packages in one install.
const MAX_PACKAGES: usize = 5000;
const MAX_NAME_BYTES: usize = 214;
const MAX_LIST_BYTES: usize = 16 * 1024 * 1024;
const MAX_UNPACKED_BYTES: u64 = 96 * 1024 * 1024;
/// How old a list may be. The registry itself lets others keep one for as long.
const FRESH_FOR: Duration = Duration::from_secs(5 * 60);
const MAX_KEPT_BYTES: usize = 64 * 1024 * 1024;

const UNREADABLE: &str = "The SkyMux server could not read the request.";
const TOO_LATE: &str = "Looking up the packages took too long.";
const TOO_MANY: &str = "That is more packages than the SkyMux server looks up at once.";

static SLOTS: Semaphore = Semaphore::const_new(PARALLEL);
/// Unpacking a list takes up to 100 MB for a moment.
static UNPACKING: Semaphore = Semaphore::const_new(2);

/// The places of everyone who has an install under way.
static PEOPLE: LazyLock<Mutex<HashMap<String, Arc<Semaphore>>>> = LazyLock::new(Mutex::default);

fn places_of(person: String) -> Arc<Semaphore> {
    let mut people = lock(&PEOPLE);
    // Nobody waits for these.
    people.retain(|_, places| Arc::strong_count(places) > 1);
    let places = people.entry(person);
    places
        .or_insert_with(|| Arc::new(Semaphore::new(PARALLEL_PER_PERSON)))
        .clone()
}

fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lists that were read lately. They are public and the same for everyone.
#[derive(Default)]
struct Kept {
    lists: HashMap<String, (Instant, Arc<PackageList>)>,
    bytes: usize,
}

static KEPT: LazyLock<Mutex<Kept>> = LazyLock::new(Mutex::default);

impl Kept {
    fn get(&self, name: &str) -> Option<Arc<PackageList>> {
        let (since, list) = self.lists.get(name)?;
        (since.elapsed() < FRESH_FOR).then(|| list.clone())
    }

    fn keep(&mut self, name: String, list: &Arc<PackageList>) {
        self.remove(&name);
        if self.bytes + list.bytes > MAX_KEPT_BYTES {
            let is_old = |(since, _): &(Instant, _)| since.elapsed() >= FRESH_FOR;
            let old = self.lists.iter().filter(|(_, kept)| is_old(kept));
            let mut gone: Vec<_> = old.map(|(name, _)| name.clone()).collect();
            if gone.is_empty() {
                gone = self.lists.keys().cloned().collect();
            }
            for name in gone {
                self.remove(&name);
            }
        }
        if self.bytes + list.bytes <= MAX_KEPT_BYTES {
            self.bytes += list.bytes;
            self.lists.insert(name, (Instant::now(), list.clone()));
        }
    }

    fn remove(&mut self, name: &str) {
        if let Some((_, list)) = self.lists.remove(name) {
            self.bytes -= list.bytes;
        }
    }
}

/// Whether the registry could have a package of this name. It becomes part of an address.
fn is_name(name: &str) -> bool {
    let is_part = |part: &str| {
        let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        !part.is_empty() && !part.starts_with('.') && part.bytes().all(allowed)
    };
    name.len() <= MAX_NAME_BYTES
        && match name.strip_prefix('@').map(|scoped| scoped.split_once('/')) {
            Some(Some((scope, name))) => is_part(scope) && is_part(name),
            Some(None) => false,
            None => is_part(name),
        }
}

/// The package and the range that npm looks up, which for `npm:other@^1` is another package.
fn resolve_alias<'a>(name: &'a str, range: &'a str) -> (&'a str, &'a str) {
    let Some(other) = range.trim().strip_prefix("npm:") else {
        return (name, range);
    };
    match other.rfind('@').filter(|at| *at > 0) {
        Some(at) => (&other[..at], &other[at + 1..]),
        None => (other, "*"),
    }
}

async fn load_list(origin: &OriginFetcher, name: &str) -> Result<Arc<PackageList>> {
    if let Some(list) = lock(&KEPT).get(name) {
        return Ok(list);
    }
    let request = EdgeRequest {
        method: "GET".to_string(),
        url: format!("https://registry.npmjs.org/{}", name.replace('/', "%2f")),
        headers: vec![("Accept".to_string(), SHORT_LIST.to_string())],
        body: Vec::new(),
    };
    let mut request = build_edge_http_request(&request)?.accepting_gzip();
    request.read_timeout = LIST_TIMEOUT;
    let lookup = origin.dns_cache.resolve(&request.host, request.port);
    let addrs = tokio::time::timeout(LOOKUP_TIMEOUT, lookup).await??;
    check_allowed_addrs(&addrs, &origin.config.egress_policy)?;
    let way = Way::Direct(&addrs);
    let raw = origin.upstream.fetch(&request, way, MAX_LIST_BYTES).await?;
    let head = Head::parse(&raw).context("not HTTP")?;
    ensure!(head.status() == Some(200), "status {:?}", head.status());
    let is_packed = head.header("content-encoding").is_some();
    let start = head.body_start();
    let _turn = UNPACKING.acquire().await?;
    let list = tokio::task::spawn_blocking(move || -> Result<PackageList> {
        if !is_packed {
            return Ok(PackageList::read(&raw[start..])?);
        }
        let mut json = Vec::new();
        let unpacked = flate2::read::MultiGzDecoder::new(&raw[start..]);
        let len = unpacked.take(MAX_UNPACKED_BYTES).read_to_end(&mut json)?;
        ensure!((len as u64) < MAX_UNPACKED_BYTES, "the list is too long");
        Ok(PackageList::read(&json)?)
    });
    let list = Arc::new(list.await??);
    lock(&KEPT).keep(name.to_string(), &list);
    Ok(list)
}

/// What npm does with a package that something asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Use {
    /// It only checks which version goes with another package.
    LooksAt,
    Installs,
}

/// Follows the dependencies from what is wanted.
struct Search {
    node: Option<Version>,
    /// `None` for a package that the registry doesn't have, or doesn't show to everyone.
    lists: HashMap<String, Option<Arc<PackageList>>>,
    /// What to choose once a list is here.
    waiting: HashMap<String, BTreeSet<(String, Use)>>,
    /// What counts only if something else needs the package.
    if_needed: HashMap<String, BTreeSet<String>>,
    chosen: BTreeMap<String, BTreeMap<usize, Use>>,
    to_load: Vec<String>,
}

impl Search {
    fn new(request: &PackagesRequest) -> Self {
        let mut search = Self {
            node: range::read_version(&request.node),
            lists: HashMap::new(),
            waiting: HashMap::new(),
            if_needed: HashMap::new(),
            chosen: BTreeMap::new(),
            to_load: Vec::new(),
        };
        for need in &request.if_needed {
            let (name, range) = resolve_alias(&need.name, &need.range);
            let ranges = search.if_needed.entry(name.to_string()).or_default();
            ranges.insert(range.to_string());
        }
        for Need { name, range } in &request.wanted {
            search.need(name, range, Use::Installs);
        }
        search
    }

    fn need(&mut self, name: &str, range: &str, how: Use) {
        let (name, range) = resolve_alias(name, range);
        if !is_name(name) {
            return;
        }
        if let Some(list) = self.lists.get(name) {
            if let Some(list) = list.clone() {
                self.choose(name, &list, range, how);
            }
            return;
        }
        if !self.waiting.contains_key(name) {
            self.to_load.push(name.to_string());
            let installed = self.if_needed.remove(name).unwrap_or_default();
            let ranges = installed.into_iter().map(|range| (range, Use::Installs));
            self.waiting.insert(name.to_string(), ranges.collect());
        }
        if let Some(ranges) = self.waiting.get_mut(name) {
            ranges.insert((range.to_string(), how));
        }
    }

    /// Takes every release that npm may choose, and what those need in turn. A release that was taken
    /// already ends it, so circles do no harm.
    fn choose(&mut self, name: &str, list: &Arc<PackageList>, range: &str, how: Use) {
        for place in list.choose(range, self.node.as_ref()) {
            let taken = self.chosen.entry(name.to_string()).or_default();
            let before = taken.get(&place).copied();
            if before >= Some(how) {
                continue;
            }
            taken.insert(place, how);
            let release = list.at(place);
            if how == Use::Installs {
                for (name, range) in &release.needs {
                    self.need(name, range, how);
                }
            }
            if before.is_none() {
                for (name, range) in &release.peers {
                    self.need(name, range, Use::LooksAt);
                }
            }
        }
    }

    fn loaded(&mut self, name: String, list: Option<Arc<PackageList>>) {
        let ranges = self.waiting.remove(&name).unwrap_or_default();
        self.lists.insert(name.clone(), list.clone());
        let Some(list) = list else { return };
        for (range, how) in ranges {
            self.choose(&name, &list, &range, how);
        }
    }

    /// The chosen versions, starting with the latest release where it is among them.
    fn result(self) -> Vec<PackageVersions> {
        let mut found = Vec::new();
        for (name, places) in self.chosen {
            let Some(Some(list)) = self.lists.get(&name) else {
                continue;
            };
            let latest = list.latest().filter(|latest| places.contains_key(latest));
            let others = places.into_keys().filter(|place| Some(*place) != latest);
            let all = latest.into_iter().chain(others);
            found.push(PackageVersions {
                starts_with_latest: latest.is_some(),
                versions: all.map(|place| list.at(place).name.clone()).collect(),
                name,
            });
        }
        found
    }
}

async fn search(request: PackagesRequest, origin: &OriginFetcher) -> PackagesReply {
    let mut search = Search::new(&request);
    let mut loading = JoinSet::new();
    loop {
        if search.lists.len() + search.waiting.len() > MAX_PACKAGES {
            return PackagesReply::Failed(TOO_MANY.to_string());
        }
        while loading.len() < LOADS {
            let Some(name) = search.to_load.pop() else {
                break;
            };
            let origin = origin.clone();
            loading.spawn(async move {
                let list = load_list(&origin, &name).await;
                (name, list)
            });
        }
        let Some(loaded) = loading.join_next().await else {
            break;
        };
        let Ok((name, list)) = loaded else { continue };
        if let Err(e) = &list {
            // Without the name: a private relay writes down nothing about what people do.
            warn!(error = %e, "could not read a list of versions");
        }
        search.loaded(name, list.ok());
    }
    PackagesReply::Versions(search.result())
}

/// Whether `payload` is a request for this module.
pub(crate) fn is_for_packages(payload: &[u8]) -> bool {
    payload.first() == Some(&WANTED)
}

fn read_request(payload: &[u8]) -> Result<PackagesRequest> {
    let json = zstd::bulk::decompress(&payload[1..], MAX_REQUEST_BYTES)?;
    Ok(serde_json::from_slice(&json)?)
}

async fn reply(payload: Bytes, origin: &OriginFetcher, owner: &Owner) -> PackagesReply {
    // An enclave has no way to the registry, and a sister relay passes on connections only.
    let person = owner.person().filter(|_| !origin.config.in_enclave);
    let Some(person) = person.filter(|_| origin.config.express_pages) else {
        return PackagesReply::TurnedOff;
    };
    let failed = |reason: &str| PackagesReply::Failed(reason.to_string());
    let Ok(request) = read_request(&payload) else {
        return failed(UNREADABLE);
    };
    let places = places_of(person);
    let work = async {
        // These fail only for a closed semaphore, and nobody closes them.
        let _place = places.acquire().await;
        let _slot = SLOTS.acquire().await;
        search(request, origin).await
    };
    let found = tokio::time::timeout(DEADLINE, work).await;
    found.unwrap_or_else(|_| failed(TOO_LATE))
}

/// Answers a request that arrived in a frame.
pub(crate) async fn serve(
    stream: Arc<RelayStream>,
    payload: Bytes,
    origin: OriginFetcher,
    owner: Owner,
) {
    let out = &stream.send;
    out.mark_as_page();
    let sent = async {
        let reply = reply(payload, &origin, &owner).await;
        let json = serde_json::to_vec(&reply)?;
        let packed = zstd::bulk::compress(&json, 12).map_err(|e| anyhow!(e))?;
        let whole = Bytes::from([&[PACKAGES], &packed[..]].concat());
        for start in (0..whole.len()).step_by(MAX_CHUNK_LEN) {
            out.ready().await;
            out.write(whole.slice(start..whole.len().min(start + MAX_CHUNK_LEN)))?;
        }
        anyhow::Ok(())
    };
    if sent.await.is_ok() {
        out.finish();
        out.finished().await;
    } else {
        stream.control(Frame::rst(stream.id));
    }
}

#[cfg(test)]
mod tests;
