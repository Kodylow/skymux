//! Follows the dependencies from what is wanted, and chooses versions as npm does.

use super::list::{Effort, PackageList, Text, TooMuch};
use super::range;
use semver::Version;
use skymux_proto::packages::{Need, PackageVersions, PackagesRequest, MAX_RELEASES};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

/// Most packages in one install.
const MAX_PACKAGES: usize = 5000;
/// Most entries of dependency tables to follow. An install of 1,000 packages has about 5,000.
const MAX_WISHES: usize = 250_000;
/// Most memory for the lists of one search.
const MAX_BYTES: usize = 128 * 1024 * 1024;
/// About a second.
const MAX_EFFORT: u64 = 200_000_000;
const MAX_NAME_BYTES: usize = 214;

pub(super) const TOO_LATE: &str = "Looking up the packages took too long.";
pub(super) const TOO_MANY: &str = "That is more packages than the SkyMux server looks up at once.";

impl From<TooMuch> for &'static str {
    fn from(_: TooMuch) -> Self {
        TOO_MANY
    }
}

/// Whether the registry could have a package of this name. It becomes part of an address.
pub(super) fn is_name(name: &str) -> bool {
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

/// What npm does with a package that something asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Use {
    /// It only checks which version goes with another package.
    LooksAt,
    Installs,
}

struct Wish {
    name: Text,
    range: Text,
    how: Use,
}

pub(super) struct Search {
    node: Option<Version>,
    /// `None` for a package that the registry doesn't have, or doesn't show to everyone.
    lists: HashMap<Text, Option<Arc<PackageList>>>,
    /// What to choose once a list is here.
    waiting: HashMap<Text, BTreeSet<(Text, Use)>>,
    /// What counts only if something else needs the package.
    if_needed: HashMap<Text, BTreeSet<Text>>,
    chosen: BTreeMap<Text, BTreeMap<usize, Use>>,
    /// A list of work and no recursion: a package may need itself in thousands of versions.
    wishes: Vec<Wish>,
    /// Lists to load next.
    pub(super) to_load: Vec<Text>,
    until: Instant,
    effort: Effort,
    /// Wishes so far, chosen releases, and memory for lists.
    asked: usize,
    releases: usize,
    bytes: usize,
}

impl Search {
    pub(super) fn new(request: &PackagesRequest, until: Instant) -> Self {
        let mut search = Self {
            node: range::read_version(&request.node),
            lists: HashMap::new(),
            waiting: HashMap::new(),
            if_needed: HashMap::new(),
            chosen: BTreeMap::new(),
            wishes: Vec::new(),
            to_load: Vec::new(),
            until,
            effort: Effort(MAX_EFFORT),
            asked: 0,
            releases: 0,
            bytes: 0,
        };
        for need in &request.if_needed {
            let (name, range) = resolve_alias(&need.name, &need.range);
            let ranges = search.if_needed.entry(name.into()).or_default();
            ranges.insert(range.into());
        }
        for Need { name, range } in &request.wanted {
            search.wish(&name[..].into(), &range[..].into(), Use::Installs);
        }
        search
    }

    fn wish(&mut self, name: &Text, range: &Text, how: Use) {
        let (other, its_range) = resolve_alias(name, range);
        let (name, range) = if other == &**name {
            (name.clone(), range.clone())
        } else {
            (other.into(), its_range.into())
        };
        if is_name(&name) {
            self.wishes.push(Wish { name, range, how });
        }
        self.asked += 1;
    }

    /// Goes as far as the lists that are here allow. After an error, the search is over.
    pub(super) fn go_on(&mut self) -> Result<(), &'static str> {
        while let Some(Wish { name, range, how }) = self.wishes.pop() {
            if Instant::now() >= self.until {
                return Err(TOO_LATE);
            }
            if self.asked > MAX_WISHES {
                return Err(TOO_MANY);
            }
            match self.lists.get(&name) {
                Some(Some(list)) => {
                    let list = list.clone();
                    self.choose(name, &list, &range, how)?;
                }
                Some(None) => {}
                None => self.wait(name, range, how)?,
            }
        }
        Ok(())
    }

    fn wait(&mut self, name: Text, range: Text, how: Use) -> Result<(), &'static str> {
        if !self.waiting.contains_key(&name) {
            if self.lists.len() + self.waiting.len() == MAX_PACKAGES {
                return Err(TOO_MANY);
            }
            self.to_load.push(name.clone());
            let installed = self.if_needed.remove(&name).unwrap_or_default();
            let ranges = installed.into_iter().map(|range| (range, Use::Installs));
            self.waiting.insert(name.clone(), ranges.collect());
        }
        if let Some(ranges) = self.waiting.get_mut(&name) {
            ranges.insert((range, how));
        }
        Ok(())
    }

    /// Takes every release that npm may choose, and wishes for what those need in turn. A release that
    /// was taken already ends it, so circles do no harm.
    fn choose(
        &mut self,
        name: Text,
        list: &Arc<PackageList>,
        range: &str,
        how: Use,
    ) -> Result<(), &'static str> {
        for place in list.choose(range, self.node.as_ref(), &mut self.effort)? {
            let taken = self.chosen.entry(name.clone()).or_default();
            let before = taken.get(&place).copied();
            if before >= Some(how) {
                continue;
            }
            taken.insert(place, how);
            let release = list.at(place);
            if how == Use::Installs {
                for (name, range) in &release.needs {
                    self.wish(name, range, how);
                }
            }
            if before.is_none() {
                self.releases += 1;
                if self.releases > MAX_RELEASES {
                    return Err(TOO_MANY);
                }
                for (name, range) in &release.peers {
                    self.wish(name, range, Use::LooksAt);
                }
            }
        }
        Ok(())
    }

    /// Takes the list that `name` waited for.
    pub(super) fn loaded(
        &mut self,
        name: Text,
        list: Option<Arc<PackageList>>,
    ) -> Result<(), &'static str> {
        self.bytes += list.as_ref().map_or(0, |list| list.bytes);
        if self.bytes > MAX_BYTES {
            return Err(TOO_MANY);
        }
        for (range, how) in self.waiting.remove(&name).unwrap_or_default() {
            let name = name.clone();
            self.wishes.push(Wish { name, range, how });
        }
        self.lists.insert(name, list);
        self.go_on()
    }

    /// The chosen versions, starting with the latest release where it is among them.
    pub(super) fn result(self) -> Vec<PackageVersions> {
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
                name: name.to_string(),
            });
        }
        found
    }
}
