//! Python's versions and version ranges, as far as SkyMux needs them to guess what pip will choose
//! (<https://packaging.python.org/en/latest/specifications/version-specifiers/>). pip decides, so a
//! rare wrong answer here costs only time.

use std::cmp::Ordering;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Local {
    Word(String),
    Number(u64),
}

/// `1!2.3rc4.post5.dev6+local.7`
#[derive(Clone, Debug)]
pub(super) struct Version {
    epoch: u64,
    /// Without zeros at the end.
    release: Vec<u64>,
    /// How many parts the release was written with.
    parts: usize,
    /// `a`, `b` or `c`, and its number.
    pre: Option<(u8, u64)>,
    post: Option<u64>,
    dev: Option<u64>,
    local: Vec<Local>,
}

fn take_number(text: &mut &str) -> Option<u64> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, rest) = text.split_at(end);
    let number = number.parse().ok()?;
    *text = rest;
    Some(number)
}

/// Takes one of `words` with its number, as in `-rc.1`. The number may be missing.
fn take_part<T: Copy>(text: &mut &str, words: &[(&str, T)]) -> Option<(T, u64)> {
    let rest = text.strip_prefix(['.', '-', '_']).unwrap_or(text);
    let (rest, kind) = words
        .iter()
        .find_map(|(word, kind)| Some((rest.strip_prefix(word)?, *kind)))?;
    let mut number = rest.strip_prefix(['.', '-', '_']).unwrap_or(rest);
    if let Some(n) = take_number(&mut number) {
        *text = number;
        return Some((kind, n));
    }
    *text = rest;
    Some((kind, 0))
}

impl Version {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let text = text.trim().to_ascii_lowercase();
        let (public, local) = text.split_once('+').unwrap_or((&text, ""));
        let mut rest = public.strip_prefix('v').unwrap_or(public);
        let mut epoch = 0;
        if let Some((number, after)) = rest.split_once('!') {
            epoch = number.parse().ok()?;
            rest = after;
        }
        let mut release = vec![take_number(&mut rest)?];
        while let Some(mut after) = rest.strip_prefix('.') {
            let Some(number) = take_number(&mut after) else {
                break;
            };
            release.push(number);
            rest = after;
        }
        let pre = [
            ("alpha", b'a'),
            ("beta", b'b'),
            ("preview", b'c'),
            ("pre", b'c'),
            ("rc", b'c'),
            ("a", b'a'),
            ("b", b'b'),
            ("c", b'c'),
        ];
        let pre = take_part(&mut rest, &pre);
        let mut post = take_part(&mut rest, &[("post", ()), ("rev", ()), ("r", ())]).map(|p| p.1);
        if let (None, Some(mut after)) = (post, rest.strip_prefix('-')) {
            post = take_number(&mut after);
            if post.is_some() {
                rest = after;
            }
        }
        let dev = take_part(&mut rest, &[("dev", ())]).map(|p| p.1);
        if !rest.is_empty() {
            return None;
        }
        let parts = release.len();
        while release.last() == Some(&0) {
            release.pop();
        }
        let words = local.split(['.', '-', '_']).filter(|word| !word.is_empty());
        let local = words.map(|word| match word.parse() {
            Ok(number) => Local::Number(number),
            Err(_) => Local::Word(word.to_string()),
        });
        Some(Self {
            epoch,
            release,
            parts,
            pre,
            post,
            dev,
            local: local.collect(),
        })
    }

    pub(super) fn is_pre_release(&self) -> bool {
        self.pre.is_some() || self.dev.is_some()
    }

    fn is_same_release(&self, other: &Self) -> bool {
        self.epoch == other.epoch && self.release == other.release
    }

    /// Compares without what comes after `+`.
    fn compare_public(&self, other: &Self) -> Ordering {
        // `1.0.dev1` < `1.0a1` < `1.0` < `1.0.post1`
        let pre = |v: &Self| match (v.pre, v.post, v.dev) {
            (Some((letter, number)), ..) => (1, letter, number),
            (None, None, Some(_)) => (0, 0, 0),
            _ => (2, 0, 0),
        };
        let dev = |v: &Self| v.dev.map_or((1, 0), |number| (0, number));
        let key = |v: &Self| (pre(v), v.post, dev(v));
        self.epoch
            .cmp(&other.epoch)
            .then_with(|| self.release.cmp(&other.release))
            .then_with(|| key(self).cmp(&key(other)))
    }

    fn starts_with(&self, release: &Self, parts: usize) -> bool {
        let part = |v: &Self, i: usize| v.release.get(i).copied().unwrap_or(0);
        self.epoch == release.epoch && (0..parts).all(|i| part(self, i) == part(release, i))
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Version {}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.compare_public(other)
            .then_with(|| self.local.cmp(&other.local))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Is {
    Equal,
    Different,
    /// `==1.2.*`
    Within,
    NotWithin,
    AtMost,
    AtLeast,
    Less,
    More,
    Compatible,
}

#[derive(Clone, Debug)]
struct Limit {
    is: Is,
    version: Version,
}

impl PartialEq for Limit {
    fn eq(&self, other: &Self) -> bool {
        // `~=1.4` and `~=1.4.0` differ, though the versions are the same.
        self.is == other.is
            && self.version == other.version
            && self.version.parts == other.version.parts
    }
}

impl Limit {
    fn parse(text: &str) -> Option<Self> {
        let words = [
            ("===", Is::Equal),
            ("==", Is::Equal),
            ("!=", Is::Different),
            ("<=", Is::AtMost),
            (">=", Is::AtLeast),
            ("~=", Is::Compatible),
            ("<", Is::Less),
            (">", Is::More),
        ];
        let text = text.trim();
        let (version, is) = words
            .iter()
            .find_map(|(word, is)| Some((text.strip_prefix(word)?.trim(), *is)))?;
        let (version, is) = match (version.strip_suffix(".*"), is) {
            (Some(version), Is::Equal) => (version, Is::Within),
            (Some(version), Is::Different) => (version, Is::NotWithin),
            (Some(_), _) => return None,
            (None, _) => (version, is),
        };
        let version = Version::parse(version)?;
        Some(Self { is, version })
    }

    fn allows(&self, version: &Version) -> bool {
        let limit = &self.version;
        let order = version.compare_public(limit);
        let is_equal = order.is_eq() && (limit.local.is_empty() || version.local == limit.local);
        let is_same_release = version.is_same_release(limit);
        match self.is {
            Is::Equal => is_equal,
            Is::Different => !is_equal,
            Is::Within => version.starts_with(limit, limit.parts),
            Is::NotWithin => !version.starts_with(limit, limit.parts),
            Is::AtMost => order.is_le(),
            Is::AtLeast => order.is_ge(),
            // `<2` leaves out `2rc1`, and `>1` leaves out `1.post1`.
            Is::Less => {
                order.is_lt()
                    && (!version.is_pre_release() || limit.is_pre_release() || !is_same_release)
            }
            Is::More => {
                order.is_gt()
                    && (version.post.is_none() || limit.post.is_some() || !is_same_release)
            }
            Is::Compatible => {
                order.is_ge() && version.starts_with(limit, limit.parts.saturating_sub(1))
            }
        }
    }
}

/// All the limits on one package, such as `>=1.2,<2`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Limits(Vec<Limit>);

impl Limits {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let parts = text.split(',').filter(|part| !part.trim().is_empty());
        parts.map(Limit::parse).collect::<Option<_>>().map(Self)
    }

    pub(super) fn allow(&self, version: &Version) -> bool {
        self.0.iter().all(|limit| limit.allows(version))
    }

    /// Adds more limits, and returns whether any of them is new.
    pub(super) fn add(&mut self, more: &Self) -> bool {
        let before = self.0.len();
        for limit in &more.0 {
            if !self.0.contains(limit) {
                self.0.push(limit.clone());
            }
        }
        self.0.len() > before
    }

    /// Whether a release for testing was asked for by name.
    pub(super) fn name_pre_release(&self) -> bool {
        self.0.iter().any(|limit| limit.version.is_pre_release())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_come_in_pythons_order() {
        // From the specification.
        let order = [
            "1.dev0",
            "1.0.dev456",
            "1.0a1",
            "1.0a2.dev456",
            "1.0a12.dev456",
            "1.0a12",
            "1.0b1.dev456",
            "1.0b2",
            "1.0b2.post345.dev456",
            "1.0b2.post345",
            "1.0rc1.dev456",
            "1.0rc1",
            "1.0",
            "1.0+abc.5",
            "1.0+abc.7",
            "1.0+5",
            "1.0.post456.dev34",
            "1.0.post456",
            "1.0.15",
            "1.1.dev1",
            "1!0.1",
        ];
        let versions: Vec<_> = order
            .iter()
            .map(|text| Version::parse(text).unwrap())
            .collect();
        for (pair, text) in versions.windows(2).zip(order) {
            assert!(pair[0] < pair[1], "{text}");
        }
    }

    #[test]
    fn versions_are_read_however_they_are_written() {
        for (text, same) in [
            ("v1.0", "1"),
            ("1.0-ALPHA.1", "1a1"),
            ("1.0-1", "1.post1"),
            ("1.0.rev2", "1.post2"),
            ("1c3", "1rc3"),
        ] {
            assert_eq!(Version::parse(text), Version::parse(same), "{text}");
        }
        for text in ["", "a", "1.x", "1..2", "1.0-", "99999999999999999999999"] {
            assert_eq!(Version::parse(text), None, "{text}");
        }
    }

    #[test]
    fn limits_allow_what_pip_allows() {
        for (limits, allowed, refused) in [
            ("", &["1", "2a1"][..], &[][..]),
            ("==1.1", &["1.1", "1.1.0", "1.1+a"], &["1.1.post1", "1.1a1"]),
            ("==1.1+a", &["1.1+a"], &["1.1", "1.1+b"]),
            ("==1.1.*", &["1.1", "1.1.5", "1.1a1"], &["1.10", "1.2", "1"]),
            ("!=1.1.*", &["1.10", "1.2"], &["1.1.5"]),
            ("~=2.2", &["2.2", "2.9"], &["2.1", "3"]),
            ("~=1.4.5a4", &["1.4.5", "1.4.9"], &["1.4.5a3", "1.5"]),
            (">1.7", &["1.7.1", "1.8a1"], &["1.7", "1.7.post1"]),
            ("<2", &["1.9", "1.9rc1"], &["2", "2rc1", "2.dev1"]),
            (
                " >= 1.2 , < 2, != 1.5",
                &["1.2", "1.6"],
                &["1.1", "1.5", "2"],
            ),
        ] {
            let read = Limits::parse(limits).unwrap();
            for text in allowed {
                assert!(
                    read.allow(&Version::parse(text).unwrap()),
                    "{limits:?} allows {text}"
                );
            }
            for text in refused {
                assert!(
                    !read.allow(&Version::parse(text).unwrap()),
                    "{limits:?} refuses {text}"
                );
            }
        }
        for text in ["1.0", ">", ">=1.*", ">=x"] {
            assert!(Limits::parse(text).is_none(), "{text}");
        }
    }
}
