//! Which addresses an Express relay may load, and which may hold a secret that it must not see.

use url::{form_urlencoded, Url};

/// Words in the name of a query field whose value may sign someone in or act for them.
const SECRET_FIELDS: [&str; 14] = [
    "token",
    "auth",
    "password",
    "passwd",
    "secret",
    "session",
    "signature",
    "credential",
    "apikey",
    "api_key",
    "otp",
    "jwt",
    "ticket",
    "invite",
];

/// Digits of the shortest payment card number.
const CARD_DIGITS: usize = 13;

/// What to do with an address the reader typed, pasted or tapped.
#[derive(Debug, PartialEq)]
pub enum Address {
    Express(Url),
    /// Opened directly, because it may carry a secret that the relay must not see.
    Private(Url),
    Invalid,
}

fn is_secret_field(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SECRET_FIELDS.iter().any(|s| name.contains(s))
        || matches!(
            &*name,
            "code" | "key" | "sig" | "sid" | "pwd" | "pass" | "hash"
        )
}

/// Whether part of a path looks random, as in a reset or sharing link: a UUID, or a long run of
/// letters and digits.
fn is_random(segment: &str) -> bool {
    let lens: Vec<_> = segment.split('-').map(str::len).collect();
    let hex = segment.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    let long_mix = |run: &str| {
        run.len() >= 20
            && run.bytes().any(|b| b.is_ascii_digit())
            && run.bytes().any(|b| b.is_ascii_alphabetic())
    };
    (hex && lens == [8, 4, 4, 4, 12])
        || segment
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(long_mix)
}

/// Goes by names and shapes, so it can miss a secret.
fn may_hold_secret(url: &Url) -> bool {
    let secret_segment = |segment: &str| {
        let mut params = segment.split(';').skip(1);
        params.any(|p| is_secret_field(p.split('=').next().unwrap_or(""))) || is_random(segment)
    };
    !url.username().is_empty()
        || url.password().is_some()
        || url.path().split('/').any(secret_segment)
        || url.query_pairs().any(|(name, value)| {
            // A link to somewhere else, such as `?next=https://…`, can carry one too.
            let inner = Url::parse(&value).ok().filter(|u| u.has_host());
            is_secret_field(&name) || inner.is_some_and(|u| may_hold_secret(&u))
        })
}

/// Without the part after `#`. Browsers never send that, and sign-in links keep tokens there.
pub fn relay_address(url: &Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    url.into()
}

pub fn read_address(input: &str) -> Address {
    let input = input.trim();
    let has_scheme = input.contains("://");
    let url = if has_scheme {
        Url::parse(input)
    } else {
        Url::parse(&format!("https://{input}"))
    };
    let Ok(url) = url else {
        return Address::Invalid;
    };
    // "weather paris" and "hello" are not addresses.
    let named = url.host_str().is_some_and(|h| h.contains(['.', ':']));
    if !matches!(url.scheme(), "http" | "https") || !named {
        return Address::Invalid;
    }
    if may_hold_secret(&url) {
        Address::Private(url)
    } else {
        Address::Express(url)
    }
}

/// Whether someone typed something about themselves into a search box, such as an email address or
/// the number of a card.
pub fn looks_private(typed: &str) -> bool {
    let is_email = |word: &str| {
        let parts = word.split_once('@');
        parts.is_some_and(|(name, host)| !name.is_empty() && host.contains('.'))
    };
    let mut digits = 0;
    let has_long_number = typed.chars().any(|c| {
        digits = match c {
            '0'..='9' => digits + 1,
            ' ' | '-' => digits,
            _ => 0,
        };
        digits >= CARD_DIGITS
    });
    has_long_number || typed.split_whitespace().any(is_email)
}

/// Read what an Express page's form sent: first the address of the search, as the relay wrote it,
/// and then the fields. `None` when no such form sent this.
pub fn read_search(query: &str) -> Option<Address> {
    let mut fields = form_urlencoded::parse(query.as_bytes());
    let (_, action) = fields.next().filter(|(name, _)| name == "url")?;
    let (Address::Express(mut url) | Address::Private(mut url)) = read_address(&action) else {
        return None;
    };
    let mut is_private = false;
    url.set_query(None);
    for (name, value) in fields {
        is_private |= looks_private(&value);
        url.query_pairs_mut().append_pair(&name, &value);
    }
    if let (Address::Express(url), false) = (read_address(url.as_str()), is_private) {
        return Some(Address::Express(url));
    }
    // Without encryption the relay could read it on its way. Fails only for other schemes.
    let _ = url.set_scheme("https");
    Some(Address::Private(url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_people_type() {
        let express = |s: &str| Address::Express(Url::parse(s).unwrap());
        assert_eq!(
            read_address(" example.com "),
            express("https://example.com/")
        );
        assert_eq!(
            read_address("http://a.b/c?d=e#f"),
            express("http://a.b/c?d=e#f")
        );
        assert_eq!(read_address("a.b:8443/x"), express("https://a.b:8443/x"));
        for bad in [
            "weather paris",
            "hello",
            "file:///etc/passwd",
            "ftp://a.b",
            "javascript:x",
            "https://",
        ] {
            assert_eq!(read_address(bad), Address::Invalid, "{bad}");
        }
    }

    #[test]
    fn addresses_with_secrets_never_reach_the_relay() {
        for secret in [
            "https://user@a.b/",
            "https://:pass@a.b/",
            "https://a.b/reset?resetToken=1",
            "https://a.b/cb?code=1",
            "https://a.b/f?X-Amz-Signature=1",
            "https://a.b/x;jsessionid=1?q=2",
            "https://a.b/reset/Zk3pQ9xLm2Vt7RbN4sWc",
            "https://a.b/s/0b8f7c1e-52a4-4d0b-9f6e-3c2d1a0b9e8f",
            "https://a.b/login?next=https%3A%2F%2Fc.d%2F%3Ftoken%3D1",
        ] {
            assert!(
                matches!(read_address(secret), Address::Private(_)),
                "{secret}"
            );
        }
        for open in [
            "https://a.b/?postcode=1&q=token",
            "https://a.b/2026/12/23/the-10-best-planes-of-2026-ranked-by-pilots",
            "https://a.b/articles/c1234567890o?next=https://c.d/x",
            "https://a.b/wiki/Llanfairpwllgwyngyllgogerychwyrndrobwllllantysiliogogogoch",
        ] {
            assert!(matches!(read_address(open), Address::Express(_)), "{open}");
        }
    }

    #[test]
    fn the_relay_never_gets_the_fragment() {
        let url = Url::parse("https://a.b/c?d=e#access_token=1").unwrap();
        assert_eq!(relay_address(&url), "https://a.b/c?d=e");
    }
}
