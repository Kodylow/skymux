//! Express pages: the relay loads a page on the ground and sends one small document, which this
//! serves to the browser at `/page?url=…` on the local HTTP proxy's own address.
//!
//! The relay can read a page opened this way, so it happens only when the reader asks for it. It
//! gets the address, the browser's name and its languages, and never a cookie.
//!
//! A page can also be saved on this device. It then opens from here at once, with or without a
//! connection, and SkyMux loads what changed while it is being read.

mod page;
mod save;

use crate::saved::{SavedPage, SavedPages, StoredPiece};
use anyhow::{bail, Result};
use bytes::{Buf, Bytes};
use page::{describe_age, escape, live_bar, local_link, notice, saved_bar, send_stored};
use page::{KnownPieces, Output, PageWriter};
use ring::rand::{SecureRandom, SystemRandom};
pub use save::{is_page_saved, save_page, SaveError};
use save::{on_disk, refresh};
use skymux_core::{CarrierPool, StreamEvent};
use skymux_proto::express::{ExpressReply, ExpressRequest, REPLY};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

/// Longer than the relay takes to give up on a page.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(25);
/// Attempts in a row that bring nothing new before the page is given up.
const MAX_FRUITLESS_ATTEMPTS: u32 = 4;
/// A saved page that was current this recently is not checked again when it opens.
const FRESH_FOR: Duration = Duration::from_secs(5 * 60);
/// Longest form that the local pages send: one address.
const MAX_FORM_BYTES: usize = 16 * 1024;
/// Saved pages to bring up to date at once. The relay works on 32 for everyone.
const PARALLEL_UPDATES: usize = 3;
const FORM_TIMEOUT: Duration = Duration::from_secs(10);

const FORBIDDEN: &str = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const HOME_MESSAGE: &str = "Open a page as one small copy that arrives quickly on slow Wi-Fi.";
const NO_SERVER: &str = "Pages you have not saved need a SkyMux server, and SkyMux is running \
    without one. The full page still works.";
const NO_SERVER_SAVE: &str = "Saving and updating pages needs one. Saved pages still open here.";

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
    if !matches!(path, "/" | "/page" | "/save" | "/remove" | "/update") {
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
fn relay_address(url: &Url) -> String {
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

/// One of the proxy's own pages: an address box, with a message that also explains failures.
#[derive(Default)]
struct FormPage<'a> {
    status: &'a str,
    title: &'a str,
    message: &'a str,
    typed: &'a str,
    /// HTML that goes under the message.
    action: String,
    /// HTML that goes under the address box.
    list: String,
    can_save: bool,
}

impl FormPage<'_> {
    fn render(&self) -> String {
        let save = if self.can_save {
            "<button class=\"second\" formaction=\"/save\" formmethod=\"post\">Save for the flight</button>"
        } else {
            ""
        };
        // The address goes in last, so nothing in it is taken for a placeholder. Neither is
        // anything in the list, which holds titles.
        let html = include_str!("express.html")
            .replace("{title}", self.title)
            .replace("{message}", &escape(self.message))
            .replace("{action}", &self.action)
            .replace("{save}", save);
        let (start, end) = html.split_once("{list}").unwrap_or((&html, ""));
        let start = start.replace("{url}", &escape(self.typed));
        let body = format!("{start}{}{end}", self.list);
        // The browser names this page as the origin of its forms only under this referrer policy.
        format!(
            "HTTP/1.1 {}\r\nCache-Control: no-store\r\nContent-Type: text/html; charset=utf-8\r\n\
             Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
             base-uri 'none'; frame-ancestors 'none'\r\nReferrer-Policy: same-origin\r\n\
             X-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.status,
            body.len()
        )
    }
}

fn open_button(href: &str, label: &str) -> String {
    let href = escape(href);
    format!("<p><a class=\"button\" href=\"{href}\">{label}</a></p>")
}

fn full_page_button(url: &Url) -> String {
    open_button(url.as_str(), "Open the full page")
}

/// A button that asks the proxy to do something, about the page at `url` if there is one.
fn post_button(action: &str, url: &str, label: &str, name: &str) -> String {
    let (url, name) = (escape(url), escape(name));
    format!(
        "<form action=\"{action}\" method=\"post\"><input type=\"hidden\" name=\"url\" value=\"{url}\">\
         <button class=\"second\" aria-label=\"{name}\">{label}</button></form>"
    )
}

fn saved_list(pages: &[SavedPage]) -> String {
    if pages.is_empty() {
        return String::new();
    }
    let rows = pages.iter().map(|page| {
        let (href, title) = (local_link("/page", &page.url), escape(&page.title));
        let (age, kb) = (describe_age(page.age()), page.bytes.div_ceil(1024));
        let remove = post_button(
            "/remove",
            &page.url,
            "Remove",
            &format!("Remove {}", page.title),
        );
        format!(
            "<li><a href=\"{}\">{title}</a><small>Saved {age}, {kb} KB</small>{remove}</li>",
            escape(&href)
        )
    });
    format!(
        "<h2>Saved for your flight</h2><ul>{}</ul>{}",
        rows.collect::<String>(),
        post_button("/update", "", "Update all", "Update all saved pages")
    )
}

fn redirect(to: &Url) -> String {
    format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

/// Who the page is for, as far as the site may know.
struct Reader {
    user_agent: String,
    accept_language: String,
}

/// What answers requests for the local proxy's own address.
pub(super) struct LocalPages<'a> {
    /// The way to the relay, if SkyMux is using one.
    pub(super) pool: Option<&'a Arc<CarrierPool>>,
    pub(super) saved: Option<&'a SavedPages>,
}

/// A request for the local proxy's own address.
pub(super) struct LocalRequest<'a> {
    pub(super) method: &'a str,
    pub(super) target: &'a str,
    pub(super) headers: &'a [String],
    /// Part of the body that has been read already.
    pub(super) early: Vec<u8>,
}

fn find_url(form: &[u8]) -> String {
    url::form_urlencoded::parse(form)
        .find(|(name, _)| name == "url")
        .map_or(String::new(), |(_, value)| value.trim().to_string())
}

/// Read the address in a form that one of the proxy's own pages sent. `None` when it came from
/// anywhere else: other sites may link to these pages, but not press their buttons.
async fn read_form(local: &mut TcpStream, request: &LocalRequest<'_>) -> Result<Option<String>> {
    let host = header(request.headers, "host");
    let origin = header(request.headers, "origin");
    let len = header(request.headers, "content-length").parse::<usize>();
    let len = len.ok().filter(|len| *len <= MAX_FORM_BYTES);
    let (Some(len), true) = (len, origin.strip_prefix("http://") == Some(host)) else {
        return Ok(None);
    };
    let mut form = request.early.clone();
    let have = form.len().min(len);
    form.resize(len, 0);
    tokio::time::timeout(FORM_TIMEOUT, local.read_exact(&mut form[have..])).await??;
    Ok(Some(find_url(&form)))
}

impl LocalPages<'_> {
    pub(super) async fn serve(
        &self,
        mut local: TcpStream,
        request: LocalRequest<'_>,
    ) -> Result<()> {
        // Another site may link here, but not load pages unseen as an image or a script.
        let dest = header(request.headers, "sec-fetch-dest");
        let (path, query) = request
            .target
            .split_once('?')
            .unwrap_or((request.target, ""));
        let answer = if !matches!(dest, "" | "document") {
            None
        } else if request.method == "GET" {
            let typed = find_url(query.as_bytes());
            match path {
                "/page" if !typed.is_empty() => {
                    let opened = self.open(&mut local, &typed, request.headers).await?;
                    let Some(answer) = opened else { return Ok(()) };
                    Some(answer)
                }
                "/save" if !typed.is_empty() && self.saved.is_some() => Some(ask_to_save(&typed)),
                "/" | "/page" => Some(self.home("SkyMux Express", HOME_MESSAGE).await),
                _ => None,
            }
        } else {
            match (read_form(&mut local, &request).await?, self.saved) {
                (Some(url), Some(saved)) => self.change(saved, path, &url, request.headers).await?,
                _ => None,
            }
        };
        let answer = answer.unwrap_or_else(|| FORBIDDEN.to_string());
        local.write_all(answer.as_bytes()).await?;
        Ok(())
    }

    /// The page at `/`, which also reports what a button did.
    async fn home(&self, title: &str, message: &str) -> String {
        let listed = self.saved.filter(|saved| saved.is_listed());
        let pages = match listed {
            Some(saved) => on_disk(saved, |s| s.list()).await,
            None => Ok(Ok(Vec::new())),
        };
        FormPage {
            status: "200 OK",
            title,
            message,
            list: saved_list(&pages.ok().and_then(Result::ok).unwrap_or_default()),
            can_save: self.saved.is_some() && self.pool.is_some(),
            ..FormPage::default()
        }
        .render()
    }

    /// Do what a button asks. `None` when there is no such button.
    async fn change(
        &self,
        saved: &SavedPages,
        path: &str,
        url: &str,
        headers: &[String],
    ) -> Result<Option<String>> {
        let agent = header(headers, "user-agent");
        let language = header(headers, "accept-language");
        Ok(Some(match (path, self.pool) {
            ("/save" | "/update", None) => {
                self.home("Not connected to a SkyMux server", NO_SERVER_SAVE)
                    .await
            }
            ("/save", Some(pool)) => match save_page(pool, saved, url, agent, language).await {
                Ok(()) => {
                    let Address::Express(url) = read_address(url) else {
                        return Ok(None);
                    };
                    let action = open_button(&local_link("/page", url.as_str()), "Open it");
                    FormPage {
                        status: "200 OK",
                        title: "Saved for the flight",
                        message: "It opens here at once, even without Wi-Fi.",
                        action,
                        can_save: true,
                        ..FormPage::default()
                    }
                    .render()
                }
                Err(e) => FormPage {
                    status: "502 Bad Gateway",
                    title: "This page was not saved",
                    message: &e.to_string(),
                    typed: url,
                    can_save: true,
                    ..FormPage::default()
                }
                .render(),
            },
            ("/remove", _) if saved.is_listed() => {
                let url = url.to_string();
                match on_disk(saved, move |s| s.remove(&url)).await? {
                    Ok(_) => self.home("Page removed", HOME_MESSAGE).await,
                    Err(e) => self.home("Page not removed", &e.to_string()).await,
                }
            }
            ("/update", Some(pool)) if saved.is_listed() => {
                let (updated, all) = update_all(pool, saved, agent, language).await?;
                if updated == all {
                    self.home("Ready for your flight", "Every saved page is up to date.")
                        .await
                } else {
                    let message = format!(
                        "{updated} of {all} pages are up to date. The others keep their earlier copy."
                    );
                    self.home("Some pages did not update", &message).await
                }
            }
            _ => return Ok(None),
        }))
    }

    /// Send the page that the reader typed or tapped to the browser, or return what to send
    /// instead.
    async fn open(
        &self,
        local: &mut TcpStream,
        typed: &str,
        headers: &[String],
    ) -> Result<Option<String>> {
        let url = match read_address(typed) {
            Address::Private(url) => return Ok(Some(redirect(&url))),
            Address::Invalid => {
                let page = FormPage {
                    status: "400 Bad Request",
                    title: "That is not a web address",
                    message: "Check the address and try again. It should look like example.com.",
                    typed,
                    ..FormPage::default()
                };
                return Ok(Some(page.render()));
            }
            Address::Express(url) => url,
        };
        let reader = Reader {
            user_agent: header(headers, "user-agent").to_string(),
            accept_language: header(headers, "accept-language").to_string(),
        };
        if let Some(saved) = self.saved {
            let key = relay_address(&url);
            if let Some((info, pieces)) = on_disk(saved, move |s| s.load(&key)).await? {
                let copy = (info, pieces);
                self.open_saved(local, saved, &url, copy, &reader).await?;
                return Ok(None);
            }
        }
        let failure = |title, message| FormPage {
            status: "502 Bad Gateway",
            title,
            message,
            typed,
            action: full_page_button(&url),
            ..FormPage::default()
        };
        let Some(pool) = self.pool else {
            let page = failure("This page is not saved", NO_SERVER);
            return Ok(Some(page.render()));
        };
        let bar = live_bar(&url, self.saved.is_some());
        let mut page = PageWriter::new(Output::Browser { local, bar }, KnownPieces::default())?;
        let address = relay_address(&url);
        let received = receive_page(
            &mut page,
            pool,
            &address,
            &reader,
            Vec::new(),
            MAX_FRUITLESS_ATTEMPTS,
        );
        Ok(received.await?.as_ref().map(|reply| match reply {
            ExpressReply::OpenOriginal { url: to } => {
                // Only ever a web address, whatever the relay says.
                let to = Url::parse(to).ok();
                let to = to.filter(|u| matches!(u.scheme(), "http" | "https"));
                redirect(to.as_ref().unwrap_or(&url))
            }
            ExpressReply::TurnedOff => failure(
                "Express is off on the SkyMux server",
                "Whoever runs the server can turn it on. The full page still works.",
            )
            .render(),
            ExpressReply::Failed { reason } => failure("This page did not load", reason).render(),
        }))
    }

    /// Show the saved copy at once. Then load what changed, and say under the page how that went.
    async fn open_saved(
        &self,
        local: &mut TcpStream,
        saved: &SavedPages,
        url: &Url,
        (info, pieces): (SavedPage, Vec<StoredPiece>),
        reader: &Reader,
    ) -> Result<()> {
        let sent = send_stored(local, &pieces, &saved_bar(url, &info)).await;
        let Some(pool) = self.pool.filter(|_| info.age() >= FRESH_FOR) else {
            return sent;
        };
        // Goes on if the reader has left, so that the next visit finds the new copy.
        let text = match refresh(pool, saved, relay_address(url), reader, pieces).await {
            Ok(false) => return sent,
            Ok(true) => {
                let link = local_link("/page", url.as_str());
                notice("There is a newer version.", Some((&link, "Show it")))
            }
            Err(_) => notice("SkyMux could not check for a newer version.", None),
        };
        sent?;
        Ok(local.write_all(text.as_bytes()).await?)
    }
}

/// Before saving from a link, which another site could have made.
fn ask_to_save(typed: &str) -> String {
    FormPage {
        status: "200 OK",
        title: "Save this page for the flight?",
        message: "It will open at once, even without Wi-Fi. This device keeps the copy.",
        typed,
        can_save: true,
        ..FormPage::default()
    }
    .render()
}

/// Returns how many saved pages are now up to date, and how many there are.
async fn update_all(
    pool: &Arc<CarrierPool>,
    saved: &SavedPages,
    user_agent: &str,
    accept_language: &str,
) -> Result<(usize, usize)> {
    let pages = on_disk(saved, |s| s.list()).await??;
    let all = pages.len();
    let slots = Arc::new(Semaphore::new(PARALLEL_UPDATES));
    let mut updates = JoinSet::new();
    for page in pages {
        let (pool, saved, slots) = (pool.clone(), saved.clone(), slots.clone());
        let (agent, language) = (user_agent.to_string(), accept_language.to_string());
        updates.spawn(async move {
            let _slot = slots.acquire().await;
            save_page(&pool, &saved, &page.url, &agent, &language).await
        });
    }
    let results = updates.join_all().await;
    Ok((results.iter().filter(|r| r.is_ok()).count(), all))
}

/// Receive the page into `page`, or return why there is none. If a carrier dies, the rest comes
/// over another one. `attempts` in a row that bring nothing new end it.
async fn receive_page(
    page: &mut PageWriter<'_>,
    pool: &Arc<CarrierPool>,
    url: &str,
    reader: &Reader,
    known: Vec<u64>,
    attempts: u32,
) -> Result<Option<ExpressReply>> {
    let mut page_id = [0; 16];
    if SystemRandom::new().fill(&mut page_id).is_err() {
        bail!("no random numbers available");
    }
    let mut request = ExpressRequest {
        page_id,
        offset: 0,
        url: url.to_string(),
        user_agent: reader.user_agent.clone(),
        accept_language: reader.accept_language.clone(),
        known,
    };
    let mut fruitless = 0;
    while fruitless < attempts {
        fruitless += 1;
        let payload = Bytes::from(serde_json::to_vec(&request)?);
        let Ok(mut stream) = pool.open_express(payload).await else {
            continue;
        };
        let mut kind = None;
        let mut reply = Vec::new();
        loop {
            match tokio::time::timeout(SILENCE_TIMEOUT, stream.recv()).await {
                Ok(Some(StreamEvent::Data(mut chunk))) => {
                    let kind = *kind.get_or_insert_with(|| chunk.get_u8());
                    if kind == REPLY {
                        reply.extend_from_slice(&chunk);
                    } else if !chunk.is_empty() {
                        request.offset += chunk.len();
                        fruitless = 0;
                        page.add(&chunk).await?;
                    }
                }
                Ok(Some(StreamEvent::Fin)) if kind == Some(REPLY) => {
                    let reply = serde_json::from_slice(&reply)?;
                    return Ok((!page.cut_short().await?).then_some(reply));
                }
                Ok(Some(StreamEvent::Fin)) if kind.is_some() => return Ok(None),
                // The rest will not come this way.
                _ => break,
            }
        }
    }
    let reason = "The SkyMux server could not be reached.".to_string();
    Ok((!page.cut_short().await?).then_some(ExpressReply::Failed { reason }))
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
        let page = FormPage {
            message: "<b>",
            typed: "\"><script>{title}",
            ..FormPage::default()
        }
        .render();
        assert!(
            page.contains("value=\"&quot;>&lt;script>{title}\""),
            "{page}"
        );
        assert!(page.contains("<p>&lt;b></p>"));
    }
}
