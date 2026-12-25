//! What SkyMux packs for a flight by itself: the choices someone made, the pages they asked for
//! that could not load yet, and the sites they open often.
//!
//! This is one file beside the saved pages. It never leaves the device. What the relay sees is the
//! addresses of the pages that it is asked to load.

use crate::saved::{now, PageKind, SavedPage, SavedPages};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use url::{Host, Url};

const FILE: &str = "pack.json";
const DAY: u64 = 24 * 60 * 60;
/// Days that count when SkyMux works out which sites someone opens often.
const REMEMBERED_DAYS: u64 = 30;
/// Opening a site on this many of those days is often.
const OFTEN: usize = 3;
/// Sites opened often that are packed, the most frequent ones.
const MAX_OFTEN: usize = 10;
const MAX_SITES: usize = 300;
const MAX_LATER: usize = 100;
/// Kept pages have places of their own, so that they never push out one that someone asked for.
const MAX_KEPT_LATER: usize = 50;
const MAX_SKIPPED: usize = 500;
/// A page that did not load for this long is no longer wanted.
const LATER_FOR: u64 = 14 * DAY;
const FIRST_RETRY: u64 = 30;
const LAST_RETRY: u64 = 60 * 60;
/// Endings of names that only work inside a home or an office.
const PRIVATE_ENDINGS: [&str; 9] = [
    ".local",
    ".localhost",
    ".internal",
    ".intranet",
    ".private",
    ".corp",
    ".home",
    ".lan",
    ".home.arpa",
];

/// Protects the file from two changes at once in this process.
static CHANGING: Mutex<()> = Mutex::new(());

/// Packing is off until someone turns it on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PackChoices {
    /// Keep picked pages current, and pack what the other choices allow.
    pub is_on: bool,
    /// Also pack the stories that those pages link to.
    pub links: bool,
    /// Remember which sites are opened often, on this device only, and pack their front pages.
    pub sites: bool,
    pub mobile_data: bool,
    /// Load kept pages over mobile data too. Works while `is_on` is false.
    pub kept_on_mobile_data: bool,
    /// While someone reads an Express page, load the pages they may open next. Has nothing to do
    /// with packing, so it works without `is_on`.
    pub next_pages: bool,
}

impl Default for PackChoices {
    fn default() -> Self {
        Self {
            next_pages: true,
            ..Self::NONE
        }
    }
}

impl PackChoices {
    /// SkyMux loads nothing by itself.
    const NONE: Self = Self {
        is_on: false,
        links: false,
        sites: false,
        mobile_data: false,
        kept_on_mobile_data: false,
        next_pages: false,
    };

    /// Whether opened sites are counted. Their choice is out of sight while packing is off.
    fn counts_sites(self) -> bool {
        self.is_on && self.sites
    }

    /// Whether SkyMux may load a page of this kind by itself. `is_metered` is `None` where nobody
    /// has said whether data costs money.
    pub(crate) fn allow(self, kind: PageKind, is_metered: Option<bool>) -> bool {
        let is_wanted = match kind {
            PageKind::Picked => true,
            PageKind::Later => return true,
            // Nobody waits for it, so it never costs money without a yes.
            PageKind::Kept => {
                return is_metered.is_some_and(|costs| !costs || self.kept_on_mobile_data)
            }
            PageKind::Visited => self.sites,
            PageKind::Linked => self.links,
        };
        self.is_on && is_wanted && is_metered.is_some_and(|costs| !costs || self.mobile_data)
    }
}

/// A page to load as soon as there is a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaterPage {
    pub url: String,
    /// Why SkyMux stopped trying.
    pub problem: Option<String>,
    /// SkyMux kept it because it did not open for lack of a connection. An app then says when it is
    /// here.
    #[serde(default)]
    pub is_kept: bool,
    added_at: u64,
    tries: u32,
    next_try_at: u64,
}

impl LaterPage {
    pub(crate) fn kind(&self) -> PageKind {
        if self.is_kept {
            PageKind::Kept
        } else {
            PageKind::Later
        }
    }
}

/// What the browser of this device calls itself, for pages that load while no browser asks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Browser {
    pub(crate) user_agent: String,
    pub(crate) accept_language: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PackList {
    pub(crate) choices: PackChoices,
    pub(crate) later: Vec<LaterPage>,
    /// Kept pages that have loaded and that nobody has seen yet, the oldest first.
    arrived: Vec<String>,
    /// When SkyMux last packed, or 0 to do it at the next chance.
    pub(crate) packed_at: u64,
    /// Why the last packing did not finish.
    pub(crate) problem: Option<String>,
    pub(crate) browser: Browser,
    /// Counts what [`PackList::pack_soon`] was called for.
    pub(crate) changes: u64,
    /// The days on which each site was opened, counted from 1970.
    sites: BTreeMap<String, Vec<u64>>,
    /// Pages that someone removed or that have no small version, which are not packed again.
    skipped: Vec<String>,
}

/// What an app shows about packing.
#[derive(Debug, Clone, Serialize)]
pub struct PackStatus {
    #[serde(flatten)]
    pub choices: PackChoices,
    pub later: Vec<LaterPage>,
    /// Kept pages that have loaded and that nobody has seen yet, the oldest first.
    pub arrived: Vec<ArrivedPage>,
    /// In seconds since 1970, or 0.
    pub packed_at: u64,
    pub problem: Option<String>,
    /// Space that all saved pages take.
    pub bytes: u64,
    /// How many of them SkyMux packed by itself.
    pub packed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArrivedPage {
    pub url: String,
    pub title: String,
}

fn path(saved: &SavedPages) -> PathBuf {
    saved.dir().join(FILE)
}

impl PackList {
    /// Without a file, nobody has chosen anything yet. A file that can't be read is an empty list with
    /// everything off, because it may have said so.
    pub(crate) fn read(saved: &SavedPages) -> Self {
        let list = match fs::read(path(saved)) {
            Ok(file) => serde_json::from_slice(&file).ok(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(Self::default()),
            Err(_) => None,
        };
        list.unwrap_or_else(|| Self {
            choices: PackChoices::NONE,
            ..Self::default()
        })
    }

    pub(crate) fn change<T>(
        saved: &SavedPages,
        change: impl FnOnce(&mut Self) -> T,
    ) -> io::Result<T> {
        let _changing = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
        let mut list = Self::read(saved);
        let result = change(&mut list);
        saved.replace(&path(saved), &serde_json::to_vec(&list)?)?;
        Ok(result)
    }

    pub(crate) fn choose(&mut self, choices: PackChoices) {
        if choices != self.choices {
            self.pack_soon();
        }
        if !choices.counts_sites() {
            self.sites.clear();
        }
        if !choices.is_on {
            self.skipped.clear();
        }
        self.choices = choices;
    }

    pub(crate) fn pack_soon(&mut self) {
        self.packed_at = 0;
        self.changes = self.changes.wrapping_add(1);
    }

    /// Ask for a page that has passed the check for secrets. Asking again starts over.
    pub(crate) fn add_later(&mut self, url: String) {
        self.add(url, false);
    }

    /// Keep a page that did not open. One that someone asked for already stays as it is.
    pub(crate) fn keep(&mut self, url: String) {
        let is_asked_for = |page: &LaterPage| page.url == url && !page.is_kept;
        if !self.later.iter().any(is_asked_for) {
            self.see(&url);
            self.add(url, true);
        }
    }

    fn add(&mut self, url: String, is_kept: bool) {
        self.forget_later(&url);
        self.skipped.retain(|skipped| *skipped != url);
        let max = if is_kept { MAX_KEPT_LATER } else { MAX_LATER };
        let alike = self.later.iter().filter(|page| page.is_kept == is_kept);
        if alike.count() >= max {
            // The oldest comes first.
            let oldest = self.later.iter().position(|page| page.is_kept == is_kept);
            oldest.map(|n| self.later.remove(n));
        }
        self.later.push(LaterPage {
            url,
            problem: None,
            is_kept,
            added_at: now(),
            tries: 0,
            next_try_at: 0,
        });
    }

    pub(crate) fn forget_later(&mut self, url: &str) {
        self.later.retain(|page| page.url != url);
    }

    /// Forget kept pages that nobody wants any longer or that are gone. Returns whether there were any.
    fn forget_old(&mut self, pages: &[SavedPage]) -> bool {
        let before = self.later.len() + self.arrived.len();
        let oldest = now().saturating_sub(LATER_FOR);
        self.later
            .retain(|page| !page.is_kept || page.added_at >= oldest);
        self.arrived
            .retain(|url| pages.iter().any(|page| page.url == *url));
        self.later.len() + self.arrived.len() < before
    }

    /// Note that a kept page is here now. It is no news to someone who took it off the list meanwhile,
    /// for example because it opened after all.
    pub(crate) fn arrive(&mut self, url: String) {
        if !self.later.iter().any(|page| page.url == url) {
            return;
        }
        self.forget_later(&url);
        self.see(&url);
        let len = self.arrived.len();
        self.arrived.drain(..len.saturating_sub(MAX_LATER - 1));
        self.arrived.push(url);
    }

    /// Someone opened the page, so it is no longer news.
    pub(crate) fn see(&mut self, url: &str) {
        self.arrived.retain(|arrived| arrived != url);
    }

    pub(crate) fn see_all(&mut self) {
        self.arrived.clear();
    }

    /// Note that a page did not load. It is tried again, unless `for_good`.
    pub(crate) fn note_failure(&mut self, url: &str, problem: String, for_good: bool) {
        let Some(page) = self.later.iter_mut().find(|page| page.url == url) else {
            return;
        };
        let now = now();
        if for_good || now.saturating_sub(page.added_at) > LATER_FOR {
            page.problem = Some(problem);
            return;
        }
        let wait = FIRST_RETRY.saturating_mul(1 << page.tries.min(10));
        page.tries += 1;
        page.next_try_at = now + wait.min(LAST_RETRY);
    }

    /// The pages that may load on this network. `is_metered` is as in [`PackChoices::allow`].
    fn waiting(&self, is_metered: Option<bool>) -> impl Iterator<Item = &LaterPage> {
        self.later.iter().filter(move |page| {
            page.problem.is_none() && self.choices.allow(page.kind(), is_metered)
        })
    }

    /// The pages to try now.
    pub(crate) fn due(&self, is_metered: Option<bool>) -> Vec<(String, PageKind)> {
        let now = now();
        // A clock that was set back must not hold a page up for longer than the longest pause.
        let is_due = |page: &&LaterPage| {
            page.next_try_at <= now || page.next_try_at > now.saturating_add(LAST_RETRY)
        };
        self.waiting(is_metered)
            .filter(is_due)
            .map(|page| (page.url.clone(), page.kind()))
            .collect()
    }

    /// Time until the next page is due, if any is waiting.
    pub(crate) fn next_due(&self, is_metered: Option<bool>) -> Option<Duration> {
        let next = self
            .waiting(is_metered)
            .map(|page| page.next_try_at)
            .min()?;
        Some(Duration::from_secs(
            next.saturating_sub(now()).min(LAST_RETRY),
        ))
    }

    /// Do not pack this page again.
    pub(crate) fn skip(&mut self, url: &str) {
        if !self.skips(url) {
            let len = self.skipped.len();
            self.skipped.drain(..len.saturating_sub(MAX_SKIPPED - 1));
            self.skipped.push(url.to_string());
        }
    }

    pub(crate) fn skips(&self, url: &str) -> bool {
        self.skipped.iter().any(|skipped| skipped == url)
    }

    /// Whether noting a visit to `site` now would change anything.
    pub(crate) fn wants_visit(&self, site: &str) -> bool {
        let today = now() / DAY;
        let last_day = self.sites.get(site).and_then(|days| days.last());
        self.choices.counts_sites() && last_day != Some(&today)
    }

    /// Remember that someone opened a site today. Keeps the site, never the page.
    pub(crate) fn note_visit(&mut self, site: &str) {
        if self.wants_visit(site) {
            self.note_visit_on(site, now() / DAY);
        }
    }

    fn note_visit_on(&mut self, site: &str, today: u64) {
        let days = self.sites.entry(site.to_string()).or_default();
        days.push(today);
        self.sites.retain(|_, days| {
            days.retain(|day| day + REMEMBERED_DAYS > today);
            !days.is_empty()
        });
        if self.sites.len() > MAX_SITES {
            let last_day = |(_, days): &(&String, &Vec<u64>)| days.last().copied();
            let oldest = self.sites.iter().min_by_key(last_day);
            if let Some(oldest) = oldest.map(|(site, _)| site.clone()) {
                self.sites.remove(&oldest);
            }
        }
    }

    /// The front pages of the sites that someone opens often, the most frequent first.
    pub(crate) fn often(&self) -> Vec<String> {
        let today = now() / DAY;
        let recent = |days: &Vec<u64>| days.iter().filter(|d| *d + REMEMBERED_DAYS > today).count();
        let mut often: Vec<_> = self
            .sites
            .iter()
            .map(|(s, days)| (recent(days), s))
            .collect();
        often.retain(|(days, _)| *days >= OFTEN);
        often.sort_by(|a, b| (b.0, a.1).cmp(&(a.0, b.1)));
        often.truncate(MAX_OFTEN);
        often.iter().map(|(_, site)| format!("{site}/")).collect()
    }
}

/// One thing that an app changes in the list.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackChange {
    Choices(PackChoices),
    /// Load the page at this address once there is a connection.
    Later(String),
    /// The page at this address did not open for lack of a connection. Load it once there is one.
    Keep(String),
    /// No longer load it.
    ForgetLater(String),
    /// Someone opened this kept page.
    Seen(String),
    /// Someone saw the list of kept pages.
    AllSeen,
    /// Someone opened this address in the app's own browser.
    Visited(String),
    /// A page was picked, so its stories are wanted.
    PackSoon,
    /// Remove every page that SkyMux packed by itself.
    RemovePacked,
}

/// Whether part of a host name looks made up by a machine, as in a private preview or sharing link.
fn is_random(label: &str) -> bool {
    let digits = label.bytes().filter(u8::is_ascii_digit).count();
    let letters = label.bytes().filter(u8::is_ascii_alphabetic).count();
    digits >= 3 && letters >= 1 && digits + letters >= 16 && !label.starts_with("xn--")
}

/// The site of an address, such as `https://example.com`. `None` for one that the relay should not
/// hear of without being asked: a device or service at home or at work, or a name like a secret.
pub(crate) fn public_site(url: &Url) -> Option<String> {
    let Some(Host::Domain(host)) = url.host() else {
        return None;
    };
    let host = host.trim_end_matches('.');
    let is_private = !host.contains('.')
        || PRIVATE_ENDINGS.iter().any(|end| host.ends_with(end))
        || host.split('.').any(is_random);
    (!is_private).then(|| url.origin().ascii_serialization())
}

/// What the folder `saved` holds, and what SkyMux packs there.
pub fn pack_status(saved: &SavedPages) -> io::Result<PackStatus> {
    let mut list = PackList::read(saved);
    let pages = saved.list()?;
    if list.forget_old(&pages) {
        PackList::change(saved, |list| list.forget_old(&pages))?;
    }
    Ok(PackStatus {
        choices: list.choices,
        arrived: list
            .arrived
            .iter()
            .filter_map(|url| pages.iter().find(|page| page.url == *url))
            .map(|page| ArrivedPage {
                url: page.url.clone(),
                title: page.title.clone(),
            })
            .collect(),
        later: list.later,
        packed_at: list.packed_at,
        problem: list.problem,
        bytes: pages.iter().map(|page| page.bytes).sum(),
        packed: pages.iter().filter(|page| page.kind.is_packed()).count(),
    })
}

/// Remove a page. One that SkyMux packed by itself does not come back.
pub fn remove_page(saved: &SavedPages, url: &str) -> io::Result<bool> {
    let is_packed = |page: &SavedPage| page.url == url && page.kind.is_packed();
    if saved.list()?.iter().any(is_packed) {
        PackList::change(saved, |list| list.skip(url))?;
    }
    saved.remove(url)
}

/// Remove every page that SkyMux packed by itself. Those that someone asked for stay.
pub(crate) fn remove_packed(saved: &SavedPages) -> io::Result<()> {
    for page in saved.list()? {
        if page.kind.is_packed() {
            saved.remove(&page.url)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> SavedPages {
        let dir = format!("skymux-pack-list-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(dir);
        let _ = fs::remove_dir_all(&dir);
        SavedPages::new(dir)
    }

    #[test]
    fn sites_count_once_a_day_and_only_with_permission() {
        let mut list = PackList::default();
        list.note_visit("https://a.b");
        assert!(list.sites.is_empty(), "nobody allowed this");

        let mut choices = PackChoices {
            sites: true,
            ..PackChoices::default()
        };
        list.choose(choices);
        list.note_visit("https://a.b");
        assert!(list.sites.is_empty(), "packing is off");
        choices.is_on = true;
        list.choose(choices);
        let today = now() / DAY;
        list.note_visit("https://a.b");
        list.note_visit("https://a.b");
        assert_eq!(list.sites["https://a.b"], [today]);
        for day in [today - 40, today - 2, today - 1, today] {
            list.note_visit_on("https://often.example", day);
        }
        for day in [today - 40, today - 39, today - 38] {
            list.note_visit_on("https://once.example", day);
        }
        assert_eq!(list.often(), ["https://often.example/"]);

        list.skip("https://a.b/removed");
        choices.is_on = false;
        list.choose(choices);
        assert!(list.sites.is_empty(), "kept after packing was turned off");
        assert!(!list.skips("https://a.b/removed"));
    }

    #[test]
    fn addresses_of_kept_pages_leave_the_device() {
        let saved = temp("old");
        PackList::change(&saved, |list| {
            list.keep("https://a.b/kept".to_string());
            list.keep("https://a.b/gone".to_string());
            list.arrive("https://a.b/gone".to_string());
            list.add_later("https://a.b/asked".to_string());
            for page in &mut list.later {
                page.added_at -= LATER_FOR + 60;
            }
        })
        .unwrap();
        assert_eq!(pack_status(&saved).unwrap().later.len(), 1);
        let file = fs::read_to_string(path(&saved)).unwrap();
        assert!(file.contains("https://a.b/asked"), "{file}");
        assert!(
            !file.contains("a.b/kept") && !file.contains("gone"),
            "{file}"
        );
        fs::remove_dir_all(saved.dir()).unwrap();
    }

    #[test]
    fn kept_pages_take_no_place_of_one_that_someone_asked_for() {
        let mut list = PackList::default();
        list.add_later("https://a.b/asked".to_string());
        for n in 0..=MAX_LATER {
            list.keep(format!("https://a.b/{n}"));
        }
        assert_eq!(list.later.len(), MAX_KEPT_LATER + 1);
        assert_eq!(list.later[0].url, "https://a.b/asked");
        assert_eq!(list.later[1].url, "https://a.b/51");
    }

    #[test]
    fn kept_pages_wait_for_free_data_and_are_news_until_seen() {
        let mut list = PackList::default();
        list.keep("https://a.b/kept".to_string());
        list.add_later("https://a.b/asked".to_string());
        list.keep("https://a.b/asked".to_string());
        let due = |list: &PackList, is_metered| {
            let due = list.due(is_metered).into_iter();
            due.map(|(_, kind)| kind).collect::<Vec<_>>()
        };
        let both = [PageKind::Kept, PageKind::Later];
        assert_eq!(due(&list, Some(false)), both);
        for costs in [None, Some(true)] {
            assert_eq!(due(&list, costs), [PageKind::Later], "{costs:?}");
        }
        list.forget_later("https://a.b/asked");
        assert_eq!(
            list.next_due(Some(true)),
            None,
            "would look again and again"
        );
        list.choose(PackChoices {
            kept_on_mobile_data: true,
            ..PackChoices::default()
        });
        assert_eq!(due(&list, Some(true)), [PageKind::Kept]);
        assert_eq!(due(&list, None), []);

        list.arrive("https://a.b/kept".to_string());
        list.arrive("https://a.b/opened-meanwhile".to_string());
        assert!(list.later.is_empty());
        assert_eq!(list.arrived, ["https://a.b/kept"]);
        list.keep("https://a.b/kept".to_string());
        assert!(list.arrived.is_empty(), "wanted anew");
    }

    #[test]
    fn private_names_are_not_sites() {
        let site = |url: &str| public_site(&Url::parse(url).unwrap());
        for public in [
            "https://www.example.com",
            "https://24.example",
            "http://xn--80aaagc0bmbd2ab4aeyf3d.example",
        ] {
            assert_eq!(site(&format!("{public}/a?b")).as_deref(), Some(public));
        }
        for private in [
            "http://192.168.1.1/",
            "http://[fe80::1]/",
            "http://router/",
            "https://wiki.corp.internal/",
            "https://nas.local./",
            "https://printer.home.arpa/",
            "https://3f2b8c1e-9a47-4d55-8e21-0c6b7f9d1a2e.example.com/",
        ] {
            assert_eq!(site(private), None, "{private}");
        }
    }

    #[test]
    fn a_page_for_later_waits_longer_after_each_failure() {
        let mut list = PackList::default();
        assert_eq!(list.next_due(None), None);
        list.add_later("https://a.b/".to_string());
        list.add_later("https://a.b/".to_string());
        assert_eq!(list.due(None).len(), 1);
        let mut waits = Vec::new();
        for _ in 0..12 {
            list.note_failure("https://a.b/", "No answer".to_string(), false);
            waits.push(list.next_due(None).unwrap().as_secs().div_ceil(10) * 10);
        }
        assert_eq!(waits[..3], [30, 60, 120]);
        assert_eq!(waits[11], 3600);
        assert!(list.due(None).is_empty());

        list.note_failure("https://a.b/", "Only works in full".to_string(), true);
        assert_eq!(list.next_due(None), None);
        assert_eq!(list.later[0].problem.as_deref(), Some("Only works in full"));
    }

    #[test]
    fn a_damaged_file_turns_everything_off() {
        let saved = temp("damaged");
        assert_eq!(PackList::read(&saved).choices, PackChoices::default());
        let on = PackChoices {
            is_on: true,
            ..PackChoices::default()
        };
        PackList::change(&saved, |list| list.choose(on)).unwrap();
        assert!(PackList::read(&saved).choices.is_on);
        fs::write(path(&saved), "{").unwrap();
        assert_eq!(PackList::read(&saved).choices, PackChoices::NONE);
        let _ = fs::remove_dir_all(saved.dir());
    }
}
