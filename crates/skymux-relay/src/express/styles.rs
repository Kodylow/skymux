//! Loads a page's stylesheets, and makes one style of the rules that the page can use.

use super::css;
use super::html::Page;
use super::loader::{Loader, Response};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;
use tokio::time::{timeout_at, Instant};
use url::Url;

/// How long the text waits for stylesheets when somebody wants to read it. A working site 200 ms away
/// needs 1 second for a new connection and 100 KB, and one 300 ms away needs 1.5.
const GRACE: Duration = Duration::from_millis(1500);
/// How long the page may still get them, from the same moment.
const LATEST: Duration = Duration::from_secs(5);
const MAX_STYLESHEETS: usize = 16;
/// Imports stand at the start of a stylesheet.
const IMPORT_SCAN_BYTES: usize = 8 * 1024;
const PARALLEL_FETCHES: usize = 8;
const MAX_CSS_BYTES: usize = 1024 * 1024;

/// Whose rules win: a later stylesheet of the page, and in it the later import. The stylesheet
/// itself stands after all that it imports.
type Place = (usize, usize);
const ITSELF: usize = usize::MAX;

type Loading = BoxFuture<'static, (Place, Url, Option<Response>)>;

/// The stylesheets of one page.
pub(super) struct Stylesheets {
    loader: Loader,
    started: Instant,
    waiting: VecDeque<(Place, Url)>,
    loading: FuturesUnordered<Loading>,
    imports_left: usize,
    here: BTreeMap<Place, Bytes>,
}

impl Stylesheets {
    pub(super) fn new(loader: &Loader, urls: Vec<Url>) -> Self {
        let urls = urls.into_iter().take(MAX_STYLESHEETS).enumerate();
        Self {
            loader: loader.clone(),
            started: Instant::now(),
            waiting: urls.map(|(i, url)| ((i, ITSELF), url)).collect(),
            loading: FuturesUnordered::new(),
            imports_left: MAX_STYLESHEETS,
            here: BTreeMap::new(),
        }
    }

    /// Load them all.
    pub(super) async fn load(&mut self) {
        self.load_at_once(PARALLEL_FETCHES).await;
    }

    /// Load those that come soon.
    pub(super) async fn load_soon(&mut self) {
        let soon = self.started + GRACE;
        let _ = timeout_at(soon, self.load()).await;
    }

    /// Load more of those that are missing. Returns whether any came.
    pub(super) async fn load_late(&mut self) -> bool {
        let (before, latest) = (self.here.len(), self.started + LATEST);
        // Some may still wait behind others that will never answer.
        let load = self.load_at_once(2 * PARALLEL_FETCHES);
        let _ = timeout_at(latest, load).await;
        self.here.len() > before
    }

    /// Can be given up at any time and called again.
    async fn load_at_once(&mut self, parallel: usize) {
        loop {
            while self.loading.len() < parallel {
                let Some((place, url)) = self.waiting.pop_front() else {
                    break;
                };
                let load = self.loader.clone().load_part(url.clone(), MAX_CSS_BYTES);
                let load = async move { (place, url, load.await) };
                self.loading.push(Box::pin(load));
            }
            let Some((place, url, resp)) = self.loading.next().await else {
                return;
            };
            let Some(resp) = resp else {
                continue;
            };
            let (sheet, part) = place;
            if part == ITSELF {
                let start = &resp.body[..resp.body.len().min(IMPORT_SCAN_BYTES)];
                let imports = css::imports(&String::from_utf8_lossy(start));
                let imports = imports.iter().filter_map(|i| url.join(i).ok());
                for (i, import) in imports.take(self.imports_left).enumerate() {
                    self.imports_left -= 1;
                    self.waiting.push_back(((sheet, i), import));
                }
            }
            self.here.insert(place, resp.body);
        }
    }

    /// Those that are here. Later rules win over earlier ones.
    pub(super) fn in_order(&self) -> Vec<Bytes> {
        self.here.values().cloned().collect()
    }
}

/// The rules of `stylesheets`, and then of the page itself, that the page can use. After a style with
/// only some of the stylesheets, one with these gives what it would alone, because it repeats every
/// rule in its right order.
pub(super) fn rules(page: &Page, stylesheets: &[Bytes]) -> String {
    let inline = page.parts.inline_css.as_bytes();
    let mut css = String::new();
    let sheets = stylesheets.iter().map(|s| &s[..]).chain([inline]);
    let sheets: Vec<_> = sheets.map(String::from_utf8_lossy).collect();
    for sheet in &sheets {
        if css.len() + sheet.len() <= MAX_CSS_BYTES {
            css::prune(sheet, &page.parts.names, &mut css);
        }
    }
    for sheet in &sheets {
        css::add_keyframes(sheet, &mut css);
    }
    css::drop_unused_variables(css, &String::from_utf8_lossy(&page.html))
}
