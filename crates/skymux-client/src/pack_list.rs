//! What SkyMux packs for a flight by itself: the choices someone made, the pages they asked for
//! that could not load yet, and the sites they open often.
//!
//! This is one file beside the saved pages. It never leaves the device. What the relay sees is the
//! addresses of the pages that it is asked to load.

use crate::saved::{now, SavedPage, SavedPages};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use url::Url;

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
const MAX_SKIPPED: usize = 500;
/// A page that did not load for this long is no longer wanted.
const LATER_FOR: u64 = 14 * DAY;
const FIRST_RETRY: u64 = 30;
const LAST_RETRY: u64 = 60 * 60;

/// Protects the file from two changes at once in this process.
static CHANGING: Mutex<()> = Mutex::new(());

/// Everything is off until someone turns it on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PackChoices {
    /// Keep picked pages current, and pack what the other choices allow.
    pub is_on: bool,
    /// Also pack the stories that those pages link to.
    pub links: bool,
    /// Remember which sites are opened often, on this device only, and pack their front pages.
    pub sites: bool,
    pub mobile_data: bool,
}

/// A page to load as soon as there is a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaterPage {
    pub url: String,
    /// Why SkyMux stopped trying.
    pub problem: Option<String>,
    added_at: u64,
    tries: u32,
    next_try_at: u64,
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
    /// In seconds since 1970, or 0.
    pub packed_at: u64,
    pub problem: Option<String>,
    /// Space that all saved pages take.
    pub bytes: u64,
    /// How many of them SkyMux packed by itself.
    pub packed: usize,
}

fn path(saved: &SavedPages) -> PathBuf {
    saved.dir().join(FILE)
}

impl PackList {
    /// A damaged or missing file is an empty list, with everything off.
    pub(crate) fn read(saved: &SavedPages) -> Self {
        let file = fs::read(path(saved)).unwrap_or_default();
        serde_json::from_slice(&file).unwrap_or_default()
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
        if !choices.sites {
            self.sites.clear();
        }
        self.choices = choices;
    }

    pub(crate) fn pack_soon(&mut self) {
        self.packed_at = 0;
        self.changes = self.changes.wrapping_add(1);
    }

    /// Ask for a page that has passed the check for secrets. Asking again starts over.
    pub(crate) fn add_later(&mut self, url: String) {
        self.forget_later(&url);
        self.skipped.retain(|skipped| *skipped != url);
        let len = self.later.len();
        self.later.drain(..len.saturating_sub(MAX_LATER - 1));
        self.later.push(LaterPage {
            url,
            problem: None,
            added_at: now(),
            tries: 0,
            next_try_at: 0,
        });
    }

    pub(crate) fn forget_later(&mut self, url: &str) {
        self.later.retain(|page| page.url != url);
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

    fn waiting(&self) -> impl Iterator<Item = &LaterPage> {
        self.later.iter().filter(|page| page.problem.is_none())
    }

    /// The pages to try now.
    pub(crate) fn due(&self) -> Vec<String> {
        let now = now();
        // A clock that was set back must not hold a page up for longer than the longest pause.
        let is_due = |page: &&LaterPage| {
            page.next_try_at <= now || page.next_try_at > now.saturating_add(LAST_RETRY)
        };
        self.waiting()
            .filter(is_due)
            .map(|p| p.url.clone())
            .collect()
    }

    /// Time until the next page is due, if any is waiting.
    pub(crate) fn next_due(&self) -> Option<Duration> {
        let next = self.waiting().map(|page| page.next_try_at).min()?;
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
        self.choices.sites && self.sites.get(site).and_then(|days| days.last()) != Some(&today)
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
    /// No longer load it.
    ForgetLater(String),
    /// Someone opened this address in the app's own browser.
    Visited(String),
    /// A page was picked, so its stories are wanted.
    PackSoon,
    /// Remove every page that SkyMux packed by itself.
    RemovePacked,
}

/// The site of an address, such as `https://example.com`.
pub(crate) fn site_of(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// What the folder `saved` holds, and what SkyMux packs there.
pub fn pack_status(saved: &SavedPages) -> io::Result<PackStatus> {
    let list = PackList::read(saved);
    let pages = saved.list()?;
    Ok(PackStatus {
        choices: list.choices,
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

        list.choose(PackChoices {
            sites: true,
            ..PackChoices::default()
        });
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

        list.choose(PackChoices::default());
        assert!(list.sites.is_empty(), "kept after it was turned off");
    }

    #[test]
    fn a_page_for_later_waits_longer_after_each_failure() {
        let mut list = PackList::default();
        assert_eq!(list.next_due(), None);
        list.add_later("https://a.b/".to_string());
        list.add_later("https://a.b/".to_string());
        assert_eq!(list.due(), ["https://a.b/"]);
        let mut waits = Vec::new();
        for _ in 0..12 {
            list.note_failure("https://a.b/", "No answer".to_string(), false);
            waits.push(list.next_due().unwrap().as_secs().div_ceil(10) * 10);
        }
        assert_eq!(waits[..3], [30, 60, 120]);
        assert_eq!(waits[11], 3600);
        assert!(list.due().is_empty());

        list.note_failure("https://a.b/", "Only works in full".to_string(), true);
        assert_eq!(list.next_due(), None);
        assert_eq!(list.later[0].problem.as_deref(), Some("Only works in full"));
    }

    #[test]
    fn a_damaged_file_turns_everything_off() {
        let saved = temp("damaged");
        assert!(!PackList::read(&saved).choices.is_on);
        let on = PackChoices {
            is_on: true,
            ..PackChoices::default()
        };
        PackList::change(&saved, |list| list.choose(on)).unwrap();
        assert!(PackList::read(&saved).choices.is_on);
        fs::write(path(&saved), "{").unwrap();
        assert!(!PackList::read(&saved).choices.is_on);
        let _ = fs::remove_dir_all(saved.dir());
    }
}
