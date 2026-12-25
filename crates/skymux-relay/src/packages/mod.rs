//! Works out which versions of npm packages an install needs, so that the lists of all versions stay
//! on the ground. The messages, and why the device doesn't have to trust them much, are in
//! `skymux_proto::packages`.

mod list;
mod range;
mod search;

use crate::cores::CpuShare;
use crate::edge::{build_edge_http_request, check_allowed_addrs, OriginFetcher};
use crate::origin::Way;
use crate::owner::Owner;
use crate::session::RelayStream;
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use list::{PackageList, Text};
use search::{Search, TOO_LATE, TOO_MANY};
use skymux_net::Head;
use skymux_proto::packages::{
    PackageVersions, PackagesReply, PackagesRequest, MAX_REQUEST_BYTES, PACKAGES, WANTED,
};
use skymux_proto::{EdgeRequest, Frame, MAX_CHUNK_LEN};
use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::warn;

/// Leaves out what only the package's page needs.
const SHORT_LIST: &str = "application/vnd.npm.install-v1+json";
/// Installs to work out at once, for everyone and for one person.
const PARALLEL: usize = 4;
const PARALLEL_PER_PERSON: usize = 2;
/// Requests of one person that wait for their turn. They stay packed until then.
const WAITING_PER_PERSON: usize = 6;
const DEADLINE: Duration = Duration::from_secs(60);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(6);
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// Lists that one install loads at once. The relay keeps 16 idle connections to a website.
const LOADS: usize = 16;
/// And for everyone. A list stays in memory as it came until its turn to be unpacked.
const ALL_LOADS: usize = 40;
/// The longest list among 2,374 popular packages has 6 MB, and 38 MB unpacked.
const MAX_LIST_BYTES: usize = 10 * 1024 * 1024;
const MAX_UNPACKED_BYTES: u64 = 80 * 1024 * 1024;
/// What the lists of one search may add up to, unpacked.
const MAX_READ_BYTES: usize = 2 * 1024 * 1024 * 1024;
/// How old a list may be. The registry itself lets others keep one for as long.
const FRESH_FOR: Duration = Duration::from_secs(5 * 60);
const MAX_KEPT_BYTES: usize = 64 * 1024 * 1024;

const UNREADABLE: &str = "The SkyMux server could not read the request.";
const TOO_BUSY: &str = "The SkyMux server is still busy with your other installs.";
const BROKEN: &str = "Looking up the packages failed on the SkyMux server.";

static SLOTS: Semaphore = Semaphore::const_new(PARALLEL);
/// Unpacking a list takes up to 100 MB for a moment.
static UNPACKING: Semaphore = Semaphore::const_new(2);
static LOADING: Semaphore = Semaphore::const_new(ALL_LOADS);

/// The places of everyone who has an install under way.
static PEOPLE: LazyLock<Mutex<HashMap<String, Arc<Semaphore>>>> = LazyLock::new(Mutex::default);

/// `None` if this person has enough waiting. Whoever holds the answer counts.
fn places_of(person: String) -> Option<Arc<Semaphore>> {
    let mut people = lock(&PEOPLE);
    // Nobody waits for these.
    people.retain(|_, places| Arc::strong_count(places) > 1);
    let places = people
        .entry(person)
        .or_insert_with(|| Arc::new(Semaphore::new(PARALLEL_PER_PERSON)));
    let is_free = Arc::strong_count(places) <= PARALLEL_PER_PERSON + WAITING_PER_PERSON;
    is_free.then(|| places.clone())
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

/// One search, for all the lists that it loads.
#[derive(Clone)]
struct Loader {
    origin: OriginFetcher,
    share: CpuShare,
    /// How much it has unpacked.
    read: Arc<AtomicUsize>,
}

async fn load_list(loader: &Loader, name: &str) -> Result<Arc<PackageList>> {
    let origin = &loader.origin;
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
    let place = LOADING.acquire().await?;
    let raw = origin.upstream.fetch(&request, way, MAX_LIST_BYTES).await?;
    let head = Head::parse(&raw).context("not HTTP")?;
    ensure!(head.status() == Some(200), "status {:?}", head.status());
    let is_packed = head.header("content-encoding").is_some();
    let start = head.body_start();
    let turn = UNPACKING.acquire().await?;
    let read = loader.read.clone();
    let list = loader.share.run(move || -> Result<PackageList> {
        // Held by the work itself, which goes on even if the search is given up.
        let _held = (place, turn);
        let mut unpacked = Vec::new();
        let json = if is_packed {
            let reader = flate2::read::MultiGzDecoder::new(&raw[start..]);
            reader.take(MAX_UNPACKED_BYTES).read_to_end(&mut unpacked)?;
            &unpacked[..]
        } else {
            &raw[start..]
        };
        read.fetch_add(json.len(), Ordering::Relaxed);
        ensure!(
            (json.len() as u64) < MAX_UNPACKED_BYTES,
            "the list is too long"
        );
        Ok(PackageList::read(json)?)
    });
    let list = Arc::new(list.await.context("reading the list failed")??);
    lock(&KEPT).keep(name.to_string(), &list);
    Ok(list)
}

async fn search(
    payload: Bytes,
    loader: Loader,
    until: Instant,
) -> Result<Vec<PackageVersions>, &'static str> {
    let start = move || -> Result<Search, &'static str> {
        let request = read_request(&payload).map_err(|_| UNREADABLE)?;
        let mut search = Search::new(&request, until);
        search.go_on().map(|()| search)
    };
    let mut search = loader.share.run(start).await.ok_or(BROKEN)??;
    let mut loading = JoinSet::new();
    loop {
        while loading.len() < LOADS {
            let Some(name) = search.to_load.pop() else {
                break;
            };
            let loader = loader.clone();
            loading.spawn(async move {
                let list = load_list(&loader, &name).await;
                (name, list)
            });
        }
        let Some(loaded) = loading.join_next().await else {
            break;
        };
        let mut lists: Vec<(Text, _)> = Vec::new();
        let mut next = Some(loaded);
        while let Some(loaded) = next {
            let (name, list) = loaded.map_err(|_| BROKEN)?;
            if let Err(e) = &list {
                // Without the name: a private relay writes down nothing about what people do.
                warn!(error = %e, "could not read a list of versions");
            }
            lists.push((name, list.ok()));
            next = loading.try_join_next();
        }
        if loader.read.load(Ordering::Relaxed) > MAX_READ_BYTES {
            return Err(TOO_MANY);
        }
        let go_on = move || -> Result<Search, &'static str> {
            for (name, list) in lists {
                search.loaded(name, list)?;
            }
            Ok(search)
        };
        search = loader.share.run(go_on).await.ok_or(BROKEN)??;
    }
    Ok(search.result())
}

/// Whether `payload` is a request for this module.
pub(crate) fn is_for_packages(payload: &[u8]) -> bool {
    payload.first() == Some(&WANTED)
}

fn read_request(payload: &[u8]) -> Result<PackagesRequest> {
    let json = zstd::bulk::decompress(&payload[1..], MAX_REQUEST_BYTES)?;
    Ok(serde_json::from_slice(&json)?)
}

async fn reply(
    payload: Bytes,
    origin: OriginFetcher,
    owner: &Owner,
    share: CpuShare,
) -> PackagesReply {
    // An enclave has no way to the registry, and a sister relay passes on connections only.
    let person = owner.person().filter(|_| !origin.config.in_enclave);
    let Some(person) = person.filter(|_| origin.config.express_pages) else {
        return PackagesReply::TurnedOff;
    };
    let failed = |reason: &str| PackagesReply::Failed(reason.to_string());
    let Some(places) = places_of(person) else {
        return failed(TOO_BUSY);
    };
    let until = Instant::now() + DEADLINE;
    let loader = Loader {
        origin,
        share,
        read: Arc::default(),
    };
    let work = async {
        // These fail only for a closed semaphore, and nobody closes them.
        let _place = places.acquire().await;
        let _slot = SLOTS.acquire().await;
        search(payload, loader, until).await
    };
    let found = tokio::time::timeout_at(until.into(), work).await;
    match found.unwrap_or(Err(TOO_LATE)) {
        Ok(found) => PackagesReply::Versions(found),
        Err(reason) => failed(reason),
    }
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
        let share = CpuShare::of(&owner);
        let reply = reply(payload, origin, &owner, share.clone()).await;
        let pack = move || -> Result<Bytes> {
            let packed = zstd::bulk::compress(&serde_json::to_vec(&reply)?, 12)?;
            Ok(Bytes::from([&[PACKAGES], &packed[..]].concat()))
        };
        let whole = share.run(pack).await.context("packing failed")??;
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
