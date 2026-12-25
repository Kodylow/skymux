//! Loads the text of the pages that a reader is likely to open next while they read, so that a tap
//! shows one at once instead of after a trip over the satellite. The pictures follow after the tap.
//!
//! The relay can read these pages as it can read any Express page, and their site sees them being
//! loaded, so nothing loads this way until someone turns it on. They stay in this device's memory
//! for a few minutes and are never written to its disk.

use super::links::story_links;
use super::page::{EarlyText, OnText, Output};
use super::receive::ExpressRoute;
use super::recent::RecentPages;
use super::save::{load_into, on_disk, read_page_address};
use crate::lan_share::is_on_iphone_hotspot;
use crate::pack_list::{Browser, PackList};
use crate::saved::{SavedPages, StoredPiece};
use skymux_proto::express::{read_picture_piece, MAX_KNOWN_PIECES};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Semaphore};
use tokio::task::JoinSet;

/// Pages to load while one is read. Each costs the reader's data, the relay's work and the site's.
const MAX_AHEAD: usize = 12;
/// Half of what the relay allows one person, so that a tap on another page need not wait.
const PARALLEL: usize = 2;
/// After this long the page may have changed, so a tap loads it again.
const FRESH_FOR: Duration = Duration::from_secs(5 * 60);
const MAX_BYTES: usize = 16 * 1024 * 1024;

/// Pages of one site share much of their layout. Nobody waits for the longer request.
const MAX_NAMED: usize = 300;

struct NextPage {
    address: String,
    browser: Browser,
    pieces: EarlyText,
    loaded: Instant,
}

impl NextPage {
    fn len(&self) -> usize {
        self.pieces.iter().flatten().map(Vec::len).sum()
    }
}

#[derive(Default)]
struct State {
    /// The oldest first.
    pages: VecDeque<NextPage>,
    /// Counts the pages that the reader opened.
    turn: u64,
    /// Ends when this is dropped or replaced.
    loading: JoinSet<()>,
}

/// Pages that were loaded before anyone opened them.
#[derive(Clone, Default)]
pub(crate) struct NextPages(Arc<Mutex<State>>);

/// One page that the reader opened. Only the latest may load others.
#[derive(Clone, Copy)]
pub(super) struct Turn(u64);

/// What loading needs.
#[derive(Clone)]
pub(super) struct Reader {
    pub(super) route: ExpressRoute,
    pub(super) saved: SavedPages,
    pub(super) recent: RecentPages,
    pub(super) browser: Browser,
    /// What the pictures will be called.
    pub(super) picture_key: [u8; 16],
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl NextPages {
    /// The reader opens a page, so what still loads for the last one stops and leaves the
    /// connection to it.
    pub(super) fn turn(&self) -> Turn {
        let mut state = lock(&self.0);
        state.loading = JoinSet::new();
        state.turn += 1;
        Turn(state.turn)
    }

    /// The reader changed what may load, so stop, and forget what is here.
    pub(super) fn clear(&self) {
        self.turn();
        lock(&self.0).pages.clear();
    }

    /// The page at `address`, if it is here. It stays, because readers go back and forth.
    pub(super) fn get(&self, address: &str, browser: &Browser) -> Option<EarlyText> {
        let mut state = lock(&self.0);
        state.pages.retain(|page| page.loaded.elapsed() < FRESH_FOR);
        let page = state
            .pages
            .iter()
            .find(|page| page.address == address && page.browser == *browser);
        page.map(|page| page.pieces.clone())
    }

    /// Load what the page at `address` links to, once the answer is told its text, unless the
    /// reader has moved on.
    pub(super) fn load_after(&self, turn: Turn, reader: Reader, address: String) -> OnText {
        let (on_text, text) = oneshot::channel();
        let mut state = lock(&self.0);
        // The sizes of what follows a page would tell whoever counts bytes on the way to a sealed
        // server more about it.
        let may_load = reader.saved.is_listed() && !reader.route.is_sealed();
        if may_load && state.turn == turn.0 {
            let pages = Arc::downgrade(&self.0);
            state
                .loading
                .spawn(load(pages, turn, reader, address, text));
        }
        on_text
    }
}

/// The pieces that the relay need not send again. Those of the `early` text come first, because
/// only so many may be named.
pub(super) fn with_early(early: Option<&EarlyText>, recent: Vec<Arc<[u8]>>) -> Vec<Arc<[u8]>> {
    let early = early.into_iter().flat_map(|page| page.iter().flatten());
    let pieces = early.map(|piece| piece[..].into()).chain(recent);
    pieces.take(MAX_KNOWN_PIECES).collect()
}

/// Whether the reader still wants this. They can turn it off, or walk away from the Wi-Fi.
async fn is_wanted(reader: &Reader) -> bool {
    let adds_mobile_data = reader.route.uses_extra_network();
    let choices = on_disk(&reader.saved, move |saved| {
        let choices = PackList::read(saved).choices;
        let costs = || adds_mobile_data || is_on_iphone_hotspot();
        choices.next_pages && (choices.mobile_data || !costs())
    });
    choices.await.unwrap_or(false)
}

/// The addresses to load, the first link first.
async fn find_next(saved: &SavedPages, address: String, page: Vec<StoredPiece>) -> Vec<String> {
    let next = on_disk(saved, move |saved| {
        let text = page.into_iter().flatten();
        let html: Vec<u8> = text
            .filter(|piece| read_picture_piece(piece).is_none())
            .flatten()
            .collect();
        let list = PackList::read(saved);
        let accept = |link: &str| read_page_address(link).filter(|link| !list.skips(link));
        let mut next = story_links(&address, &String::from_utf8_lossy(&html), MAX_AHEAD, accept);
        next.retain(|link| !saved.contains(link));
        next
    });
    next.await.unwrap_or_default()
}

async fn load(
    pages: Weak<Mutex<State>>,
    turn: Turn,
    reader: Reader,
    address: String,
    text: oneshot::Receiver<Vec<StoredPiece>>,
) {
    let Ok(page) = text.await else {
        // It never came.
        return;
    };
    if !is_wanted(&reader).await {
        return;
    }
    let next = find_next(&reader.saved, address, page).await;
    let slots = Arc::new(Semaphore::new(PARALLEL));
    // Dropped with this task, which ends the loads too.
    let mut loads = JoinSet::new();
    for address in next {
        // Before the load starts, so that the first links come first.
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let (pages, reader) = (pages.clone(), reader.clone());
        loads.spawn(async move {
            let _slot = slot;
            let is_here = |pages: &NextPages| pages.get(&address, &reader.browser).is_some();
            if pages.upgrade().map(NextPages).is_none_or(|p| is_here(&p))
                || !is_wanted(&reader).await
            {
                return;
            }
            let site = host(&address);
            let known = reader.recent.most_of(&site, MAX_NAMED);
            let known: Vec<_> = known.iter().map(|piece| Some(piece.to_vec())).collect();
            let loaded = load_into(
                Output::Ahead(Vec::new(), reader.picture_key),
                &reader.route,
                &address,
                &reader.browser,
                &known,
            )
            .await;
            let Ok(pieces) = loaded else {
                // A tap tries again, and then says what is wrong.
                return;
            };
            reader
                .recent
                .add(&site, pieces.iter().flatten().cloned().collect());
            if let Some(state) = pages.upgrade() {
                let page = NextPage {
                    address,
                    browser: reader.browser,
                    pieces: Arc::new(pieces),
                    loaded: Instant::now(),
                };
                let mut state = lock(&state);
                // Ending this task doesn't stop it here, past its last wait.
                if state.turn == turn.0 {
                    keep(&mut state.pages, page);
                }
            }
        });
    }
    while loads.join_next().await.is_some() {}
}

fn host(address: &str) -> String {
    let url = url::Url::parse(address).ok();
    let host = url.as_ref().and_then(url::Url::host_str);
    host.unwrap_or("").to_string()
}

fn keep(pages: &mut VecDeque<NextPage>, page: NextPage) {
    pages.retain(|old| old.address != page.address);
    pages.push_back(page);
    let mut bytes: usize = pages.iter().map(NextPage::len).sum();
    while bytes > MAX_BYTES {
        let Some(oldest) = pages.pop_front() else {
            return;
        };
        bytes -= oldest.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_pages_make_room() {
        let page = |address: &str, bytes| NextPage {
            address: address.to_string(),
            browser: Browser::default(),
            pieces: Arc::new(vec![Some(vec![0; bytes]), None]),
            loaded: Instant::now(),
        };
        let mut pages = VecDeque::new();
        for (address, bytes) in [("a", 9), ("b", 5), ("a", 8), ("c", 5)] {
            keep(&mut pages, page(address, bytes * 1024 * 1024));
        }
        let left: Vec<_> = pages.iter().map(|page| &*page.address).collect();
        assert_eq!(left, ["a", "c"]);
        keep(&mut pages, page("huge", MAX_BYTES + 1));
        assert!(pages.is_empty());
    }
}
