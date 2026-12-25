//! Loads the text of the pages that a reader is likely to open next while they read, so that a tap
//! shows one at once instead of after a trip over the satellite. The pictures follow after the tap.
//!
//! The relay can read these pages as it can read any Express page, and their site sees them being
//! loaded. People can turn this off beside the address box for Express pages. They stay in this device's memory
//! for a few minutes and are never written to its disk.

use super::links::story_links;
use super::page::{AheadPages, EarlyText, KnownPieces, OnText, Output, PageWriter};
use super::receive::{receive_page, ExpressRoute};
use super::recent::RecentPages;
use super::save::{on_disk, read_page_address, GIVE_UP};
use crate::lan_share::is_on_iphone_hotspot;
use crate::pack_list::{Browser, PackList};
use crate::saved::{SavedPages, StoredPiece};
use skymux_proto::express::{read_picture_piece, MAX_AHEAD, MAX_KNOWN_PIECES};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

/// After this long the page may have changed, so a tap loads it again.
const FRESH_FOR: Duration = Duration::from_secs(5 * 60);
const MAX_BYTES: usize = 16 * 1024 * 1024;

/// Pages of one site share much of their layout. Nobody waits for this request, so it may be long.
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
    /// Someone turned this off since SkyMux started, which holds even if the choice can't be stored.
    /// Also on a phone until the app says that they turned it on.
    is_off: bool,
    /// Counts the pages that the reader opened.
    turn: u64,
    /// Ends when this is dropped or replaced.
    loading: JoinSet<()>,
}

impl State {
    fn turn(&mut self) -> Turn {
        self.loading = JoinSet::new();
        self.turn += 1;
        Turn(self.turn)
    }

    fn allow(&mut self, is_on: bool) {
        self.turn();
        self.pages.clear();
        self.is_off = !is_on;
    }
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
    pub(crate) fn new(is_on: bool) -> Self {
        let state = State {
            is_off: !is_on,
            ..State::default()
        };
        Self(Arc::new(Mutex::new(state)))
    }

    /// Like [`Self::allow`], but keeps what is here if this is no change.
    pub(crate) fn switch(&self, is_on: bool) {
        let mut state = lock(&self.0);
        if state.is_off == is_on {
            state.allow(is_on);
        }
    }

    /// The reader opens a page, so what still loads for the last one stops and leaves the
    /// connection to it.
    pub(super) fn turn(&self) -> Turn {
        lock(&self.0).turn()
    }

    /// The reader changed what may load, so stop, and forget what is here.
    pub(super) fn allow(&self, is_on: bool) {
        lock(&self.0).allow(is_on);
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
        let may_load = !reader.route.is_sealed();
        if may_load && !state.is_off && state.turn == turn.0 {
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
    if !reader.saved.is_listed() {
        // A phone's app follows the choice and the network, and says when to stop. Android takes
        // an iPhone's hotspot for Wi-Fi that costs nothing.
        let costs = on_disk(&reader.saved, |_| is_on_iphone_hotspot());
        return !adds_mobile_data && !costs.await.unwrap_or(true);
    }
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
    let site = host(&address);
    let mut next = find_next(&reader.saved, address, page).await;
    let Some(state) = pages.upgrade().map(NextPages) else {
        return;
    };
    next.retain(|address| state.get(address, &reader.browser).is_none());
    // Dropping the reader's last page ends this, which must not keep it.
    drop(state);
    if next.is_empty() {
        return;
    }
    let known = reader.recent.most_of(&site, MAX_NAMED);
    let (done, mut texts) = mpsc::unbounded_channel();
    let output = Output::Ahead(AheadPages {
        addresses: next.clone(),
        picture_key: reader.picture_key,
        done,
        count: 0,
        text: Vec::new(),
    });
    let Ok(mut writer) = PageWriter::new(output, KnownPieces::of(&known)) else {
        return;
    };
    let browser = &reader.browser;
    let receive = async {
        // A tap on a page that did not come says what is wrong.
        let _ = receive_page(&mut writer, &reader.route, "", browser, GIVE_UP).await;
        // Ends `texts`.
        drop(writer);
    };
    let keep_texts = async {
        while let Some((place, pieces)) = texts.recv().await {
            if !is_wanted(&reader).await {
                return;
            }
            // Each page counts once, whatever the relay sends.
            let address = next.get_mut(place).map(std::mem::take);
            let Some(address) = address.filter(|address| !address.is_empty()) else {
                continue;
            };
            let text = pieces.iter().flatten().cloned().collect();
            reader.recent.add(&host(&address), text);
            let Some(state) = pages.upgrade() else {
                return;
            };
            let page = NextPage {
                address,
                browser: browser.clone(),
                pieces: Arc::new(pieces),
                loaded: Instant::now(),
            };
            let mut state = lock(&state);
            // Ending this task doesn't stop it here, past its last wait.
            if state.turn != turn.0 {
                return;
            }
            keep(&mut state.pages, page);
        }
    };
    // Whichever returns early ends the other, and the relay stops loading. The texts end by
    // themselves once all are here.
    tokio::pin!(receive, keep_texts);
    tokio::select! {
        () = &mut keep_texts => {}
        () = &mut receive => keep_texts.await,
    }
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
