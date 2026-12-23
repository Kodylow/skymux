//! What browsers get from the relay's public web pages: headers, compression and the
//! "not found" page.

use flate2::write::GzEncoder;
use flate2::Compression;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

pub(crate) const NOT_FOUND_HTML: &str = include_str!("not_found.html");

/// Pages that are the same for everyone, so browsers and proxies may keep them for a while.
/// Answers about a payment or a pass must never be listed here.
const PUBLIC_PAGES: &[&str] = &["/landing", "/pricing", "/privacy"];

/// Long enough to save a trip while someone clicks around, short enough for a new version of
/// the page to show up soon. `/` also answers health checks in JSON, hence `Vary: Accept`.
const PUBLIC_PAGE_HEADERS: &str =
    "Cache-Control: public, max-age=600\r\nVary: Accept, Accept-Encoding\r\n";

/// The value of a request header. Names in `headers` are lower case.
pub(crate) fn header<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map_or("", |(_, v)| v.as_str())
}

pub(crate) fn wants_html(headers: &[(String, String)]) -> bool {
    header(headers, "accept")
        .to_ascii_lowercase()
        .contains("text/html")
}

/// Whether an `Accept-Encoding` value allows gzip. `gzip;q=0` refuses it.
fn accepts_gzip(accept_encoding: &str) -> bool {
    accept_encoding.split(',').any(|entry| {
        let mut parts = entry.split(';').map(str::trim);
        parts
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("gzip"))
            && !parts.any(|p| {
                p.strip_prefix("q=")
                    .and_then(|q| q.parse::<f32>().ok())
                    .is_some_and(|q| q <= 0.0)
            })
    })
}

/// Extra response headers and the body to send for a public page, or `None` for anything else.
pub(crate) fn public_page<'a>(
    path: &str,
    headers: &[(String, String)],
    body: &'a [u8],
) -> Option<(String, Cow<'a, [u8]>)> {
    let path = *PUBLIC_PAGES.iter().find(|page| **page == path)?;
    if body.is_empty() || !accepts_gzip(header(headers, "accept-encoding")) {
        return Some((PUBLIC_PAGE_HEADERS.to_string(), Cow::Borrowed(body)));
    }
    Some((
        format!("{PUBLIC_PAGE_HEADERS}Content-Encoding: gzip\r\n"),
        Cow::Owned(gzip_once(path, body).to_vec()),
    ))
}

/// Compresses each page once. A page only changes when the relay restarts.
fn gzip_once(path: &'static str, body: &[u8]) -> Arc<[u8]> {
    static PAGES: Mutex<BTreeMap<&str, Arc<[u8]>>> = Mutex::new(BTreeMap::new());
    PAGES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(path)
        .or_insert_with(|| gzip(body).into())
        .clone()
}

fn gzip(body: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder
        .write_all(body)
        .and_then(|()| encoder.finish())
        .expect("writing to a Vec cannot fail")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_is_used_only_where_the_browser_allows_it() {
        for yes in ["gzip", "br, GZIP;q=0.5", "deflate , gzip"] {
            assert!(accepts_gzip(yes), "{yes}");
        }
        for no in ["", "br", "gzip;q=0", "gzip; q=0.0", "x-gzipped"] {
            assert!(!accepts_gzip(no), "{no}");
        }
    }

    #[test]
    fn payment_pages_and_api_answers_are_never_cached() {
        for path in ["/checkout/success", "/api/billing/status", "/debug/reports"] {
            assert!(public_page(path, &[], b"x").is_none(), "{path}");
        }
    }
}
