//! Packs pages for a flight without being asked each time: keeps picked pages current, adds the
//! stories they link to and the sites someone opens often, and loads what they asked for while
//! there was no connection. Everything here is off until someone turns it on, except for the pages
//! they asked for one by one.

use crate::config::ExpressLoader;
use crate::lan_share::is_on_iphone_hotspot;
use crate::pack_list::{public_site, remove_packed, Browser, PackChange, PackList};
use crate::proxy::express::{
    holds_private_text, is_action, read_page_address, save_page, story_links, take_turns,
    ExpressRoute, SaveError,
};
use crate::saved::{PageKind, SavedPage, SavedPages};
use anyhow::{anyhow, Result};
use skymux_core::CarrierPool;
use std::collections::HashSet;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Notify, Semaphore};
use tokio::task::JoinSet;
use url::Url;

/// Time between two packings, whichever way they were started.
const REPEAT: Duration = Duration::from_secs(3 * 60 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How often to look whether the connection has become good enough to pack on.
const LOOK_AGAIN: Duration = Duration::from_secs(10 * 60);
/// Picked pages and front pages that were current this recently are left alone.
const FRESH_FOR: Duration = Duration::from_secs(30 * 60);
/// Stories change little after they appear.
const STORY_FRESH_FOR: Duration = Duration::from_secs(24 * 60 * 60);
/// A packed page that nothing links to any more stays this long.
const KEPT_FOR: Duration = Duration::from_secs(3 * 24 * 60 * 60);
/// Half of what the relay allows one person, so that reading goes on meanwhile.
const PARALLEL: usize = 2;
/// A round trip longer than this is a satellite far away, where every byte is needed for reading.
const GOOD_LINK_MS: f64 = 350.0;
/// Stories from each page.
const MAX_PER_PAGE: usize = 12;
const MAX_PACKED_PAGES: usize = 100;
const MAX_PACKED_BYTES: u64 = 50 * 1024 * 1024;
/// About what one packed page takes, for making room in advance.
const USUAL_PAGE_BYTES: u64 = 200 * 1024;

/// Loads pages into the folder.
#[derive(Clone)]
pub(crate) struct Packer {
    pub(crate) route: ExpressRoute,
    pub(crate) saved: SavedPages,
    /// Whether data costs money on this network. `None` until a phone's app says so, because only
    /// the app knows.
    pub(crate) is_metered: watch::Receiver<Option<bool>>,
}

/// What came of a round of loading.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PackReport {
    pub loaded: usize,
    pub failed: usize,
    /// Why it stopped early, or did not start.
    pub problem: Option<String>,
}

impl PackReport {
    fn add(&mut self, more: Self) {
        self.loaded += more.loaded;
        self.failed += more.failed;
        self.problem = more.problem;
    }
}

/// Whether every other page would fail for the same reason.
fn stops_all(error: &SaveError) -> bool {
    matches!(
        error,
        SaveError::NoRelay | SaveError::TurnedOff | SaveError::Storage(_)
    )
}

/// Whether trying the same page again is pointless.
fn is_for_good(error: &SaveError) -> bool {
    matches!(
        error,
        SaveError::NotAnAddress | SaveError::PrivateAddress | SaveError::NoSimpleVersion
    )
}

fn needs_update(page: &SavedPage) -> bool {
    page.age() >= FRESH_FOR
}

impl Packer {
    async fn on_disk<T: Send + 'static>(
        &self,
        work: impl FnOnce(&SavedPages) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let saved = self.saved.clone();
        let task = tokio::task::spawn_blocking(move || work(&saved));
        task.await.map_err(io::Error::other)?
    }

    async fn list(&self) -> io::Result<PackList> {
        self.on_disk(|saved| Ok(PackList::read(saved))).await
    }

    async fn change(&self, change: impl FnOnce(&mut PackList) + Send + 'static) -> io::Result<()> {
        self.on_disk(|saved| PackList::change(saved, change)).await
    }

    /// Whether `url` may still be loaded. Someone can turn packing off, or walk away from the Wi-Fi,
    /// in the middle of a round.
    async fn may_load(&self, url: &str, kind: PageKind) -> bool {
        let Ok(list) = self.list().await else {
            return false;
        };
        let is_wanted = !matches!(kind, PageKind::Later | PageKind::Kept)
            || list.later.iter().any(|page| page.url == url);
        is_wanted && list.choices.allow(kind, *self.is_metered.borrow())
    }

    async fn is_due(&self) -> io::Result<bool> {
        let since = crate::saved::now().saturating_sub(self.list().await?.packed_at);
        Ok(since >= REPEAT.as_secs())
    }

    /// Load the pages that someone asked for while there was no connection, or `only_kept` ones.
    async fn load_later(&self, only_kept: bool) -> io::Result<PackReport> {
        self.on_disk(SavedPages::drop_old_kept).await?;
        let list = self.list().await?;
        let mut due = list.due(*self.is_metered.borrow());
        due.retain(|(_, kind)| !only_kept || *kind == PageKind::Kept);
        self.load(due, &list.browser).await
    }

    /// Keep picked pages current and add what the choices allow.
    pub(crate) async fn pack(&self) -> io::Result<PackReport> {
        let list = self.list().await?;
        if !list.choices.is_on {
            return Ok(PackReport::default());
        }
        let mut pages = self.on_disk(SavedPages::list).await?;
        let changes = list.changes;
        // The front pages come first, because the stories are found on them.
        let have: HashSet<&str> = pages.iter().map(|page| &*page.url).collect();
        // Whoever sent an unchecked page could have written its links.
        let picked = pages
            .iter()
            .filter(|p| p.kind == PageKind::Picked && !p.is_unchecked);
        let mut fronts: Vec<_> = picked
            .filter(|page| needs_update(page))
            .map(|page| (page.url.clone(), PageKind::Picked))
            .collect();
        let often: Vec<_> = list
            .often()
            .into_iter()
            .filter(|u| !list.skips(u))
            .collect();
        for url in &often {
            let old = pages.iter().find(|page| page.url == *url);
            if old.is_none_or(|page| page.kind.is_packed() && needs_update(page)) {
                fronts.push((url.clone(), PageKind::Visited));
            }
        }
        let new = often.iter().filter(|url| !have.contains(&***url)).count();
        self.make_room(&pages, &often, new).await?;
        let mut report = self.load(fronts, &list.browser).await?;

        if list.choices.links && report.problem.is_none() {
            let list = self.list().await?;
            let stories = self.find_stories(&list, &often).await?;
            pages = self.on_disk(SavedPages::list).await?;
            let mut wanted = stories.clone();
            wanted.extend(often);
            let is_fresh = |url: &String| {
                let old = pages.iter().find(|page| page.url == *url);
                old.is_some_and(|page| !page.kind.is_packed() || page.age() < STORY_FRESH_FOR)
            };
            let missing: Vec<_> = stories.into_iter().filter(|url| !is_fresh(url)).collect();
            self.make_room(&pages, &wanted, missing.len()).await?;
            let missing = missing.into_iter().map(|url| (url, PageKind::Linked));
            let more = self.load(missing.collect(), &list.browser).await?;
            report.add(more);
        }
        let problem = report.problem.clone();
        let is_metered = *self.is_metered.borrow();
        self.change(move |list| {
            // Something asked for meanwhile still has to be packed, and so does what a network that
            // costs money cut short.
            if list.changes == changes && list.choices.allow(PageKind::Picked, is_metered) {
                list.packed_at = crate::saved::now();
            }
            list.problem = problem;
        })
        .await?;
        Ok(report)
    }

    /// The stories that picked pages and front pages link to, the first of each page before the
    /// second of any.
    async fn find_stories(&self, list: &PackList, often: &[String]) -> io::Result<Vec<String>> {
        let (list, often) = (list.clone(), often.to_vec());
        self.on_disk(move |saved| {
            let pages = saved.list()?;
            // Whoever sent an unchecked page could have written its links.
            let picked = pages
                .iter()
                .filter(|p| p.kind == PageKind::Picked && !p.is_unchecked);
            let fronts = picked.map(|p| &p.url).chain(&often);
            let mut seen: HashSet<String> = fronts.clone().cloned().collect();
            let per_page: Vec<Vec<String>> = fronts
                .filter_map(|url| Some((url, saved.load(url)?.1)))
                .map(|(url, pieces)| {
                    let html: Vec<u8> = pieces.into_iter().flatten().flatten().collect();
                    let accept =
                        |link: &str| read_page_address(link).filter(|link| !list.skips(link));
                    story_links(url, &String::from_utf8_lossy(&html), MAX_PER_PAGE, accept)
                })
                .collect();
            let mut stories = take_turns(per_page);
            stories.retain(|url| seen.insert(url.clone()));
            stories.truncate(MAX_PACKED_PAGES - often.len());
            Ok(stories)
        })
        .await
    }

    /// Remove packed pages that are no longer wanted and are old, or in the way of `new` ones.
    async fn make_room(
        &self,
        pages: &[SavedPage],
        wanted: &[String],
        new: usize,
    ) -> io::Result<()> {
        let mut packed: Vec<_> = pages.iter().filter(|p| p.kind.is_packed()).collect();
        packed.sort_by_key(|page| page.saved_at);
        let mut count = packed.len() + new;
        let mut bytes = packed.iter().map(|page| page.bytes).sum::<u64>();
        bytes += USUAL_PAGE_BYTES * new as u64;
        let mut unwanted = Vec::new();
        for page in packed {
            let is_in_the_way = count > MAX_PACKED_PAGES || bytes > MAX_PACKED_BYTES;
            if !wanted.contains(&page.url) && (is_in_the_way || page.age() > KEPT_FOR) {
                unwanted.push(page.url.clone());
                count -= 1;
                bytes -= page.bytes;
            }
        }
        self.on_disk(move |saved| {
            for url in unwanted {
                saved.remove(&url)?;
            }
            Ok(())
        })
        .await
    }

    /// Whether SkyMux may pack `url` by itself. A page that is here already may always change.
    async fn has_room(&self, url: &str) -> bool {
        let pages = self.on_disk(SavedPages::list).await.unwrap_or_default();
        if pages.iter().any(|page| page.url == url) {
            return true;
        }
        let packed = pages.iter().filter(|page| page.kind.is_packed());
        let (count, bytes) = packed.fold((0, 0), |(n, bytes), p| (n + 1, bytes + p.bytes));
        // The pages loading beside this one may each take their share too.
        let bytes = bytes + USUAL_PAGE_BYTES * PARALLEL as u64;
        count < MAX_PACKED_PAGES && bytes <= MAX_PACKED_BYTES
    }

    /// Load pages, a few at a time, and note in the list what became of each.
    async fn load(
        &self,
        pages: Vec<(String, PageKind)>,
        browser: &Browser,
    ) -> io::Result<PackReport> {
        let slots = Arc::new(Semaphore::new(PARALLEL));
        let is_stopped = Arc::new(AtomicBool::new(false));
        let mut loads = JoinSet::new();
        for (url, kind) in pages {
            let (packer, browser) = (self.clone(), browser.clone());
            let (slots, is_stopped) = (slots.clone(), is_stopped.clone());
            loads.spawn(async move {
                let _slot = slots.acquire().await;
                if is_stopped.load(Ordering::Relaxed)
                    || !packer.may_load(&url, kind).await
                    || (kind.is_packed() && !packer.has_room(&url).await)
                {
                    return None;
                }
                let result = save_page(&packer.route, &packer.saved, &url, kind, &browser).await;
                if result.as_ref().is_err_and(stops_all) {
                    is_stopped.store(true, Ordering::Relaxed);
                }
                Some((url, kind, result))
            });
        }
        let mut report = PackReport::default();
        // Notes each page as it ends, so that being stopped halfway loses nothing.
        while let Some(load) = loads.join_next().await {
            let Some((url, kind, result)) = load.map_err(io::Error::other)? else {
                continue;
            };
            let error = match result {
                Ok(()) => {
                    report.loaded += 1;
                    match kind {
                        PageKind::Later => {
                            self.change(move |list| list.forget_later(&url)).await?;
                        }
                        PageKind::Kept => self.change(move |list| list.arrive(url)).await?,
                        _ => {}
                    }
                    continue;
                }
                Err(error) => error,
            };
            report.failed += 1;
            // Nobody asks again for a kept page, so it must not wait for a server to change its mind.
            let for_good = is_for_good(&error)
                || (kind == PageKind::Kept && matches!(error, SaveError::TurnedOff));
            if stops_all(&error) {
                report.problem = Some(error.to_string());
            }
            if matches!(kind, PageKind::Later | PageKind::Kept) {
                let problem = error.to_string();
                self.change(move |list| list.note_failure(&url, problem, for_good))
                    .await?;
            } else if kind.is_packed() && for_good {
                self.change(move |list| list.skip(&url)).await?;
            }
        }
        Ok(report)
    }
}

/// Change the list. An address that is not one, or that may hold a secret, is an error.
pub fn change_pack_list(saved: &SavedPages, change: PackChange) -> Result<()> {
    let read =
        |url: &str| read_page_address(url).ok_or_else(|| anyhow!("not a page for the relay"));
    match change {
        PackChange::Choices(choices) => PackList::change(saved, |list| list.choose(choices))?,
        PackChange::Later(url) => {
            let url = read(&url)?;
            PackList::change(saved, |list| list.add_later(url))?;
        }
        PackChange::Keep(url) => {
            let url = read_kept_address(&url)
                .ok_or_else(|| anyhow!("not a page that SkyMux may load by itself"))?;
            PackList::change(saved, |list| list.keep(url))?;
        }
        PackChange::Seen(url) => {
            let url = read(&url)?;
            PackList::change(saved, |list| list.see(&url))?;
        }
        PackChange::AllSeen => PackList::change(saved, PackList::see_all)?,
        PackChange::ForgetLater(url) => PackList::change(saved, |list| list.forget_later(&url))?,
        PackChange::Visited(url) => {
            let site = public_site(&Url::parse(&read(&url)?)?);
            if let Some(site) = site.filter(|site| PackList::read(saved).wants_visit(site)) {
                PackList::change(saved, |list| list.note_visit(&site))?;
            }
        }
        PackChange::PackSoon => PackList::change(saved, PackList::pack_soon)?,
        PackChange::RemovePacked => remove_packed(saved)?,
    }
    Ok(())
}

/// The address of a page or search that SkyMux may load later without anyone watching. `None` for
/// one that may do something when it is opened, that says something about the reader, or that only
/// works in a home or an office.
fn read_kept_address(address: &str) -> Option<String> {
    let address = read_page_address(address)?;
    let url = Url::parse(&address).ok()?;
    // What someone searches for names nothing to do, as in "cancel flight". Elsewhere `q` can hold
    // anything, and some sites put a path there.
    let is_duckduckgo = url.as_str().starts_with("https://duckduckgo.com/?");
    let page = url.path().rsplit('/').next().unwrap_or("");
    let is_search = is_duckduckgo || page.contains("search");
    let is_words =
        |name: &str, value: &str| is_search && name == "q" && !value.contains(['/', '\\']);
    let mut judged = url.clone();
    let others = url.query_pairs().filter(|(n, v)| !is_words(n, v));
    judged.query_pairs_mut().clear().extend_pairs(others);
    let does_nothing = !is_action(&judged) && !holds_private_text(&url);
    let is_plain = public_site(&url).is_some() && does_nothing;
    if !is_plain {
        return None;
    }
    let words = url.query_pairs().find(|(name, _)| name == "q");
    if let Some((_, words)) = words.filter(|_| is_duckduckgo) {
        // Its usual results are empty without scripts. This is its own page for browsers without.
        let mut results = Url::parse("https://html.duckduckgo.com/html/").ok()?;
        results.query_pairs_mut().append_pair("q", &words);
        return Some(results.into());
    }
    Some(address)
}

/// Whether [`pack_once`] would load anything on such a connection.
pub fn wants_packing(saved: &SavedPages, is_metered: bool) -> bool {
    let list = PackList::read(saved);
    let is_allowed = !is_metered || list.choices.mobile_data;
    let mut due = list.due(Some(is_metered)).into_iter();
    (is_allowed && list.choices.is_on) || due.any(|(_, kind)| is_allowed || kind == PageKind::Kept)
}

/// One round for an app that is not running SkyMux otherwise: what people asked for, and then, on
/// a good connection, the packing that they turned on. `user_agent` and `accept_language` are what
/// the device's browser sends.
pub async fn pack_once(
    pool: &Arc<CarrierPool>,
    saved: SavedPages,
    loader: ExpressLoader,
    user_agent: String,
    accept_language: String,
    is_metered: bool,
) -> Result<PackReport> {
    let mut servers = JoinSet::new();
    let route = ExpressRoute::start(&mut servers, pool, loader)?;
    let packer = Packer {
        route,
        saved,
        is_metered: watch::channel(Some(is_metered)).1,
    };
    let browser = Browser {
        user_agent,
        accept_language,
    };
    packer.change(|list| list.browser = browser).await?;
    if tokio::time::timeout(CONNECT_TIMEOUT, pool.connected())
        .await
        .is_err()
    {
        return Err(anyhow!("the SkyMux server could not be reached"));
    }
    let choices = packer.list().await?.choices;
    let mut report = packer
        .load_later(is_metered && !choices.mobile_data)
        .await?;
    if report.problem.is_none() && packer.is_due().await? && is_good_link(pool).await {
        report.add(packer.pack().await?);
    }
    Ok(report)
}

/// Whether `pool` is good enough that packing on it takes nothing from anyone reading.
pub(crate) async fn is_good_link(pool: &CarrierPool) -> bool {
    pool.avg_rtt_ms().await < GOOD_LINK_MS
}

/// Load what people ask for as soon as there is a connection, and pack whenever that is allowed and
/// the connection is good. `changed` tells that the list has changed. Never returns.
pub(crate) async fn keep_packed(packer: Packer, pool: Arc<CarrierPool>, changed: Arc<Notify>) {
    loop {
        // Registered before looking, so that a change in between still counts.
        let change = changed.notified();
        tokio::pin!(change);
        change.as_mut().enable();
        let next = match look(&packer, &pool).await {
            Ok(next) => next,
            Err(e) => {
                tracing::debug!(error = %e, "cannot use the packing list");
                Some(LOOK_AGAIN)
            }
        };
        match next {
            Some(wait) => {
                let _ = tokio::time::timeout(wait, change).await;
            }
            None => change.await,
        }
    }
}

/// Do what is due. Returns when to look again, or `None` when only a change can bring more work.
async fn look(packer: &Packer, pool: &CarrierPool) -> io::Result<Option<Duration>> {
    let list = packer.list().await?;
    let is_metered = *packer.is_metered.borrow();
    let packs = list.choices.allow(PageKind::Picked, is_metered);
    if !packs && list.next_due(is_metered).is_none() {
        return Ok(None);
    }
    pool.connected().await;
    packer.load_later(false).await?;
    if packs && packer.is_due().await? && is_good_link(pool).await {
        // A computer is not told that a network is a phone sharing its mobile data, but an iPhone
        // gives itself away. Others look like any Wi-Fi.
        let is_hotspot = tokio::task::spawn_blocking(is_on_iphone_hotspot).await;
        if list.choices.mobile_data || !is_hotspot.unwrap_or(false) {
            packer.pack().await?;
        }
    }
    let next_later = packer.list().await?.next_due(is_metered);
    Ok(match (packs, next_later) {
        (true, Some(wait)) => Some(wait.min(LOOK_AGAIN)),
        (true, None) => Some(LOOK_AGAIN),
        (false, wait) => wait,
    }
    // Several pages can be due at once, and a failure must not turn this into a busy loop.
    .map(|wait| wait.max(Duration::from_secs(1))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_pages_and_searches_are_kept() {
        for page in [
            "https://a.b/news/senate-to-vote-on-aid-package",
            "https://a.b/search?q=cancel+flight&page=2",
        ] {
            assert_eq!(read_kept_address(page).as_deref(), Some(page));
        }
        assert_eq!(
            read_kept_address("https://duckduckgo.com/?q=cancel+flight&t=x").as_deref(),
            Some("https://html.duckduckgo.com/html/?q=cancel+flight")
        );
        for other in [
            "https://a.b/cart/delete?item=5",
            "https://a.b/newsletter?unsubscribe=1",
            "https://a.b/search?id=5&action=delete&q=5",
            "https://a.b/?q=logout",
            "https://a.b/search?q=node/5/delete",
            "https://a.b/do.php?q=vote&id=55",
            "https://a.b/search?q=me%40example.com",
            "https://a.b/search?q=4111+1111+1111+1111",
            "https://a.b/reset?token=1",
            "http://192.168.1.1/",
            "https://wiki.corp.internal/",
            "mailto:me@a.b",
        ] {
            assert_eq!(read_kept_address(other), None, "{other}");
        }
    }
}
