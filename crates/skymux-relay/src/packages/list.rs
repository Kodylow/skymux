//! What the registry says about one package, cut down to what choosing a version takes.

use super::range::{read_version, Range};
use semver::Version;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

/// Package names and ranges. Most of them repeat from version to version.
type Text = Arc<str>;
type Dependencies = Vec<(Text, Text)>;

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
    /// What npm installs with it.
    pub(super) needs: Dependencies,
    /// What it only works with, if something else brings that along.
    pub(super) works_with: Dependencies,
}

/// Pairs of texts, or nothing if a registry entry holds something else. Old ones do.
#[derive(Default)]
struct Pairs(Vec<(String, String)>);

impl<'de> Deserialize<'de> for Pairs {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let all = Value::deserialize(from)?;
        let Value::Object(all) = all else {
            return Ok(Self::default());
        };
        let texts = all.into_iter().filter_map(|(name, range)| match range {
            Value::String(range) => Some((name, range)),
            _ => None,
        });
        Ok(Self(texts.collect()))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRelease {
    #[serde(default)]
    dependencies: Pairs,
    #[serde(default)]
    optional_dependencies: Pairs,
    #[serde(default)]
    peer_dependencies: Pairs,
    #[serde(default)]
    peer_dependencies_meta: Value,
    #[serde(default)]
    engines: Value,
    #[serde(default)]
    deprecated: Value,
}

/// Reads one release at a time, because all of them at once can take a hundred megabytes.
struct Releases(Vec<Release>);

impl<'de> Deserialize<'de> for Releases {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Reader;
        impl<'de> Visitor<'de> for Reader {
            type Value = Releases;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("releases by version")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Releases, M::Error> {
                let mut known = HashSet::new();
                let mut releases = Vec::new();
                while let Some(name) = map.next_key::<String>()? {
                    if let Some(version) = read_version(&name) {
                        let raw = map.next_value::<RawRelease>()?;
                        releases.push(raw.read(name, version, &mut known));
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(Releases(releases))
            }
        }
        from.deserialize_map(Reader)
    }
}

impl RawRelease {
    fn read(self, name: String, version: Version, known: &mut HashSet<Text>) -> Release {
        let mut keep = |text: String| -> Text {
            if let Some(text) = known.get(&*text) {
                return text.clone();
            }
            let text = Text::from(text);
            known.insert(text.clone());
            text
        };
        let mut needs = Vec::new();
        for Pairs(pairs) in [self.dependencies, self.optional_dependencies] {
            needs.extend(pairs.into_iter().map(|(n, r)| (keep(n), keep(r))));
        }
        let mut works_with = Vec::new();
        for (peer, range) in self.peer_dependencies.0 {
            let is_optional = self.peer_dependencies_meta[&peer]["optional"] == true;
            let list = if is_optional {
                &mut works_with
            } else {
                &mut needs
            };
            list.push((keep(peer), keep(range)));
        }
        let node = self.engines["node"].as_str().map(|n| keep(n.to_string()));
        Release {
            name,
            version,
            is_deprecated: !matches!(&self.deprecated, Value::Null | Value::Bool(false))
                && self.deprecated != "",
            node,
            needs,
            works_with,
        }
    }

}

#[derive(Deserialize)]
struct RawList {
    #[serde(rename = "dist-tags", default)]
    tags: HashMap<String, String>,
    versions: Releases,
}

impl PackageList {
    pub(super) fn read(json: &[u8]) -> serde_json::Result<Self> {
        let raw = serde_json::from_slice::<RawList>(json)?;
        let mut releases = raw.versions.0;
        releases.sort_by(|a, b| b.version.cmp_precedence(&a.version));
        let pairs = |r: &Release| r.needs.len() + r.works_with.len();
        let bytes = releases.iter().map(|r| 200 + 32 * pairs(r)).sum();
        Ok(Self {
            releases,
            tags: raw.tags,
            bytes,
        })
    }

    fn release(&self, name: &str) -> Option<usize> {
        self.releases.iter().position(|r| r.name == name)
    }

    /// Every release that npm may choose for `wanted`, as places for [`Self::at`]. That is mostly one.
    /// npm takes the latest if it will do, and otherwise the highest that isn't deprecated and
    /// supports this version of Node.js.
    pub(super) fn choose(&self, wanted: &str, node: Option<&Version>) -> Vec<usize> {
        let wanted = wanted.trim();
        if let Some(tagged) = self.tags.get(wanted) {
            return self.release(tagged).into_iter().collect();
        }
        let wanted = if wanted.is_empty() { "*" } else { wanted };
        let Some(range) = Range::read(wanted) else {
            return Vec::new();
        };
        let supports = |r: &Release| match (&r.node, node) {
            (Some(needed), Some(node)) => {
                Range::read(needed).is_none_or(|range| range.holds(node, true))
            }
            _ => true,
        };
        let latest = self.tags.get("latest").and_then(|v| self.release(v));
        if let Some(latest) = latest {
            let r = &self.releases[latest];
            let will_do = wanted == "*" || range.holds(&r.version, false);
            if will_do && !r.is_deprecated && supports(r) {
                return vec![latest];
            }
        }
        let will_do = |r: &Release| range.holds(&r.version, false);
        let fitting = self.releases.iter().enumerate();
        let mut fitting = fitting.filter(|(_, r)| will_do(r));
        let Some((highest, first)) = fitting.next() else {
            return Vec::new();
        };
        let mut chosen = vec![highest];
        if first.is_deprecated || !supports(first) {
            // In npm's order of preference. The rest are here in case it decides differently.
            let (mut best, mut supported) = (None, None);
            for (i, r) in fitting {
                let supports = supports(r);
                if supports && supported.is_none() {
                    supported = Some(i);
                }
                if supports && !r.is_deprecated {
                    best = Some(i);
                    break;
                }
            }
            chosen.extend(best);
            chosen.extend(supported.filter(|s| Some(*s) != best));
        }
        chosen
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
        let chosen = list.choose(wanted, Some(&node));
        let names: Vec<_> = chosen.iter().map(|i| &*list.at(*i).name).collect();
        names.join(" ")
    }

    #[test]
    fn chooses_like_npm() {
        let list = PackageList::read(
            br#"{"dist-tags": {"latest": "2.1.0", "next": "3.0.0-rc.1"}, "versions": {
                "1.0.0": {}, "1.1.0": {"engines": ["node >= 4"]},
                "1.2.0": {"deprecated": "broken"}, "1.3.0": {"engines": {"node": ">=30"}},
                "2.0.0": {"dependencies": {"a": "^1", "bad": 3}}, "2.1.0": {"deprecated": false},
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
        assert_eq!(names(&list, ">2.1"), "2.2.0");
        // 1.3.0 wants a later Node.js and 1.2.0 is deprecated.
        assert_eq!(names(&list, "^1"), "1.3.0 1.1.0 1.2.0");
        assert_eq!(names(&list, "^9"), "");
        assert_eq!(names(&list, "git://x"), "");
        let pairs = |list: &Dependencies| format!("{list:?}");
        let old = list.at(list.release("2.0.0").unwrap());
        assert_eq!(pairs(&old.needs), r#"[("a", "^1")]"#);
        let new = list.at(list.release("2.2.0").unwrap());
        assert_eq!(pairs(&new.needs), r#"[("b", "1")]"#);
        assert_eq!(pairs(&new.works_with), r#"[("c", "2")]"#);
    }
}
