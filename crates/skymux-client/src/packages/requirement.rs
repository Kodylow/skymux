//! What a Python package says it needs, such as `httpx[http2]>=0.23; python_version < "3.12"`
//! (<https://packaging.python.org/en/latest/specifications/dependency-specifiers/>).

use super::version::{Limits, Version};
use std::collections::{BTreeSet, HashMap};

/// Conditions deeper than this don't exist, and would fill the stack.
const MAX_DEPTH: usize = 32;

/// The Python that pip installs for, by the names that conditions use.
pub(super) type Environment = HashMap<String, String>;

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Name(String),
    Text(String),
}

#[derive(Clone, Debug, PartialEq)]
enum Condition {
    Any(Vec<Condition>),
    All(Vec<Condition>),
    Compare(Value, String, Value),
}

#[derive(Clone, Debug)]
pub(super) struct Requirement {
    pub(super) name: String,
    pub(super) extras: BTreeSet<String>,
    pub(super) limits: Limits,
    condition: Option<Condition>,
}

/// `Foo.Bar_baz` and `foo-bar-baz` are the same package.
pub(super) fn normalize(name: &str) -> String {
    let parts = name
        .trim()
        .split(['-', '_', '.'])
        .filter(|part| !part.is_empty());
    parts.collect::<Vec<_>>().join("-").to_ascii_lowercase()
}

/// Splits a condition into brackets, quoted texts, names and marks.
fn read_words(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
        let is_mark = |c: char| "<>=!~".contains(c);
        let len = match first {
            '(' | ')' => 1,
            '"' | '\'' => rest[1..].find(first)? + 2,
            c if is_name(c) => rest.find(|c| !is_name(c)).unwrap_or(rest.len()),
            c if is_mark(c) => rest.find(|c| !is_mark(c)).unwrap_or(rest.len()),
            _ => return None,
        };
        words.push(rest[..len].to_string());
        rest = rest[len..].trim_start();
    }
    Some(words)
}

struct Reader {
    /// The next word is the last.
    words: Vec<String>,
}

impl Reader {
    fn take(&mut self, word: &str) -> bool {
        let is_next = self.words.last().is_some_and(|next| next == word);
        if is_next {
            self.words.pop();
        }
        is_next
    }

    fn any(&mut self, depth: usize) -> Option<Condition> {
        let mut parts = vec![self.all(depth)?];
        while self.take("or") {
            parts.push(self.all(depth)?);
        }
        Some(Condition::Any(parts))
    }

    fn all(&mut self, depth: usize) -> Option<Condition> {
        let mut parts = vec![self.one(depth)?];
        while self.take("and") {
            parts.push(self.one(depth)?);
        }
        Some(Condition::All(parts))
    }

    fn one(&mut self, depth: usize) -> Option<Condition> {
        if self.take("(") {
            let inner = (depth < MAX_DEPTH).then(|| self.any(depth + 1))??;
            return self.take(")").then_some(inner);
        }
        let left = self.value()?;
        let mut is = self.words.pop()?;
        if is == "not" {
            is = self.take("in").then(|| "not in".to_string())?;
        }
        Some(Condition::Compare(left, is, self.value()?))
    }

    fn value(&mut self) -> Option<Value> {
        let word = self.words.pop()?;
        let quote = ['"', '\'']
            .into_iter()
            .find(|quote| word.starts_with(*quote));
        Some(match quote {
            Some(quote) => Value::Text(word.trim_matches(quote).to_string()),
            None => Value::Name(word),
        })
    }
}

impl Condition {
    fn parse(text: &str) -> Option<Self> {
        let mut words = read_words(text)?;
        words.reverse();
        let mut reader = Reader { words };
        let condition = reader.any(0)?;
        reader.words.is_empty().then_some(condition)
    }

    fn holds(&self, environment: &Environment, extra: &str) -> bool {
        let text = |value: &Value| match value {
            Value::Name(name) if name == "extra" => extra.to_string(),
            Value::Name(name) => environment.get(name).cloned().unwrap_or_default(),
            Value::Text(text) => text.clone(),
        };
        let is_extra = |value: &Value| *value == Value::Name("extra".to_string());
        match self {
            Self::Any(parts) => parts.iter().any(|part| part.holds(environment, extra)),
            Self::All(parts) => parts.iter().all(|part| part.holds(environment, extra)),
            Self::Compare(left, is, right) => {
                let (mut a, mut b) = (text(left), text(right));
                if is_extra(left) || is_extra(right) {
                    (a, b) = (normalize(&a), normalize(&b));
                }
                let limits = Limits::parse(&format!("{is}{b}"));
                if let (Some(limits), Some(version)) = (limits, Version::parse(&a)) {
                    return limits.allow(&version);
                }
                match &**is {
                    "==" | "===" => a == b,
                    "!=" => a != b,
                    "in" => b.contains(&a),
                    "not in" => !b.contains(&a),
                    "<" => a < b,
                    "<=" => a <= b,
                    ">" => a > b,
                    ">=" => a >= b,
                    _ => false,
                }
            }
        }
    }
}

impl Requirement {
    /// `None` for an address, a file, or something else that isn't looked up by name.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let (what, condition) = match text.split_once(';') {
            Some((what, condition)) => (what, Some(Condition::parse(condition)?)),
            None => (text, None),
        };
        let what = what.trim();
        let is_name = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        let (name, rest) = what.split_at(what.find(|c| !is_name(c)).unwrap_or(what.len()));
        let mut rest = rest.trim();
        let mut extras = BTreeSet::new();
        if let Some(inner) = rest.strip_prefix('[') {
            let (names, after) = inner.split_once(']')?;
            extras.extend(
                names
                    .split(',')
                    .map(normalize)
                    .filter(|name| !name.is_empty()),
            );
            rest = after.trim();
        }
        let rest = rest
            .strip_prefix('(')
            .and_then(|r| r.strip_suffix(')'))
            .unwrap_or(rest);
        let name = normalize(name);
        Some(Self {
            limits: Limits::parse(rest)?,
            name: (!name.is_empty()).then_some(name)?,
            extras,
            condition,
        })
    }

    /// Whether this counts for a package that is installed with `extras`.
    pub(super) fn applies(&self, environment: &Environment, extras: &BTreeSet<String>) -> bool {
        self.condition.as_ref().is_none_or(|condition| {
            condition.holds(environment, "")
                || extras
                    .iter()
                    .any(|extra| condition.holds(environment, extra))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn applies(text: &str, extras: &[&str]) -> bool {
        let values = [
            ("python_version", "3.13"),
            ("python_full_version", "3.13.2"),
            ("sys_platform", "linux"),
            ("os_name", "posix"),
            ("platform_release", "6.18.44-fc"),
        ];
        let environment = values.map(|(k, v)| (k.to_string(), v.to_string())).into();
        let extras = extras.iter().map(|extra| normalize(extra)).collect();
        Requirement::parse(text)
            .unwrap()
            .applies(&environment, &extras)
    }

    #[test]
    fn names_extras_and_versions_are_read() {
        let need =
            Requirement::parse("Foo.Bar_baz [Http2, a_b] (>=1.2,<2) ; os_name == 'nt'").unwrap();
        assert_eq!(need.name, "foo-bar-baz");
        assert_eq!(need.extras, ["a-b", "http2"].map(String::from).into());
        assert_eq!(need.limits, Limits::parse(">=1.2,<2").unwrap());
        for text in [
            "",
            "./a",
            "a @ https://b.example/a.whl",
            "https://b.example/a",
            "a[b",
            "a; b ==",
            "a; (os_name == 'nt'",
        ] {
            assert!(Requirement::parse(text).is_none(), "{text:?}");
        }
        assert!(Requirement::parse(&format!("a; {}", "(".repeat(100_000))).is_none());
    }

    #[test]
    fn conditions_hold_as_in_python() {
        // As a text, "3.13" comes before "3.9".
        assert!(applies("a; python_version >= '3.9'", &[]));
        assert!(!applies(
            "a; python_version < \"3.11\" and os_name == 'posix'",
            &[]
        ));
        assert!(applies("a; sys_platform == 'win32' or (os_name == 'posix' and python_full_version >= '3.13.1')", &[]));
        assert!(applies("a; 'linux' in sys_platform", &[]));
        assert!(applies("a; sys_platform not in 'darwin win32'", &[]));
        assert!(applies(
            "a; platform_release >= '20' or platform_release < '7'",
            &[]
        ));
        assert!(!applies("a; extra == 'Socks_5'", &[]));
        assert!(applies("a; extra == 'Socks_5'", &["x", "socks-5"]));
    }
}
