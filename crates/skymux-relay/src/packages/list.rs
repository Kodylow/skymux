//! What the registry says about one package, cut down to what choosing a version takes. Anyone can
//! publish a package, so every part of a list has a limit.

use super::range::{read_version, Range};
use semver::Version;
use serde::de::{Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::marker::PhantomData;
use std::mem::size_of;
use std::sync::Arc;

/// Most memory for one list.
const MAX_BYTES: usize = 16 * 1024 * 1024;
/// Longest name or range. Longer ones are left out, and npm looks after them itself.
const MAX_TEXT_BYTES: usize = 1024;
/// Most entries in one table of a release, such as its dependencies.
const MAX_ENTRIES: usize = 10_000;

/// Package names and ranges. Most of them repeat from version to version.
pub(super) type Text = Arc<str>;
type Dependencies = Box<[(Text, Text)]>;

pub(super) struct PackageList {
    /// The latest first.
    releases: Vec<Release>,
    tags: HashMap<String, String>,
    /// About how much memory it takes.
    pub(super) bytes: usize,
}

pub(super) struct Release {
    /// As the registry writes it.
    pub(super) name: String,
    version: Version,
    is_deprecated: bool,
    node: Option<Text>,
    pub(super) needs: Dependencies,
    /// What npm looks at even if it doesn't install this release: the packages that it goes with.
    pub(super) peers: Dependencies,
}

/// How much one search may still compute. A unit takes a few nanoseconds.
pub(super) struct Effort(pub(super) u64);

/// A search reached its limit.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TooMuch;

impl Effort {
    pub(super) fn spend(&mut self, units: usize) -> Result<(), TooMuch> {
        self.0 = self.0.checked_sub(units as u64).ok_or(TooMuch)?;
        Ok(())
    }
}

/// Any value. Registry entries hold all kinds of things, above all old ones.
#[derive(Default)]
enum Loose {
    #[default]
    Nothing,
    Yes,
    Text(String),
    Other,
}

impl<'de> Deserialize<'de> for Loose {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        from.deserialize_any(Reader::<Self>(PhantomData))
    }
}

/// The entries of a table, or none if it is something else.
struct Table<V>(Vec<(String, V)>);

impl<V> Default for Table<V> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<'de, V: Deserialize<'de>> Deserialize<'de> for Table<V> {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        from.deserialize_any(Reader::<Self>(PhantomData))
    }
}

/// `node` in a table such as `engines`.
#[derive(Default)]
struct Engines(Loose);

impl<'de> Deserialize<'de> for Engines {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        from.deserialize_any(Reader::<Self>(PhantomData))
    }
}

/// `optional` in what a release says about one of its peers.
#[derive(Default)]
struct IsOptional(Loose);

impl<'de> Deserialize<'de> for IsOptional {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        from.deserialize_any(Reader::<Self>(PhantomData))
    }
}

/// What to make of each kind of value. The rest of it is skipped without being kept.
trait FromJson<'de>: Default {
    fn from_value(_: Loose) -> Self {
        Self::default()
    }

    fn from_table<M: MapAccess<'de>>(map: M) -> Result<Self, M::Error>;
}

/// Reads one entry of a table.
fn read_entry<'de, M: MapAccess<'de>>(mut map: M, wanted: &str) -> Result<Loose, M::Error> {
    let mut found = Loose::Nothing;
    while let Some(name) = map.next_key::<String>()? {
        if name == wanted {
            found = map.next_value()?;
        } else {
            map.next_value::<IgnoredAny>()?;
        }
    }
    Ok(found)
}

impl<'de> FromJson<'de> for Loose {
    fn from_value(value: Loose) -> Self {
        value
    }

    fn from_table<M: MapAccess<'de>>(mut map: M) -> Result<Self, M::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Self::Other)
    }
}

impl<'de, V: Deserialize<'de>> FromJson<'de> for Table<V> {
    fn from_table<M: MapAccess<'de>>(mut map: M) -> Result<Self, M::Error> {
        let mut all = Vec::new();
        while let Some((name, value)) = map.next_entry::<String, V>()? {
            if all.len() == MAX_ENTRIES {
                return Err(M::Error::custom("a table is too long"));
            }
            if name.len() <= MAX_TEXT_BYTES {
                all.push((name, value));
            }
        }
        Ok(Self(all))
    }
}

impl<'de> FromJson<'de> for Engines {
    fn from_table<M: MapAccess<'de>>(map: M) -> Result<Self, M::Error> {
        Ok(Self(read_entry(map, "node")?))
    }
}

impl<'de> FromJson<'de> for IsOptional {
    fn from_table<M: MapAccess<'de>>(map: M) -> Result<Self, M::Error> {
        Ok(Self(read_entry(map, "optional")?))
    }
}

struct Reader<T>(PhantomData<T>);

impl<'de, T: FromJson<'de>> Visitor<'de> for Reader<T> {
    type Value = T;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any value")
    }

    fn visit_unit<E>(self) -> Result<T, E> {
        Ok(T::from_value(Loose::Nothing))
    }

    fn visit_bool<E>(self, is_so: bool) -> Result<T, E> {
        Ok(T::from_value(if is_so {
            Loose::Yes
        } else {
            Loose::Nothing
        }))
    }

    fn visit_i64<E>(self, _: i64) -> Result<T, E> {
        Ok(T::from_value(Loose::Other))
    }

    fn visit_u64<E>(self, _: u64) -> Result<T, E> {
        Ok(T::from_value(Loose::Other))
    }

    fn visit_f64<E>(self, _: f64) -> Result<T, E> {
        Ok(T::from_value(Loose::Other))
    }

    fn visit_str<E>(self, text: &str) -> Result<T, E> {
        Ok(T::from_value(if text.len() > MAX_TEXT_BYTES {
            Loose::Other
        } else {
            Loose::Text(text.to_string())
        }))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<T, S::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(T::from_value(Loose::Other))
    }

    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
        T::from_table(map)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRelease {
    #[serde(default)]
    dependencies: Table<Loose>,
    #[serde(default)]
    optional_dependencies: Table<Loose>,
    #[serde(default)]
    peer_dependencies: Table<Loose>,
    #[serde(default)]
    peer_dependencies_meta: Table<IsOptional>,
    #[serde(default)]
    engines: Engines,
    #[serde(default)]
    deprecated: Loose,
}

/// Reads one release at a time, because all of them at once can take a hundred megabytes.
struct Releases {
    all: Vec<Release>,
    bytes: usize,
}

impl<'de> Deserialize<'de> for Releases {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Reader;
        impl<'de> Visitor<'de> for Reader {
            type Value = Releases;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("releases by version")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Releases, M::Error> {
                let mut known = Known::default();
                let mut all = Vec::new();
                while let Some(name) = map.next_key::<String>()? {
                    let version = read_version(&name).filter(|_| name.len() <= MAX_TEXT_BYTES);
                    let Some(version) = version else {
                        map.next_value::<IgnoredAny>()?;
                        continue;
                    };
                    let raw = map.next_value::<RawRelease>()?;
                    let release = raw.read(name, version, &mut known);
                    let pairs = release.needs.len() + release.peers.len();
                    // The name is in the version once more. The list may have room for twice as many.
                    known.bytes += 2 * (size_of::<Release>() + release.name.len());
                    known.bytes += pairs * size_of::<(Text, Text)>();
                    if known.bytes > MAX_BYTES {
                        return Err(M::Error::custom("the list takes too much memory"));
                    }
                    all.push(release);
                }
                let bytes = known.bytes;
                Ok(Releases { all, bytes })
            }
        }
        from.deserialize_map(Reader)
    }
}

/// The texts of one list, each kept once.
#[derive(Default)]
struct Known {
    texts: HashSet<Text>,
    /// What the list takes so far.
    bytes: usize,
}

impl Known {
    fn keep(&mut self, text: String) -> Text {
        if let Some(text) = self.texts.get(&*text) {
            return text.clone();
        }
        let text = Text::from(text);
        // With its two counters, and its place in this set.
        self.bytes += text.len() + 48;
        self.texts.insert(text.clone());
        text
    }
}

impl RawRelease {
    fn read(self, name: String, version: Version, known: &mut Known) -> Release {
        let mut pairs = |table: Table<Loose>| -> Vec<(Text, Text)> {
            let texts = table.0.into_iter().filter_map(|(name, range)| match range {
                Loose::Text(range) => Some((known.keep(name), known.keep(range))),
                _ => None,
            });
            texts.collect()
        };
        let mut needs = pairs(self.dependencies);
        needs.extend(pairs(self.optional_dependencies));
        let peers = pairs(self.peer_dependencies);
        let optional = self.peer_dependencies_meta.0.into_iter();
        let optional = optional.filter(|(_, meta)| matches!(meta.0, Loose::Yes));
        let optional: HashSet<_> = optional.map(|(name, _)| name).collect();
        // npm installs the others too.
        let installed = peers.iter().filter(|(peer, _)| !optional.contains(&**peer));
        needs.extend(installed.cloned());
        Release {
            name,
            version,
            is_deprecated: match self.deprecated {
                Loose::Nothing => false,
                Loose::Text(why) => !why.is_empty(),
                Loose::Yes | Loose::Other => true,
            },
            node: match self.engines.0 {
                Loose::Text(range) => Some(known.keep(range)),
                _ => None,
            },
            needs: needs.into(),
            peers: peers.into(),
        }
    }
}

#[derive(Deserialize)]
struct RawList {
    #[serde(rename = "dist-tags", default)]
    tags: Table<Loose>,
    versions: Releases,
}

impl PackageList {
    pub(super) fn read(json: &[u8]) -> serde_json::Result<Self> {
        let raw = serde_json::from_slice::<RawList>(json)?;
        let mut releases = raw.versions.all;
        releases.sort_by(|a, b| b.version.cmp_precedence(&a.version));
        let tags = raw
            .tags
            .0
            .into_iter()
            .filter_map(|(tag, version)| match version {
                Loose::Text(version) => Some((tag, version)),
                _ => None,
            });
        let tags: HashMap<_, _> = tags.collect();
        let tag_bytes = |(tag, version): (&String, &String)| 100 + tag.len() + version.len();
        let bytes = raw.versions.bytes + tags.iter().map(tag_bytes).sum::<usize>();
        Ok(Self {
            releases,
            tags,
            bytes,
        })
    }

    fn release(&self, name: &str) -> Option<usize> {
        self.releases.iter().position(|r| r.name == name)
    }

    /// Every release that npm may choose for `wanted`, as places for [`Self::at`]. That is mostly one.
    /// npm takes the latest if it will do, and otherwise the highest that isn't deprecated and
    /// supports this version of Node.js.
    pub(super) fn choose(
        &self,
        wanted: &str,
        node: Option<&Version>,
        effort: &mut Effort,
    ) -> Result<Vec<usize>, TooMuch> {
        let wanted = wanted.trim();
        // For looking up what is tagged.
        effort.spend(self.releases.len() + wanted.len())?;
        let wanted = if wanted.is_empty() { "*" } else { wanted };
        // A tag that looks like a range, such as `1.1`, counts as a range.
        let Some(range) = Range::read(wanted) else {
            let tagged = self.tags.get(wanted).and_then(|v| self.release(v));
            return Ok(tagged.into_iter().collect());
        };
        let supports = |r: &Release, effort: &mut Effort| {
            let (Some(needed), Some(node)) = (&r.node, node) else {
                return Ok(true);
            };
            // Reading a letter takes longer than comparing.
            effort.spend(4 * needed.len())?;
            Ok(Range::read(needed).is_none_or(|range| range.holds(node, true)))
        };
        let latest = self.tags.get("latest").and_then(|v| self.release(v));
        if let Some(latest) = latest {
            let r = &self.releases[latest];
            let will_do = wanted == "*" || range.holds(&r.version, false);
            if will_do && !r.is_deprecated && supports(r, effort)? {
                return Ok(vec![latest]);
            }
        }
        // In npm's order of preference. The rest are here in case it decides differently.
        let (mut highest, mut best, mut supported, mut current) = (None, None, None, None);
        for (i, r) in self.releases.iter().enumerate() {
            effort.spend(range.size())?;
            if !range.holds(&r.version, false) {
                continue;
            }
            highest.get_or_insert(i);
            if !r.is_deprecated {
                current.get_or_insert(i);
            }
            if supports(r, effort)? {
                supported.get_or_insert(i);
                if !r.is_deprecated {
                    best = Some(i);
                    break;
                }
            }
        }
        let mut chosen: Vec<_> = highest.into_iter().collect();
        for place in [best, supported.or(current)].into_iter().flatten() {
            if !chosen.contains(&place) {
                chosen.push(place);
            }
        }
        Ok(chosen)
    }

    pub(super) fn at(&self, place: usize) -> &Release {
        &self.releases[place]
    }

    /// The release that a plain `npm install` of this package takes.
    pub(super) fn latest(&self) -> Option<usize> {
        self.tags.get("latest").and_then(|v| self.release(v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &PackageList, wanted: &str) -> String {
        let node = Version::new(22, 1, 0);
        let mut effort = Effort(10_000);
        let chosen = list.choose(wanted, Some(&node), &mut effort).unwrap();
        let names: Vec<_> = chosen.iter().map(|i| &*list.at(*i).name).collect();
        names.join(" ")
    }

    #[test]
    fn chooses_like_npm() {
        let list = PackageList::read(
            br#"{"dist-tags": {"latest": "2.1.0", "next": "3.0.0-rc.1", "2.0": "1.0.0"}, "versions": {
                "1.0.0": {}, "1.1.0": {"engines": ["node >= 4"]},
                "1.2.0": {"deprecated": "broken"}, "1.3.0": {"engines": {"node": ">=30"}},
                "2.0.0": {"dependencies": {"a": "^1", "bad": 3}}, "2.1.0": {"deprecated": false},
                "3.0.0": {"engines": {"node": "99"}}, "3.1.0": {"engines": {"node": "99"}, "deprecated": "x"},
                "2.2.0": {"peerDependencies": {"b": "1", "c": "2"},
                          "peerDependenciesMeta": {"c": {"optional": true}}},
                "3.0.0-rc.1": {}, "nonsense": 7}}"#,
        )
        .unwrap();
        // Tagged as latest, although 2.2.0 is higher.
        assert_eq!(names(&list, "^2.0.0"), "2.1.0");
        assert_eq!(names(&list, ""), "2.1.0");
        assert_eq!(names(&list, "next"), "3.0.0-rc.1");
        assert_eq!(names(&list, "2.0.0"), "2.0.0");
        assert_eq!(names(&list, "2.0"), "2.0.0");
        assert_eq!(names(&list, ">2.1 <3"), "2.2.0");
        // 1.3.0 wants a later Node.js and 1.2.0 is deprecated.
        assert_eq!(names(&list, "^1"), "1.3.0 1.1.0 1.2.0");
        // None supports this Node.js, and npm avoids the deprecated one.
        assert_eq!(names(&list, "^3"), "3.1.0 3.0.0");
        assert_eq!(names(&list, "^9"), "");
        assert_eq!(names(&list, "git://x"), "");
        let pairs = |list: &Dependencies| format!("{list:?}");
        let old = list.at(list.release("2.0.0").unwrap());
        assert_eq!(pairs(&old.needs), r#"[("a", "^1")]"#);
        let new = list.at(list.release("2.2.0").unwrap());
        assert_eq!(pairs(&new.needs), r#"[("b", "1")]"#);
        assert_eq!(pairs(&new.peers), r#"[("b", "1"), ("c", "2")]"#);
    }

    #[test]
    fn whatever_an_entry_holds_it_is_read_like_npm_does() {
        let list = PackageList::read(
            br#"{"dist-tags": {"latest": "1.0.0", "odd": 7}, "versions": {
                "1.0.0": {"dependencies": ["a"], "peerDependencies": {"b": "1", "c": {"d": []}, "e": "2"},
                          "peerDependenciesMeta": {"b": true, "e": {"x": [1], "optional": true}},
                          "engines": "any", "deprecated": ""},
                "0.9.0": {"dependencies": null, "engines": {"npm": "1", "node": 4}, "deprecated": 0},
                "0.8.0": {"dependencies": 1.5, "peerDependencies": -2, "deprecated": true}}}"#,
        )
        .unwrap();
        let of = |name| list.at(list.release(name).unwrap());
        assert_eq!(format!("{:?}", of("1.0.0").needs), r#"[("b", "1")]"#);
        assert_eq!(of("1.0.0").peers.len(), 2);
        let deprecated = ["1.0.0", "0.9.0", "0.8.0"].map(|name| of(name).is_deprecated);
        assert_eq!(deprecated, [false, true, true]);
        assert!(list.releases.iter().all(|r| r.node.is_none()));
    }

    #[test]
    fn a_list_is_no_larger_than_it_says() {
        let releases = |n: usize, release: &dyn Fn(usize) -> String| {
            let all: Vec<_> = (0..n)
                .map(|i| format!(r#""{i}.0.0": {}"#, release(i)))
                .collect();
            PackageList::read(format!(r#"{{"versions": {{{}}}}}"#, all.join(",")).as_bytes())
        };
        // Its texts count.
        let node = |i| format!(r#"{{"engines": {{"node": "{i}{}"}}}}"#, "x".repeat(1000));
        assert!(releases(1000, &node).unwrap().bytes > 1_000_000);
        // A text that nobody means is left out.
        let long = |_| format!(r#"{{"engines": {{"node": "{}"}}}}"#, "0".repeat(1025));
        assert!(releases(1, &long).unwrap().releases[0].node.is_none());
        // And so does everything else.
        let table: Vec<_> = (0..4000).map(|i| format!(r#""{i:x}":"1""#)).collect();
        let table = table.join(",");
        let many = |_| format!(r#"{{"peerDependencies": {{{table}}}}}"#);
        assert!(releases(20, &many).unwrap().bytes > 20 * 4000 * 64);
        assert!(releases(200, &many).is_err());
        let long = format!("{table},{}", table.replace(r#"":""#, r#"x":""#));
        let long = format!("{long},{}", table.replace(r#"":""#, r#"y":""#));
        assert!(releases(1, &|_| format!(r#"{{"dependencies": {{{long}}}}}"#)).is_err());
    }
}
