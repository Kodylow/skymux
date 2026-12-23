//! Express pages: the relay loads a page on the ground and sends one small document, which this
//! serves to the browser at `/page?url=…` on the local HTTP proxy's own address.
//!
//! The relay can read a page opened this way, so it happens only when the reader asks for it. It
//! gets the address, the browser's name and its languages, and never a cookie.
//!
//! A page can also be saved on this device. It then opens from here at once, with or without a
//! connection, and SkyMux loads what changed while it is being read. A page that cannot load now can
//! be asked for, and loads once there is a connection.

mod address;
mod find;
mod pack_page;
mod page;
mod pictures;
mod receive;
mod recent;
mod save;
mod sealed;

use crate::pack_list::{pack_status, public_site, remove_packed, remove_page, Browser, PackList};
use crate::saved::{PageKind, SavedPage, SavedPages, StoredPiece};
use address::{read_address, relay_address, Address};
use anyhow::Result;
use pack_page::{later_list, megabytes, pack_section, read_choices};
use page::{
    describe_age, escape, live_bar, local_link, notice, page_head, post_button, saved_bar,
    send_stored,
};
use page::{KnownPieces, Output, PageWriter};
pub(crate) use pictures::Pictures;
use receive::receive_page;
pub(crate) use receive::ExpressRoute;
pub(crate) use recent::RecentPages;
pub use save::{is_page_saved, SaveError};
use save::{on_disk, refresh};
pub(crate) use save::{read_page_address, save_page};
use skymux_proto::express::ExpressReply;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;
use url::Url;

/// Time without anything new before a page that the reader waits for is given up.
const GIVE_UP: Duration = Duration::from_secs(90);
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

/// Whether a request to the HTTP proxy is for the proxy itself. The `Host` must be a local
/// address, so a website cannot reach these pages by pointing its own name at this device.
pub(super) fn is_for_us(target: &str, headers: &[String], local: SocketAddr) -> bool {
    let path = target.split('?').next().unwrap_or("");
    let ours = [
        "/", "/page", "/find", "/save", "/remove", "/update", "/later", "/forget", "/pack",
        "/unpack", "/picture",
    ];
    if !ours.contains(&path) {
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
    /// The operator of the server cannot read pages.
    is_sealed: bool,
}

impl FormPage<'_> {
    fn render(&self) -> String {
        let reader = if self.is_sealed {
            "A sealed SkyMux server loads the page and sends a small copy of it, so whoever runs the server can't read that page. SkyMux checks that first, and loads nothing if the check fails."
        } else {
            "The SkyMux server loads the page and sends a small copy of it, so the server can read that page."
        };
        let save = if self.can_save {
            "<button class=\"second\" formaction=\"/save\" formmethod=\"post\">Save for the flight</button>\
             <p class=\"hint\">Saving can take up to a minute.</p>"
        } else {
            ""
        };
        // The address goes in last, so nothing in it is taken for a placeholder. Neither is
        // anything in the list, which holds titles.
        let html = include_str!("express.html")
            .replace("{title}", self.title)
            .replace("{message}", &escape(self.message))
            .replace("{action}", &self.action)
            .replace("{save}", save)
            .replace("{reader}", reader);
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

fn browser(headers: &[String]) -> Browser {
    Browser {
        user_agent: header(headers, "user-agent").to_string(),
        accept_language: header(headers, "accept-language").to_string(),
    }
}

fn open_button(href: &str, label: &str) -> String {
    let href = escape(href);
    format!("<p><a class=\"button\" href=\"{href}\">{label}</a></p>")
}

fn full_page_button(url: &Url) -> String {
    open_button(url.as_str(), "Open the full page")
}

/// Goes straight to the search engine, because what someone looks for is not the relay's business.
fn search_button(typed: &str) -> String {
    let query: String = url::form_urlencoded::byte_serialize(typed.as_bytes()).collect();
    open_button(
        &format!("https://duckduckgo.com/?q={query}"),
        "Search the web",
    )
}

fn saved_list(pages: &[SavedPage]) -> String {
    let (packed, asked_for): (Vec<_>, Vec<_>) = pages.iter().partition(|p| p.kind.is_packed());
    let mut list = String::new();
    if !asked_for.is_empty() {
        let update = post_button("/update", "", "Update all", "Update all saved pages");
        let rows = rows(&asked_for);
        list = format!("<h2>Saved for your flight</h2><ul>{rows}</ul>{update}");
    }
    if !packed.is_empty() {
        let bytes = megabytes(packed.iter().map(|page| page.bytes).sum());
        list.push_str(&format!(
            "<details><summary>Packed for you: {}, {bytes}</summary><ul>{}</ul></details>",
            packed.len(),
            rows(&packed)
        ));
    }
    list
}

fn rows(pages: &[&SavedPage]) -> String {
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
    rows.collect()
}

fn redirect(to: &Url) -> String {
    format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

/// What answers requests for the local proxy's own address.
#[derive(Clone, Default)]
pub(crate) struct LocalPages {
    /// The way to the relay, if SkyMux is using one.
    pub(crate) route: Option<ExpressRoute>,
    pub(crate) saved: Option<SavedPages>,
    pub(crate) recent: RecentPages,
    pub(crate) pictures: Arc<Pictures>,
    /// Told when there may be something new to load.
    pub(crate) list_changed: Arc<Notify>,
}

/// A request for the local proxy's own address.
pub(super) struct LocalRequest<'a> {
    pub(super) method: &'a str,
    pub(super) target: &'a str,
    pub(super) headers: &'a [String],
    /// Part of the body that has been read already.
    pub(super) early: Vec<u8>,
}

fn find_field(form: &[u8], field: &str) -> Option<String> {
    url::form_urlencoded::parse(form)
        .find(|(name, _)| name == field)
        .map(|(_, value)| value.trim().to_string())
}

fn find_url(form: &[u8]) -> String {
    find_field(form, "url").unwrap_or_default()
}

/// Read a form that one of the proxy's own pages sent. `None` when it came from
/// anywhere else: other sites may link to these pages, but not press their buttons.
async fn read_form(local: &mut TcpStream, request: &LocalRequest<'_>) -> Result<Option<Vec<u8>>> {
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
    Ok(Some(form))
}

impl LocalPages {
    fn is_sealed(&self) -> bool {
        self.route.as_ref().is_some_and(ExpressRoute::is_sealed)
    }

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
        let reader = browser(request.headers);
        if path == "/picture" {
            if let (true, Some(route)) = (matches!(dest, "" | "image"), &self.route) {
                if self
                    .pictures
                    .serve(&mut local, route, query, &reader)
                    .await?
                {
                    return Ok(());
                }
            }
            return Ok(local.write_all(FORBIDDEN.as_bytes()).await?);
        }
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
                "/find" => find::go_to_answer(query),
                "/save" if !typed.is_empty() && self.saved.is_some() => {
                    Some(ask_to_save(&typed, self.is_sealed()))
                }
                "/" | "/page" => Some(self.home("SkyMux Express", HOME_MESSAGE).await),
                _ => None,
            }
        } else {
            match (read_form(&mut local, &request).await?, &self.saved) {
                (Some(form), Some(saved)) => {
                    self.change(saved, path, &form, request.headers).await?
                }
                _ => None,
            }
        };
        let answer = answer.unwrap_or_else(|| FORBIDDEN.to_string());
        local.write_all(answer.as_bytes()).await?;
        Ok(())
    }

    /// The page at `/`, which also reports what a button did.
    async fn home(&self, title: &str, message: &str) -> String {
        let listed = self.saved.as_ref().filter(|saved| saved.is_listed());
        let list = match listed {
            Some(saved) => self.lists(saved).await.unwrap_or_default(),
            None => String::new(),
        };
        FormPage {
            status: "200 OK",
            title,
            message,
            list,
            can_save: self.saved.is_some() && self.route.is_some(),
            is_sealed: self.is_sealed(),
            ..FormPage::default()
        }
        .render()
    }

    /// Everything on this device, for a computer, where nobody else can open the local page.
    async fn lists(&self, saved: &SavedPages) -> Result<String> {
        let (pages, status) = on_disk(saved, |s| (s.list(), pack_status(s))).await?;
        let (pages, status) = (pages?, status?);
        let can_pack = self.route.is_some() || status.choices.is_on;
        let pack = if can_pack {
            pack_section(&status, self.is_sealed())
        } else {
            String::new()
        };
        Ok(saved_list(&pages) + &later_list(&status.later) + &pack)
    }

    /// Change what SkyMux packs, and let it start on that.
    async fn change_list(
        &self,
        saved: &SavedPages,
        browser: Browser,
        change: impl FnOnce(&mut PackList) + Send + 'static,
    ) -> Result<()> {
        let change = move |list: &mut PackList| {
            list.browser = browser;
            change(list);
        };
        on_disk(saved, |s| PackList::change(s, change)).await??;
        self.list_changed.notify_one();
        Ok(())
    }

    /// Count a visit to the site, if its reader allows that.
    async fn note_visit(&self, saved: &SavedPages, url: &Url, browser: &Browser) -> Result<()> {
        let Some(site) = public_site(url) else {
            return Ok(());
        };
        let browser = browser.clone();
        let noted = on_disk(saved, move |s| {
            if !PackList::read(s).wants_visit(&site) {
                return Ok(());
            }
            PackList::change(s, |list| {
                list.browser = browser;
                list.note_visit(&site);
            })
        });
        Ok(noted.await??)
    }

    /// Do what a button asks. `None` when there is no such button.
    async fn change(
        &self,
        saved: &SavedPages,
        path: &str,
        form: &[u8],
        headers: &[String],
    ) -> Result<Option<String>> {
        let browser = browser(headers);
        let url = &*find_url(form);
        Ok(Some(match (path, &self.route) {
            ("/save" | "/update", None) => {
                self.home("Not connected to a SkyMux server", NO_SERVER_SAVE)
                    .await
            }
            ("/save", Some(route)) => {
                match save_page(route, saved, url, PageKind::Picked, &browser).await {
                    Ok(()) => {
                        // It may link to stories.
                        self.change_list(saved, browser, PackList::pack_soon)
                            .await?;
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
                            is_sealed: self.is_sealed(),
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
                        is_sealed: self.is_sealed(),
                        ..FormPage::default()
                    }
                    .render(),
                }
            }
            ("/remove", _) if saved.is_listed() => {
                let url = url.to_string();
                match on_disk(saved, move |s| remove_page(s, &url)).await? {
                    Ok(_) => self.home("Page removed", HOME_MESSAGE).await,
                    Err(e) => self.home("Page not removed", &e.to_string()).await,
                }
            }
            ("/update", Some(route)) if saved.is_listed() => {
                let (updated, all) = update_all(route, saved, &browser).await?;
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
            ("/later", _) => {
                let Some(url) = read_page_address(url) else {
                    return Ok(None);
                };
                self.change_list(saved, browser, |list| list.add_later(url))
                    .await?;
                let message = if saved.is_listed() {
                    "It loads as soon as there is a connection, and is then kept on this device."
                } else {
                    "It loads as soon as there is a connection. Then you find it in the SkyMux app."
                };
                self.home("SkyMux will load that page", message).await
            }
            ("/forget", _) if saved.is_listed() => {
                let url = url.to_string();
                self.change_list(saved, browser, move |list| list.forget_later(&url))
                    .await?;
                self.home("Page removed", HOME_MESSAGE).await
            }
            ("/pack", _) if saved.is_listed() => {
                let choices = read_choices(|name| find_field(form, name).is_some());
                self.change_list(saved, browser, move |list| list.choose(choices))
                    .await?;
                let message = if choices.is_on {
                    "SkyMux packs whenever the connection is good and it is on."
                } else {
                    "SkyMux no longer packs by itself. Pages it packed stay until you remove them."
                };
                self.home("Choices saved", message).await
            }
            ("/unpack", _) if saved.is_listed() => match on_disk(saved, remove_packed).await? {
                Ok(()) => self.home("Packed pages removed", HOME_MESSAGE).await,
                Err(e) => self.home("Pages not removed", &e.to_string()).await,
            },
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
                    message: "Check the address, or search the web for it instead.",
                    typed,
                    action: search_button(typed),
                    is_sealed: self.is_sealed(),
                    ..FormPage::default()
                };
                return Ok(Some(page.render()));
            }
            Address::Express(url) => url,
        };
        let browser = browser(headers);
        if let Some(saved) = &self.saved {
            if let Err(e) = self.note_visit(saved, &url, &browser).await {
                tracing::debug!(error = %e, "a visit was not counted");
            }
            let key = relay_address(&url);
            if let Some((info, pieces)) = on_disk(saved, move |s| s.load(&key)).await? {
                let copy = (info, pieces);
                let head = page_head(header(headers, "host"));
                self.open_saved(local, head, saved, &url, copy, &browser)
                    .await?;
                return Ok(None);
            }
        }
        let failure = |title, message| FormPage {
            status: "502 Bad Gateway",
            title,
            message,
            typed,
            action: full_page_button(&url),
            is_sealed: self.is_sealed(),
            ..FormPage::default()
        };
        let later = match &self.saved {
            Some(_) => post_button("/later", url.as_str(), "Load it later", "Load it later"),
            None => String::new(),
        };
        let Some(route) = &self.route else {
            let mut page = failure("This page is not saved", NO_SERVER);
            page.action.push_str(&later);
            return Ok(Some(page.render()));
        };
        let bar = live_bar(&url, self.saved.is_some());
        // A sealed server's own operator sees sizes, which would show who has been on a site before.
        let recent = (!route.is_sealed()).then_some(&self.recent);
        let site = url.host_str().unwrap_or("");
        let had = recent.map_or(Vec::new(), |recent| recent.of(site));
        let known = KnownPieces::of(&had);
        let head = page_head(header(headers, "host"));
        let output = Output::Browser {
            local,
            head,
            bar,
            seen: Vec::new(),
        };
        let mut page = PageWriter::new(output, known)?;
        let address = relay_address(&url);
        let number = self.pictures.new_page();
        let key = self.pictures.key().filter(|_| !route.is_sealed());
        let received = receive_page(&mut page, route, &address, &browser, key, GIVE_UP).await;
        if let Some(recent) = recent {
            let seen = page.into_seen();
            let (pictures, route, html) = (self.pictures.clone(), route.clone(), seen.clone());
            tokio::spawn(async move { pictures.load_rest(number, html, route, browser).await });
            recent.add(site, seen);
        }
        Ok(received?.as_ref().map(|reply| match reply {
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
            ExpressReply::Failed { reason } => {
                let mut page = failure("This page did not load", reason);
                page.action.push_str(&later);
                page.render()
            }
        }))
    }

    /// Show the saved copy at once. Then load what changed, and say under the page how that went.
    async fn open_saved(
        &self,
        local: &mut TcpStream,
        head: String,
        saved: &SavedPages,
        url: &Url,
        (info, pieces): (SavedPage, Vec<StoredPiece>),
        browser: &Browser,
    ) -> Result<()> {
        let sent = send_stored(local, head, &pieces, &saved_bar(url, &info)).await;
        let Some(route) = self.route.as_ref().filter(|_| info.age() >= FRESH_FOR) else {
            return sent;
        };
        // Goes on if the reader has left, so that the next visit finds the new copy.
        let text = match refresh(route, saved, relay_address(url), info.kind, browser, pieces).await
        {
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
fn ask_to_save(typed: &str, is_sealed: bool) -> String {
    FormPage {
        status: "200 OK",
        title: "Save this page for the flight?",
        message: "It will open at once, even without Wi-Fi. This device keeps the copy.",
        typed,
        can_save: true,
        is_sealed,
        ..FormPage::default()
    }
    .render()
}

/// Returns how many saved pages are now up to date, and how many there are.
async fn update_all(
    route: &ExpressRoute,
    saved: &SavedPages,
    browser: &Browser,
) -> Result<(usize, usize)> {
    let pages = on_disk(saved, |s| s.list()).await??;
    let all = pages.len();
    let slots = Arc::new(Semaphore::new(PARALLEL_UPDATES));
    let mut updates = JoinSet::new();
    for page in pages {
        let (route, saved, slots) = (route.clone(), saved.clone(), slots.clone());
        let browser = browser.clone();
        updates.spawn(async move {
            let _slot = slots.acquire().await;
            save_page(&route, &saved, &page.url, page.kind, &browser).await
        });
    }
    let results = updates.join_all().await;
    Ok((results.iter().filter(|r| r.is_ok()).count(), all))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_search_keeps_every_character() {
        assert!(search_button("cats & \"dogs\"").contains("?q=cats+%26+%22dogs%22\""));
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
