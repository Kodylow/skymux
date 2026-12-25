//! Express pages on the relay's own website, for someone on slow Wi-Fi who has no SkyMux yet: any
//! browser opens `/read`, and the page they ask for comes back as one small document.
//!
//! Anyone can ask, so this is off unless the operator sets a number of pages per day, and:
//!
//! - Visitors reach public addresses on port 443 only, whatever devices may reach, and run no
//!   scripts on the relay.
//! - A page opens only from this website, or from a page that this visitor opened here. A link from
//!   anywhere else shows its address first. So nobody can pass off a page of theirs as one of ours.
//! - A page is shown sandboxed. It has no part in this website, runs nothing and loads nothing.

mod limits;
mod unpacked;

use crate::config::RelayConfig;
use crate::edge::OriginFetcher;
use crate::express;
use crate::http::{HttpRequest, HttpResponse};
use crate::owner::Owner;
use anyhow::{anyhow, Result};
use limits::{Limits, TooMany, Visit, VisitorId};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_net::{
    constant_time_eq, looks_private, read_address, read_search, relay_address, Address,
    EgressPolicy,
};
use skymux_proto::express::{ExpressReply, ExpressRequest};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use unpacked::{Packer, UnpackedPage};
use url::Url;

/// Where all of this is on the website.
const HOME: &str = "/read";
/// Browsers accept a cookie of this name only over HTTPS and only from this very host.
const COOKIE: &str = "__Host-skymux-visitor";
const COOKIE_AGE_SECS: u32 = 24 * 60 * 60;
/// Longest address or search.
const MAX_TYPED: usize = 2048;
const MAX_HEADER: usize = 512;
/// Longest time for one page, so that reading very slowly can't hold a place for long.
const PAGE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

const TITLE: &str = "Read a page on slow Wi‑Fi";
const MESSAGE: &str = "Get one small copy of a web page. There is nothing to install.";
const FULL: &str = "Open the full page";

pub(crate) struct Visitors {
    origin: OriginFetcher,
    limits: Limits,
    /// Makes the keys that links carry. New each time the relay starts.
    secret: hmac::Key,
}

/// Someone who reads on the website.
struct Visitor {
    id: VisitorId,
    is_new: bool,
}

/// What a request asks for.
enum Wanted {
    Start,
    Page(Url),
    /// Goes to the site itself, because it may hold a secret.
    Directly(Url),
}

fn random_id() -> Result<[u8; 16]> {
    let mut id = [0; 16];
    let random = SystemRandom::new();
    random
        .fill(&mut id)
        .map_err(|_| anyhow!("no random numbers"))?;
    Ok(id)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn read_id(hex: &str) -> Option<VisitorId> {
    let is_hex = hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    let id = is_hex
        .then(|| u128::from_str_radix(hex, 16).ok())
        .flatten()?;
    Some(id.to_be_bytes())
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('"', "&quot;")
}

/// The search engine's page for what someone typed.
fn search_address(words: &str) -> Url {
    let mut url = Url::parse("https://html.duckduckgo.com/html/").expect("a valid address");
    url.query_pairs_mut().append_pair("q", words);
    url
}

fn find_typed(query: &str) -> String {
    let mut fields = url::form_urlencoded::parse(query.as_bytes());
    let typed = fields.find(|(name, _)| name == "url");
    typed.map_or(String::new(), |(_, typed)| typed.trim().to_string())
}

/// Read what someone typed or tapped, or what they searched for in a page.
fn read_wanted(query: &str, is_search: bool) -> Wanted {
    let typed = find_typed(query);
    if typed.is_empty() || query.len() > 3 * MAX_TYPED {
        return Wanted::Start;
    }
    let address = if is_search {
        read_search(query).unwrap_or(Address::Invalid)
    } else {
        read_address(&typed)
    };
    match address {
        Address::Express(url) => Wanted::Page(url),
        Address::Private(url) => Wanted::Directly(url),
        Address::Invalid if is_search || typed.contains("://") => Wanted::Start,
        Address::Invalid if looks_private(&typed) => Wanted::Directly(search_address(&typed)),
        Address::Invalid => Wanted::Page(search_address(&typed)),
    }
}

/// Whether `host` can go into a header as it is.
fn is_plain_host(host: &str) -> bool {
    let is_plain = |b: u8| b.is_ascii_alphanumeric() || b".-:[]".contains(&b);
    !host.is_empty() && host.len() <= 255 && host.bytes().all(is_plain)
}

struct OwnPage<'a> {
    /// Where its form goes.
    home: &'a str,
    title: &'a str,
    message: &'a str,
    /// The page itself, for someone who can wait for it.
    full: Option<&'a Url>,
    typed: &'a str,
    button: &'a str,
}

impl Default for OwnPage<'_> {
    fn default() -> Self {
        Self {
            home: HOME,
            title: TITLE,
            message: MESSAGE,
            full: None,
            typed: "",
            button: "Read",
        }
    }
}

impl OwnPage<'_> {
    fn render(&self) -> String {
        let action = self.full.map_or(String::new(), |url| {
            let url = escape(url.as_str());
            format!("<a class=\"button\" href=\"{url}\">{FULL}</a>\n")
        });
        let focus = if self.typed.is_empty() {
            " autofocus"
        } else {
            ""
        };
        // What people typed goes in last, so nothing in it is taken for a place to fill in.
        let html = include_str!("page.html")
            .replace("{message}", &escape(self.message))
            .replace("{button}", self.button)
            .replace("{home}", self.home)
            .replace("{focus}", focus)
            .replace("{title}", &escape(self.title));
        let (start, end) = html.split_once("{action}").unwrap_or((&html, ""));
        let end = end.replace("{typed}", &escape(self.typed));
        format!("{start}{action}{end}")
    }
}

/// Sends the browser on to `url`. Not a redirect, because browsers hold those to the rules for this
/// website's own forms, which name only this website.
fn go_to(url: &Url) -> String {
    let url = escape(url.as_str());
    format!(
        "<!doctype html><meta name=\"viewport\" content=\"width=device-width\">\
         <meta http-equiv=\"refresh\" content=\"0;url={url}\"><title>Opening the full page</title>\
         <p style=\"font:1.0625rem/1.5 system-ui;padding:1rem\">This page has no small copy. \
         <a href=\"{url}\">{FULL}</a></p>"
    )
}

/// A response that nothing keeps, with one of this website's own pages.
fn own_answer(status: &str, cookie: &str, html: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Cache-Control: private, no-cache\r\n{cookie}\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; \
         form-action 'self'; base-uri 'none'; frame-ancestors 'none'\r\n{}\
         Content-Length: {}\r\nConnection: close\r\n\r\n{html}",
        SAFE_HEADERS,
        html.len()
    )
}

const SAFE_HEADERS: &str = "Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\
    X-Frame-Options: DENY\r\nCross-Origin-Opener-Policy: same-origin\r\n\
    X-Robots-Tag: noindex, nofollow\r\n";

/// The head of a page that someone else wrote. `home` is where its links and searches go.
fn page_head(host: &str, home: &str, cookie: &str) -> String {
    // A browser that goes back should not have to load the page again.
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
         Cache-Control: private, max-age=600\r\nVary: Accept-Encoding\r\n{cookie}\
         Content-Security-Policy: default-src 'none'; img-src data:; style-src 'unsafe-inline'; \
         form-action http://{host}{home}/find https://{host}{home}/find; base-uri 'none'; frame-ancestors 'none'; \
         sandbox allow-forms allow-top-navigation-by-user-activation\r\n{SAFE_HEADERS}"
    )
}

fn page_bar(url: &Url) -> String {
    const LINK: &str = "style=\"color:#102742;text-decoration:underline\"";
    let (full, host) = (escape(url.as_str()), escape(url.host_str().unwrap_or("")));
    format!(
        "<p style=\"all:initial;display:block;padding:12px 16px;font:15px/1.4 system-ui;\
         background:#f0e8d6;color:#102742\"><b>{host}</b>, a small copy loaded by SkyMux, which can \
         read it. Don’t type passwords here. <a {LINK} href=\"{full}\">{FULL}</a> &nbsp; \
         <a {LINK} href=\"{HOME}\">Read another</a></p>"
    )
}

impl Visitors {
    /// `None` when the operator has not turned this on.
    pub(crate) fn new(origin: &OriginFetcher) -> Result<Option<Self>> {
        let config = &origin.config;
        if !config.has_visitors() {
            return Ok(None);
        }
        let strict = RelayConfig {
            egress_policy: EgressPolicy {
                allow_loopback: false,
                allow_private: false,
                allowed_ports: Some(vec![443]),
            },
            express_browser: None,
            express_video_encoder: None,
            ..(**config).clone()
        };
        Self::with_config(origin, strict).map(Some)
    }

    fn with_config(origin: &OriginFetcher, config: RelayConfig) -> Result<Self> {
        let secret = random_id()?;
        Ok(Self {
            limits: Limits::new(config.visitor_pages_per_day),
            origin: OriginFetcher {
                config: Arc::new(config),
                owner: Some(Owner::Visitors),
                ..origin.clone()
            },
            secret: hmac::Key::new(hmac::HMAC_SHA256, &secret),
        })
    }

    /// Whether a request is for these pages.
    pub(crate) fn is_for_us(path: &str) -> bool {
        path.strip_prefix(HOME)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    /// What links in a visitor's pages carry. Without the visitor's cookie it opens nothing, so a
    /// link that someone passes on shows its address first.
    fn key(&self, id: &VisitorId) -> String {
        hex(&hmac::sign(&self.secret, id).as_ref()[..16])
    }

    fn visit(&self, id: &VisitorId, url: &Url) -> Visit {
        let mut visit = Visit::default();
        let sum = hmac::sign(&self.secret, &[id, url.as_str().as_bytes()].concat());
        visit.copy_from_slice(&sum.as_ref()[..16]);
        visit
    }

    pub(crate) async fn serve(&self, tcp: &mut TcpStream, request: &HttpRequest) -> Result<()> {
        let rest = request.path.strip_prefix(HOME).unwrap_or("");
        let mut parts = rest.trim_matches('/').split('/');
        let (key, place) = (parts.next().unwrap_or(""), parts.next());
        // A page elsewhere may link here, but not load this unseen as a picture or a frame.
        let dest = request.header("sec-fetch-dest");
        let is_page = matches!(dest, "" | "document");
        if !request.is_read()
            || !is_page
            || parts.next().is_some()
            || !matches!(place, None | Some("find"))
        {
            let refusal = HttpResponse::error("403 Forbidden", "Open this page in a browser");
            refusal.write(tcp, request.method == "HEAD").await;
            return Ok(());
        }
        let visitor = self.recognize(request)?;
        let own_key = self.key(&visitor.id);
        let home = &format!("{HOME}/{own_key}");
        let cookie = if visitor.is_new {
            format!(
                "Set-Cookie: {COOKIE}={}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={COOKIE_AGE_SECS}\r\n",
                hex(&visitor.id)
            )
        } else {
            String::new()
        };
        // Pages are sandboxed, so to the browser they are another site and need the key.
        let is_from_here = request.header("sec-fetch-site") == "same-origin"
            || constant_time_eq(key.as_bytes(), own_key.as_bytes());
        // Safari asks again when someone goes back, and doesn't say that the page was opened from here.
        let is_back = |url| {
            let visit = self.visit(&visitor.id, url);
            self.limits.has_opened(limits::now(), &visit)
        };
        let html = match read_wanted(&request.query, place.is_some()) {
            _ if request.method == "HEAD" => String::new(),
            Wanted::Start => OwnPage {
                home,
                ..OwnPage::default()
            }
            .render(),
            Wanted::Page(url) | Wanted::Directly(url) if !is_from_here && !is_back(&url) => {
                OwnPage {
                    home,
                    title: &format!("Read {}?", url.host_str().unwrap_or("this page")),
                    message: "A link brought you here. Check the address before you go on.",
                    typed: url.as_str(),
                    ..OwnPage::default()
                }
                .render()
            }
            Wanted::Directly(url) => go_to(&url),
            Wanted::Page(url) => {
                match self
                    .send_page(tcp, request, &visitor, home, &cookie, &url)
                    .await?
                {
                    None => return Ok(()),
                    Some((status, html)) => {
                        let answer = own_answer(status, &cookie, &html);
                        return Ok(tcp.write_all(answer.as_bytes()).await?);
                    }
                }
            }
        };
        let answer = own_answer("200 OK", &cookie, &html);
        Ok(tcp.write_all(answer.as_bytes()).await?)
    }

    fn recognize(&self, request: &HttpRequest) -> Result<Visitor> {
        let cookies = request.headers.iter().filter(|(name, _)| name == "cookie");
        let mut cookies = cookies.flat_map(|(_, value)| value.split(';'));
        let id = cookies.find_map(|cookie| {
            let (name, value) = cookie.trim().split_once('=')?;
            (name == COOKIE).then(|| read_id(value)).flatten()
        });
        Ok(match id {
            Some(id) => Visitor { id, is_new: false },
            None => Visitor {
                id: random_id()?,
                is_new: true,
            },
        })
    }

    /// Sends the page at `url`, or returns the status and what to show instead.
    async fn send_page(
        &self,
        tcp: &mut TcpStream,
        request: &HttpRequest,
        visitor: &Visitor,
        home: &str,
        cookie: &str,
        url: &Url,
    ) -> Result<Option<(&'static str, String)>> {
        let failed = |status, title: &str, message: &str| {
            let page = OwnPage {
                home,
                title,
                message,
                full: Some(url),
                typed: url.as_str(),
                button: "Try again",
            };
            Ok(Some((status, page.render())))
        };
        let site = url.host_str().unwrap_or("");
        let place = self.limits.open(
            limits::now(),
            request.peer,
            visitor.id,
            site,
            self.visit(&visitor.id, url),
        );
        let _place = match place {
            Ok(place) => place,
            Err(TooMany::ForNow) => {
                return failed(
                    "429 Too Many Requests",
                    "Many pages at once",
                    "You, or others on this Wi‑Fi, opened many pages in a short time. Try again in a few minutes.",
                )
            }
            Err(TooMany::Today) => {
                return failed(
                    "429 Too Many Requests",
                    "No more pages today",
                    "Reading here without SkyMux has a daily limit, and it has been reached.",
                )
            }
        };
        let header = |name| {
            let value = request.header(name);
            let is_usable = value.len() <= MAX_HEADER;
            if is_usable { value } else { "" }.to_string()
        };
        let wanted = ExpressRequest {
            page_id: random_id()?,
            offset: 0,
            url: relay_address(url),
            user_agent: header("user-agent"),
            accept_language: header("accept-language"),
            is_for_later: false,
            ahead: Vec::new(),
            known: Vec::new(),
            picture_key: None,
            wanted_picture: None,
            plays_video: false,
        };
        let host = request.header("host");
        let host = if is_plain_host(host) {
            host
        } else {
            "localhost"
        };
        let (mut from_browser, to_browser) = tcp.split();
        let packer = Packer::new(request.header("accept-encoding"))?;
        let head = page_head(host, home, cookie);
        let mut browser = UnpackedPage::new(to_browser, head, page_bar(url), packer)?;
        let sending = async {
            let origin = self.origin.clone();
            express::answer(
                &mut browser,
                wanted,
                origin,
                Owner::Visitors,
                Some(home.to_string()),
            )
            .await?;
            browser.finish().await
        };
        // Someone who goes elsewhere leaves their place to others at once.
        let left = async {
            let mut rest = [0; 64];
            while from_browser.read(&mut rest).await.is_ok_and(|n| n > 0) {}
        };
        let reply = tokio::select! {
            reply = tokio::time::timeout(PAGE_TIMEOUT, sending) => reply??,
            () = left => return Ok(None),
        };
        match reply {
            None => Ok(None),
            Some(ExpressReply::OpenOriginal { url: to }) => {
                let to = Url::parse(&to).ok();
                let to = to.filter(|to| matches!(to.scheme(), "http" | "https"));
                Ok(Some(("200 OK", go_to(to.as_ref().unwrap_or(url)))))
            }
            Some(ExpressReply::TurnedOff) => failed(
                "503 Service Unavailable",
                "Reading here is off",
                "The full page still works.",
            ),
            Some(ExpressReply::Failed { reason }) => {
                failed("502 Bad Gateway", "This page did not load", &reason)
            }
        }
    }
}

#[cfg(test)]
mod tests;
