//! What browsers get from the public web pages: headers, compression and the
//! "not found" page.

use bytes::Bytes;
use flate2::write::GzEncoder;
use flate2::Compression;
use skymux_relay::{HttpRequest, HttpResponse};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Mutex, PoisonError};

/// Where the front page has room for [`READ_FORM`].
const READ_SLOT: &str = "<!--read-->";
/// For someone who is on the plane already, where getting an app takes too long.
const READ_FORM: &str = include_str!("read_form.html");

const NOT_FOUND_HTML: &str = include_str!("not_found.html");

/// Pages that are the same for everyone, so browsers and proxies may keep them for a while.
/// Answers about a payment or a pass must never be listed here.
const PUBLIC_PAGES: &[&str] = &["/landing", "/race", "/pricing", "/privacy"];

/// Long enough to save a trip while someone clicks around, short enough for a new version of
/// the page to show up soon. `/` also answers health checks in JSON, hence `Vary: Accept`.
const PUBLIC_PAGE_HEADERS: &str =
    "Cache-Control: public, max-age=600\r\nVary: Accept, Accept-Encoding\r\n";

/// Optional, same-origin artwork. The page and downloads work without it.
pub fn artwork(path: &str) -> Option<(&'static str, &'static [u8])> {
    match path {
        "/alpine.webp" => Some(("image/webp", include_bytes!("alpine.webp"))),
        "/archivo.woff2" => Some(("font/woff2", include_bytes!("archivo.woff2"))),
        _ => None,
    }
}

/// The front page, with a box to read a page right there if the relay allows that.
pub(crate) fn offer_reading(page: Vec<u8>, is_on: bool) -> Vec<u8> {
    let form = if is_on { READ_FORM.trim_end() } else { "" };
    let page = String::from_utf8_lossy(&page);
    page.replacen(READ_SLOT, form, 1).into_bytes()
}

pub(crate) fn wants_html(request: &HttpRequest) -> bool {
    request
        .header("accept")
        .to_ascii_lowercase()
        .contains("text/html")
}

pub(crate) fn not_found() -> HttpResponse {
    HttpResponse::uncached(
        "404 Not Found",
        "text/html; charset=utf-8",
        NOT_FOUND_HTML.as_bytes(),
    )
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

/// The answer for a public page, or `None` for anything else.
pub(crate) fn public_page(
    path: &str,
    request: &HttpRequest,
    content_type: &'static str,
    body: &[u8],
) -> Option<HttpResponse> {
    let path = *PUBLIC_PAGES.iter().find(|page| **page == path)?;
    let mut answer = HttpResponse::uncached("200 OK", content_type, Bytes::new());
    answer.headers = PUBLIC_PAGE_HEADERS.to_string();
    if body.is_empty() || !accepts_gzip(request.header("accept-encoding")) {
        answer.body = Bytes::copy_from_slice(body);
    } else {
        answer.headers.push_str("Content-Encoding: gzip\r\n");
        answer.body = gzip_once(path, body);
    }
    Some(answer)
}

/// Compresses each page once. A page only changes when the relay restarts.
fn gzip_once(path: &'static str, body: &[u8]) -> Bytes {
    static PAGES: Mutex<BTreeMap<&str, Bytes>> = Mutex::new(BTreeMap::new());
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
    fn the_front_page_offers_reading_only_where_it_works_and_still_fits() {
        // The same budget as in tests/integration/web_pages.rs.
        const MAX_LANDING_BYTES: usize = 12_620;
        let page = include_bytes!("landing.html").to_vec();
        let off = String::from_utf8(offer_reading(page.clone(), false)).unwrap();
        assert!(!off.contains("/read\"") && !off.contains(READ_SLOT));
        let on = String::from_utf8(offer_reading(page, true)).unwrap();
        assert!(on.contains("action=\"/read\""));
        assert!(on.len() <= MAX_LANDING_BYTES, "{} bytes", on.len());
    }

    #[test]
    fn gzip_is_used_only_where_the_browser_allows_it() {
        for yes in ["gzip", "br, GZIP;q=0.5", "deflate , gzip"] {
            assert!(accepts_gzip(yes), "{yes}");
        }
        for no in ["", "br", "gzip;q=0", "gzip; q=0.0", "x-gzipped"] {
            assert!(!accepts_gzip(no), "{no}");
        }
    }
}
