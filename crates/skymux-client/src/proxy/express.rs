//! Express pages: the relay loads a page on the ground and sends one small document, which this
//! serves to the browser at `/page?url=…` on the local HTTP proxy's own address.
//!
//! The relay can read a page opened this way, so it happens only when the reader asks for it. It
//! gets the address, the browser's name and its languages, and never a cookie.

use anyhow::{bail, Result};
use bytes::Bytes;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_core::{CarrierPool, StreamEvent};
use skymux_proto::express::{ExpressReply, ExpressRequest};
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use url::Url;

/// Longer than the relay takes to give up on a page.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(25);
/// Attempts in a row that bring nothing new before the page is given up.
const MAX_FRUITLESS_ATTEMPTS: u32 = 4;
/// Cap on the decompressed page, so a hostile relay cannot fill the browser's memory.
const MAX_PAGE_BYTES: usize = 24 * 1024 * 1024;

/// Every page shares this address, so nothing in one may run, submit or load anything.
const PAGE_HEAD: &str = "HTTP/1.1 200 OK\r\nCache-Control: no-store\r\n\
    Content-Type: text/html; charset=utf-8\r\n\
    Content-Security-Policy: default-src 'none'; img-src data:; style-src 'unsafe-inline'; \
    form-action 'none'; base-uri 'none'; frame-ancestors 'none'; \
    sandbox allow-top-navigation-by-user-activation\r\n\
    Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n";
const CUT_SHORT: &str = "<p style=\"padding:12px 16px;font:15px/1.4 system-ui;background:#fff1d9;\
    color:#0f1b2d\">The connection dropped before the rest of this page arrived. \
    Reload to try again.</p>";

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

/// Whether a request to the HTTP proxy is for the proxy itself. The `Host` must be a local
/// address, so a website cannot reach these pages by pointing its own name at this device.
pub(super) fn is_for_us(target: &str, headers: &[String], local: SocketAddr) -> bool {
    let path = target.split('?').next().unwrap_or("");
    if !matches!(path, "/" | "/page") {
        return false;
    }
    let host = header(headers, "host");
    let Some((name, port)) = host.rsplit_once(':') else {
        return false;
    };
    let ip = name.trim_matches(['[', ']']).parse::<IpAddr>();
    let ours = name.eq_ignore_ascii_case("localhost") || ip.is_ok_and(|ip| ip == local.ip());
    ours && port.parse() == Ok(local.port())
}

fn header<'a>(headers: &'a [String], name: &str) -> &'a str {
    let mut pairs = headers.iter().filter_map(|h| h.split_once(':'));
    pairs
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .map_or("", |(_, v)| v.trim())
}

/// What to do with an address the reader typed, pasted or tapped.
#[derive(Debug, PartialEq)]
enum Address {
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
fn address_for_relay(url: &Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    url.into()
}

fn read_address(input: &str) -> Address {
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

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('"', "&quot;")
}

/// The page with the address box, also used to explain a failure. `original` is what a button
/// opens without Express.
fn form_page(
    status: &str,
    title: &str,
    message: &str,
    typed: &str,
    original: Option<&Url>,
) -> String {
    let action = original.map_or(String::new(), |url| {
        let url = escape(url.as_str());
        format!("<p><a class=\"button\" href=\"{url}\">Open the full page</a></p>")
    });
    // The address goes in last, so nothing in it is taken for a placeholder.
    let body = include_str!("express.html")
        .replace("{title}", title)
        .replace("{message}", &escape(message))
        .replace("{action}", &action)
        .replace("{url}", &escape(typed));
    format!(
        "HTTP/1.1 {status}\r\nCache-Control: no-store\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
         base-uri 'none'; frame-ancestors 'none'\r\nReferrer-Policy: no-referrer\r\n\
         X-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn redirect(to: &Url) -> String {
    format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

pub(super) async fn serve(
    mut local: TcpStream,
    pool: &Arc<CarrierPool>,
    target: &str,
    headers: &[String],
) -> Result<()> {
    // Another site may link here, but not load pages unseen as an image or a script.
    let dest = header(headers, "sec-fetch-dest");
    if !matches!(dest, "" | "document") {
        local
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    }
    let query = target.split_once('?').map_or("", |(_, q)| q);
    let typed = url::form_urlencoded::parse(query.as_bytes())
        .find(|(name, _)| name == "url")
        .map_or(String::new(), |(_, value)| value.into_owned());
    let answer = if typed.trim().is_empty() {
        let message = "Open a page as one small copy that arrives quickly on slow Wi-Fi.";
        form_page("200 OK", "SkyMux Express", message, "", None)
    } else {
        match read_address(&typed) {
            Address::Private(url) => redirect(&url),
            Address::Invalid => form_page(
                "400 Bad Request",
                "That is not a web address",
                "Check the address and try again. It should look like example.com.",
                &typed,
                None,
            ),
            Address::Express(url) => {
                match send_page(&mut local, pool, &url, headers).await? {
                    None => return Ok(()),
                    Some(ExpressReply::OpenOriginal { url: to }) => {
                        // Only ever a web address, whatever the relay says.
                        let to = Url::parse(&to).ok();
                        let to = to.filter(|u| matches!(u.scheme(), "http" | "https"));
                        redirect(&to.unwrap_or(url))
                    }
                    Some(ExpressReply::TurnedOff) => form_page(
                        "502 Bad Gateway",
                        "Express is off on the SkyMux server",
                        "Whoever runs the server can turn it on. The full page still works.",
                        &typed,
                        Some(&url),
                    ),
                    Some(ExpressReply::Failed { reason }) => form_page(
                        "502 Bad Gateway",
                        "This page did not load",
                        &reason,
                        &typed,
                        Some(&url),
                    ),
                }
            }
        }
    };
    local.write_all(answer.as_bytes()).await?;
    Ok(())
}

/// Unpacks a page and passes it to the browser as it arrives.
struct PageWriter<'a> {
    local: &'a mut TcpStream,
    zstd: zstd::stream::write::Decoder<'static, Vec<u8>>,
    written: usize,
}

impl PageWriter<'_> {
    async fn add(&mut self, compressed: &[u8]) -> Result<()> {
        // Small steps, so the cap also bounds what one frame can unpack to.
        for piece in compressed.chunks(1024) {
            self.zstd.write_all(piece)?;
            self.pass_on().await?;
        }
        // Without this, zstd holds back the end of what has arrived.
        self.zstd.flush()?;
        self.pass_on().await
    }

    async fn pass_on(&mut self) -> Result<()> {
        let ready = self.zstd.get_mut();
        if ready.is_empty() {
            return Ok(());
        }
        if self.written == 0 {
            self.local.write_all(PAGE_HEAD.as_bytes()).await?;
        }
        self.written += ready.len();
        if self.written > MAX_PAGE_BYTES {
            bail!("express page too large");
        }
        self.local.write_all(ready).await?;
        ready.clear();
        Ok(())
    }
}

/// Send the page to the browser, or return why there is none. If a carrier dies, the rest comes
/// over another one.
async fn send_page(
    local: &mut TcpStream,
    pool: &Arc<CarrierPool>,
    url: &Url,
    headers: &[String],
) -> Result<Option<ExpressReply>> {
    let mut page_id = [0; 16];
    if SystemRandom::new().fill(&mut page_id).is_err() {
        bail!("no random numbers available");
    }
    let mut request = ExpressRequest {
        page_id,
        offset: 0,
        url: address_for_relay(url),
        user_agent: header(headers, "user-agent").to_string(),
        accept_language: header(headers, "accept-language").to_string(),
    };
    let mut page = PageWriter {
        local,
        zstd: zstd::stream::write::Decoder::new(Vec::new())?,
        written: 0,
    };
    let mut fruitless = 0;
    while fruitless < MAX_FRUITLESS_ATTEMPTS {
        fruitless += 1;
        let payload = Bytes::from(serde_json::to_vec(&request)?);
        let Ok(mut stream) = pool.open_express(payload).await else {
            continue;
        };
        loop {
            let event = tokio::time::timeout(SILENCE_TIMEOUT, stream.recv()).await;
            match event {
                Ok(Some(StreamEvent::Data(chunk))) => {
                    request.offset += chunk.len();
                    fruitless = 0;
                    page.add(&chunk).await?;
                }
                Ok(Some(StreamEvent::Fin)) => return Ok(None),
                Ok(Some(StreamEvent::EdgeResp(reply))) => {
                    let reply = serde_json::from_slice(&reply)?;
                    if page.written == 0 {
                        return Ok(Some(reply));
                    }
                    page.local.write_all(CUT_SHORT.as_bytes()).await?;
                    return Ok(None);
                }
                // This carrier will not deliver the rest.
                _ => break,
            }
        }
    }
    if page.written > 0 {
        page.local.write_all(CUT_SHORT.as_bytes()).await?;
        return Ok(None);
    }
    Ok(Some(ExpressReply::Failed {
        reason: "The SkyMux server could not be reached.".to_string(),
    }))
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
        assert_eq!(address_for_relay(&url), "https://a.b/c?d=e");
    }

    #[test]
    fn only_requests_for_this_address_are_answered() {
        let local = "127.0.0.1:8080".parse().unwrap();
        let ask =
            |target: &str, host: &str| is_for_us(target, &[format!("Host: {host}\r\n")], local);
        assert!(ask("/", "127.0.0.1:8080"));
        assert!(ask("/page?url=x", "localhost:8080"));
        assert!(!ask("/page?url=x", "evil.example:8080"));
        assert!(!ask("/page?url=x", "127.0.0.1:9090"));
        assert!(!ask("/other", "127.0.0.1:8080"));
        assert!(!ask("http://127.0.0.1:8080/", "127.0.0.1:8080"));
    }

    #[test]
    fn typed_text_is_escaped() {
        let page = form_page("200 OK", "t", "<b>", "\"><script>{title}", None);
        assert!(
            page.contains("value=\"&quot;>&lt;script>{title}\""),
            "{page}"
        );
        assert!(page.contains("<p>&lt;b></p>"));
    }
}
