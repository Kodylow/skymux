//! Turns a search that was typed into an Express page into the address of its answer.

use super::address::{read_address, Address};
use super::page::{escape, local_link};
use url::{form_urlencoded, Url};

/// Digits of the shortest payment card number.
const CARD_DIGITS: usize = 13;

/// Whether someone typed something about themselves into a search box, such as an email address or
/// the number of a card.
pub(super) fn looks_private(typed: &str) -> bool {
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

/// Whether the query of `url` holds such a thing, as the address of a search does.
pub(crate) fn holds_private_text(url: &Url) -> bool {
    url.query_pairs().any(|(_, value)| looks_private(&value))
}

/// Read what an Express page's form sent: first the address of the search, as the relay wrote it,
/// and then the fields. The answer opens in Express, or directly when the relay must not see it.
/// `None` when no such form sent this.
pub(super) fn go_to_answer(query: &str) -> Option<String> {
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
    let to = match read_address(url.as_str()) {
        Address::Express(url) if !is_private => local_link("/page", url.as_str()),
        _ => {
            // Without encryption the relay could read it on its way. Fails only for other schemes.
            let _ = url.set_scheme("https");
            url.to_string()
        }
    };
    // Not a redirect. Browsers hold those to the form's own rules, which name only this address,
    // and the page may turn out to open directly.
    let body = format!(
        "<!doctype html><meta http-equiv=\"refresh\" content=\"0;url={}\"><title>Searching</title>",
        escape(&to)
    );
    Some(format!(
        "HTTP/1.1 200 OK\r\nCache-Control: no-store\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\n\
         Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn destination(query: &str) -> String {
        let answer = go_to_answer(query).unwrap();
        let (_, rest) = answer.split_once("url=").unwrap();
        rest.split_once("\">").unwrap().0.to_string()
    }

    #[test]
    fn a_search_opens_its_answer_in_express() {
        assert_eq!(
            destination("url=https%3A%2F%2Fa.b%2Fs%3Fold%3D1&lang=en&q=caf%C3%A9+%22x%22"),
            "/page?url=https%3A%2F%2Fa.b%2Fs%3Flang%3Den%26q%3Dcaf%25C3%25A9%2B%2522x%2522"
        );
        assert!(go_to_answer("q=x&url=https://a.b/").is_none());
        assert!(go_to_answer("url=javascript:x&q=x").is_none());
        assert!(go_to_answer("").is_none());
    }

    #[test]
    fn private_text_goes_only_to_the_site() {
        for typed in [
            "q=me%40example.com",
            "q=4111+1111+1111+1111",
            "password=x",
            "q=a&token=x",
        ] {
            let to = destination(&format!("url=https://a.b/s&{typed}"));
            assert!(to.starts_with("https://a.b/s?"), "{to}");
        }
        let to = destination("url=http://a.b/s&q=me%40example.com");
        assert!(to.starts_with("https://a.b/s?"), "{to}");
        for open in [
            "q=what+is+%40media",
            "q=1990-1991+boeing+747",
            "q=2+%40+3.5",
        ] {
            let to = destination(&format!("url=https://a.b/s&{open}"));
            assert!(to.starts_with("/page?"), "{to}");
        }
    }
}
