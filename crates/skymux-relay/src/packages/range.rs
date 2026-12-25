//! Ranges of versions as npm reads them, such as `^1.2.3 || >=4 <6`. Cargo's rules differ.

use semver::{BuildMetadata, Prerelease, Version};
use std::cmp::Ordering;

/// Longest range to read. Each release of a package is held against the whole of it.
const MAX_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Less,
    AtMost,
    Exactly,
    AtLeast,
    More,
}

#[derive(Debug, Clone)]
struct Bound {
    op: Op,
    version: Version,
}

impl Bound {
    fn holds(&self, version: &Version) -> bool {
        let order = version.cmp_precedence(&self.version);
        match self.op {
            Op::Less => order == Ordering::Less,
            Op::AtMost => order != Ordering::Greater,
            Op::Exactly => order == Ordering::Equal,
            Op::AtLeast => order != Ordering::Less,
            Op::More => order == Ordering::Greater,
        }
    }
}

/// Any of these lists of bounds has to hold as a whole.
#[derive(Debug, Clone)]
pub(super) struct Range(Vec<Vec<Bound>>);

/// A version of which the end may be missing, as in `1.2` or `1.x`.
struct Partial {
    major: Option<u64>,
    minor: Option<u64>,
    patch: Option<u64>,
    pre: Prerelease,
}

/// Reads a version leniently, as npm does.
pub(super) fn read_version(text: &str) -> Option<Version> {
    let text = text.trim().trim_start_matches(['v', '=', ' ']);
    Version::parse(text).ok()
}

impl Partial {
    fn read(text: &str) -> Option<Self> {
        let text = text.trim_start_matches(['v', '=']);
        let text = text.split('+').next()?;
        let (numbers, pre) = text.split_once('-').unwrap_or((text, ""));
        let mut parts = [None; 3];
        let mut is_open = false;
        for (i, part) in numbers.split('.').enumerate() {
            let slot = parts.get_mut(i)?;
            if matches!(part, "" | "x" | "X" | "*") {
                is_open = true;
            } else {
                let number = part.parse::<u64>().ok()?;
                // `1.x.3` means `1.x`.
                *slot = (!is_open).then_some(number);
            }
        }
        let [major, minor, patch] = parts;
        let pre = if patch.is_some() { pre } else { "" };
        Some(Self {
            major,
            minor,
            patch,
            pre: Prerelease::new(pre).ok()?,
        })
    }

    /// The lowest version it stands for.
    fn floor(&self) -> Version {
        Version {
            major: self.major.unwrap_or(0),
            minor: self.minor.unwrap_or(0),
            patch: self.patch.unwrap_or(0),
            pre: self.pre.clone(),
            build: BuildMetadata::EMPTY,
        }
    }

    /// The first version after all that share its given numbers.
    fn next(&self) -> Option<(u64, u64, u64)> {
        let major = self.major?;
        Some(match (self.minor, self.patch) {
            (None, _) => (major.checked_add(1)?, 0, 0),
            (Some(minor), None) => (major, minor.checked_add(1)?, 0),
            (Some(minor), Some(patch)) => (major, minor, patch.checked_add(1)?),
        })
    }
}

/// Below `numbers`, and below its test versions too.
fn below((major, minor, patch): (u64, u64, u64)) -> Bound {
    let mut version = Version::new(major, minor, patch);
    version.pre = Prerelease::new("0").unwrap_or_default();
    Bound {
        op: Op::Less,
        version,
    }
}

fn at_least(version: Version) -> Bound {
    Bound {
        op: Op::AtLeast,
        version,
    }
}

/// Nothing is below this, not even test versions.
fn nothing() -> Bound {
    below((0, 0, 0))
}

fn read_bounds(word: &str, bounds: &mut Vec<Bound>) -> Option<()> {
    let digits = word.trim_start_matches(['<', '>', '=', '~', '^']);
    let op = &word[..word.len() - digits.len()];
    let part = Partial::read(digits)?;
    let is_whole = part.patch.is_some();
    match op {
        "^" => {
            let Some(major) = part.major else {
                return Some(());
            };
            bounds.push(at_least(part.floor()));
            bounds.push(below(match (part.minor, part.patch) {
                (Some(minor), Some(patch)) if major == 0 && minor == 0 => {
                    (0, 0, patch.checked_add(1)?)
                }
                (Some(minor), _) if major == 0 => (0, minor.checked_add(1)?, 0),
                _ => (major.checked_add(1)?, 0, 0),
            }));
        }
        "~" | "~>" => {
            let Some(major) = part.major else {
                return Some(());
            };
            bounds.push(at_least(part.floor()));
            bounds.push(below(match part.minor {
                Some(minor) => (major, minor.checked_add(1)?, 0),
                None => (major.checked_add(1)?, 0, 0),
            }));
        }
        "" | "=" if is_whole => bounds.push(Bound {
            op: Op::Exactly,
            version: part.floor(),
        }),
        "" | "=" => {
            if let Some(next) = part.next() {
                bounds.push(at_least(part.floor()));
                bounds.push(below(next));
            }
        }
        ">=" => {
            if part.major.is_some() {
                bounds.push(at_least(part.floor()));
            }
        }
        ">" if is_whole => bounds.push(Bound {
            op: Op::More,
            version: part.floor(),
        }),
        ">" => bounds.push(match part.next() {
            Some((major, minor, patch)) => at_least(Version::new(major, minor, patch)),
            None => nothing(),
        }),
        "<=" if is_whole => bounds.push(Bound {
            op: Op::AtMost,
            version: part.floor(),
        }),
        "<=" => bounds.extend(part.next().map(below)),
        "<" if is_whole => bounds.push(Bound {
            op: Op::Less,
            version: part.floor(),
        }),
        "<" => bounds.push(match part.major {
            Some(major) => below((major, part.minor.unwrap_or(0), 0)),
            None => nothing(),
        }),
        _ => return None,
    }
    Some(())
}

fn read_all_of(text: &str) -> Option<Vec<Bound>> {
    let mut bounds = Vec::new();
    if let Some((from, to)) = text.split_once(" - ") {
        let (from, to) = (Partial::read(from.trim())?, Partial::read(to.trim())?);
        if from.major.is_some() {
            bounds.push(at_least(from.floor()));
        }
        if to.patch.is_some() {
            bounds.push(Bound {
                op: Op::AtMost,
                version: to.floor(),
            });
        } else {
            bounds.extend(to.next().map(below));
        }
        return Some(bounds);
    }
    // An operator may stand apart from its version, as in `>= 1.2`.
    let mut operator = String::new();
    let (mut has_words, mut has_read) = (false, false);
    for word in text.split_whitespace() {
        operator.push_str(word);
        if operator.ends_with(['<', '>', '=', '~', '^']) {
            continue;
        }
        // npm passes over words that it can't read, such as `&&`, as long as it can read one.
        has_read |= read_bounds(&operator, &mut bounds).is_some();
        has_words = true;
        operator.clear();
    }
    (operator.is_empty() && has_read == has_words).then_some(bounds)
}

impl Range {
    /// `None` if this is something else, such as a tag or an address.
    pub(super) fn read(text: &str) -> Option<Self> {
        if text.len() > MAX_BYTES {
            return None;
        }
        // npm leaves out alternatives that make no sense as long as one does.
        let sets: Vec<_> = text.split("||").filter_map(read_all_of).collect();
        (!sets.is_empty()).then_some(Self(sets))
    }

    /// About how many comparisons [`Self::holds`] takes.
    pub(super) fn size(&self) -> usize {
        self.0.iter().map(|bounds| 1 + bounds.len()).sum()
    }

    /// Whether `version` will do. A test version will only if a bound names one of the same release,
    /// or if `with_tests` is set.
    pub(super) fn holds(&self, version: &Version, with_tests: bool) -> bool {
        self.0.iter().any(|bounds| {
            let names_release = |b: &Bound| {
                let v = &b.version;
                !v.pre.is_empty()
                    && (v.major, v.minor, v.patch)
                        == (version.major, version.minor, version.patch)
                    // The bounds that this file makes up itself end in -0.
                    && (v.pre.as_str() != "0" || b.op != Op::Less)
            };
            bounds.iter().all(|b| b.holds(version))
                && (version.pre.is_empty() || with_tests || bounds.iter().any(names_release))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_mean_what_npm_says() {
        // Checked against the semver package of npm 10.9.
        for (range, yes, no) in [
            ("^1.2.3", "1.2.3 1.9.0", "1.2.2 2.0.0 2.0.0-beta 1.3.0-beta"),
            ("^0.2.3", "0.2.3 0.2.9", "0.3.0 0.2.2"),
            ("^0.0.3", "0.0.3", "0.0.4"),
            ("^0.0", "0.0.7", "0.1.0"),
            (
                "^1.2.3-beta.2",
                "1.2.3-beta.4 1.2.3 1.5.0",
                "1.2.3-beta.1 1.2.4-beta.9",
            ),
            ("~1.2", "1.2.0 1.2.9", "1.3.0 1.1.9"),
            ("~> 1", "1.9.9", "2.0.0"),
            (
                "1.x || >= 2.5.0 || 5.0.0 - 7.2",
                "1.0.0 2.5.0 9.0.0 7.2.9",
                "2.4.9 0.9.0",
            ),
            ("1.2.3 - 2.3", "1.2.3 2.3.9", "2.4.0 1.2.2"),
            (">1.2 <=2", "1.3.0 2.9.9", "1.2.9 3.0.0"),
            ("<1.2", "1.1.9", "1.2.0 1.2.0-beta"),
            ("=v1.2.3", "1.2.3 1.2.3+build", "1.2.4"),
            ("", "1.0.0", "1.0.0-beta"),
            ("*", "0.0.1", "1.0.0-0"),
            (">= 2 && <= 2.14", "2.0.0 2.14.3", "1.9.0 2.15.0"),
            ("^14 || latest", "14.1.0", "15.0.0"),
        ] {
            let read = Range::read(range).unwrap();
            for v in yes.split(' ') {
                assert!(
                    read.holds(&Version::parse(v).unwrap(), false),
                    "{range} {v}"
                );
            }
            for v in no.split(' ') {
                assert!(
                    !read.holds(&Version::parse(v).unwrap(), false),
                    "{range} {v}"
                );
            }
        }
        for other in ["latest", "github:a/b", "https://a.example/b.tgz", "1.2.3.4"] {
            assert!(Range::read(other).is_none(), "{other}");
        }
    }
}
