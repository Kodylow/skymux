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
mod ahead;
mod ask;
mod find;
mod form_page;
mod links;
mod pack_page;
mod page;
mod pictures;
mod receive;
mod recent;
mod save;
mod sealed;
mod send;
mod watch;

use crate::pack_list::{pack_status, public_site, remove_packed, remove_page, Browser, PackList};
use crate::questions::Questions;
use crate::saved::{PageKind, SavedPage, SavedPages, StoredPiece};
use address::{read_address, relay_address, Address};
pub(crate) use ahead::NextPages;
use ahead::{OnText, Reader, Turn};
use anyhow::Result;
use ask::QuestionPages;
use form_page::{
    ask_to_save, describe_received, find_field, open_button, receive_section, saved_list,
    search_button, FormPage,
};
pub(crate) use links::{story_links, take_turns};
use pack_page::{later_list, pack_section, read_choices, saved_choices};
use page::{live_bar, local_link, notice, page_head, post_button, saved_bar, send_stored};
use page::{redirect, unchecked_head, KnownPieces, Output, PageWriter};
pub(crate) use pictures::Pictures;
pub(crate) use receive::ExpressRoute;
use receive::{receive_page, serve_picture};
pub(crate) use recent::RecentPages;
pub use save::{is_page_saved, SaveError};
use save::{on_disk, refresh, update_all};
pub(crate) use save::{read_page_address, save_page};
use send::{file_in_form, MAX_FILE_BYTES};
pub use send::{receive_pages, send_pages, ReceivedPages};
use skymux_proto::express::{ExpressReply, MAX_KNOWN_PIECES};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, Notify};
use url::Url;
use watch::Videos;

/// Time without anything new before a page that the reader waits for is given up.
const GIVE_UP: Duration = Duration::from_secs(90);
/// A saved page that was current this recently is not checked again when it opens.
const FRESH_FOR: Duration = Duration::from_secs(5 * 60);
/// Longest form that the local pages send: one address.
const MAX_FORM_BYTES: usize = 16 * 1024;
/// How long a page from another device waits for a connection to check it over.
const CONNECT_FOR_CHECK: Duration = Duration::from_secs(3);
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
        "/",
        "/page",
        "/find",
        "/save",
        "/remove",
        "/update",
        "/later",
        "/forget",
        "/pack",
        "/unpack",
        "/picture",
        "/send",
        "/receive",
        "/unchecked",
        "/watch",
        "/video",
        "/ask",
        "/unask",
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

fn browser(headers: &[String]) -> Browser {
    Browser {
        user_agent: header(headers, "user-agent").to_string(),
        accept_language: header(headers, "accept-language").to_string(),
    }
}

fn full_page_button(url: &Url) -> String {
    open_button(url.as_str(), "Open the full page")
}

/// What answers requests for the local proxy's own address.
#[derive(Clone, Default)]
pub(crate) struct LocalPages {
    /// The way to the relay, if SkyMux is using one.
    pub(crate) route: Option<ExpressRoute>,
    pub(crate) saved: Option<SavedPages>,
    /// Kept where the saved pages are.
    pub(crate) questions: Option<Questions>,
    pub(crate) recent: RecentPages,
    pub(crate) next: NextPages,
    pub(crate) pictures: Arc<Pictures>,
    pub(crate) videos: Arc<Videos>,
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

fn find_url(form: &[u8]) -> String {
    find_field(form, "url").unwrap_or_default()
}

/// Read a form of up to `max` bytes that one of the proxy's own pages sent. `None` when it came from
/// anywhere else: other sites may link to these pages, but not press their buttons.
async fn read_form(
    local: &mut TcpStream,
    request: &LocalRequest<'_>,
    max: usize,
) -> Result<Option<Vec<u8>>> {
    let host = header(request.headers, "host");
    let origin = header(request.headers, "origin");
    let len = header(request.headers, "content-length").parse::<usize>();
    let len = len.ok().filter(|len| *len <= max);
    let (Some(len), true) = (len, origin.strip_prefix("http://") == Some(host)) else {
        return Ok(None);
    };
    let mut form = request.early.clone();
    form.truncate(len);
    // Memory for what has arrived, not for what was announced.
    let mut rest = local.take((len - form.len()) as u64);
    tokio::time::timeout(FORM_TIMEOUT, rest.read_to_end(&mut form)).await??;
    Ok((form.len() == len).then_some(form))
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
        if path == "/picture" {
            if let (true, Some(route)) = (matches!(dest, "" | "image"), &self.route) {
                if serve_picture(&self.pictures, &mut local, route, query).await? {
                    return Ok(());
                }
            }
            return Ok(local.write_all(FORBIDDEN.as_bytes()).await?);
        }
        if path == "/video" {
            let (route, videos) = (self.route.as_ref(), &self.videos);
            if !videos.serve(&mut local, route, dest, query).await? {
                local.write_all(FORBIDDEN.as_bytes()).await?;
            }
            return Ok(());
        }
        let answer = if !matches!(dest, "" | "document") {
            None
        } else if matches!(path, "/ask" | "/unask") {
            let pages = self.questions.as_ref().map(|questions| QuestionPages {
                questions,
                has_relay: self.route.is_some(),
                is_sealed: self.is_sealed(),
            });
            match pages {
                None => None,
                Some(pages) if request.method == "GET" => pages.show(path, query).await?,
                Some(pages) => match read_form(&mut local, &request, MAX_FORM_BYTES).await? {
                    Some(form) => pages.change(path, &form).await?,
                    None => None,
                },
            }
        } else if request.method == "GET" {
            let typed = find_url(query.as_bytes());
            match path {
                "/page" if !typed.is_empty() => {
                    let opened = self.open(&mut local, &typed, request.headers).await?;
                    let Some(answer) = opened else { return Ok(()) };
                    Some(answer)
                }
                "/watch" => {
                    let host = header(request.headers, "host");
                    let (has_relay, browser) = (self.route.is_some(), browser(request.headers));
                    self.videos.open(has_relay, &typed, host, browser)?
                }
                "/find" => find::go_to_answer(query),
                "/save" if !typed.is_empty() && self.saved.is_some() => {
                    Some(ask_to_save(&typed, self.is_sealed()))
                }
                "/" | "/page" => Some(self.home("SkyMux Express", HOME_MESSAGE).await),
                _ => None,
            }
        } else {
            let is_listed = self.saved.as_ref().is_some_and(SavedPages::is_listed);
            let max = if path == "/receive" && is_listed {
                // The file, and what the browser puts around it.
                MAX_FILE_BYTES + MAX_FORM_BYTES
            } else {
                MAX_FORM_BYTES
            };
            match (read_form(&mut local, &request, max).await?, &self.saved) {
                (Some(form), Some(saved)) if path == "/send" && saved.is_listed() => {
                    self.send(&mut local, saved, find_url(&form)).await?
                }
                (Some(form), Some(saved)) if path == "/unchecked" => {
                    self.open_unchecked(&mut local, saved, &find_url(&form))
                        .await?;
                    return Ok(());
                }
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
        Ok(saved_list(&pages) + &later_list(&status.later) + &pack + &receive_section())
    }

    /// Hand the browser a file with the page at `url`, or with all of them. Returns what to send
    /// instead, if anything.
    async fn send(
        &self,
        local: &mut TcpStream,
        saved: &SavedPages,
        url: String,
    ) -> Result<Option<String>> {
        let one = !url.is_empty();
        let file = on_disk(saved, move |s| {
            let mut file = Vec::new();
            send_pages(s, one.then_some(&*url), &mut file).map(|()| file)
        })
        .await?;
        let file = match file {
            Ok(file) => file,
            Err(e) => return Ok(Some(self.home("Nothing to send", &e.to_string()).await)),
        };
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.skymux.pages\r\n\
             Content-Disposition: attachment; filename=\"Saved pages.skymuxpages\"\r\n\
             Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            file.len()
        );
        local.write_all(head.as_bytes()).await?;
        local.write_all(&file).await?;
        Ok(Some(String::new()))
    }

    /// Show a copy from another device to a reader who knows that nobody has checked it.
    async fn open_unchecked(
        &self,
        local: &mut TcpStream,
        saved: &SavedPages,
        typed: &str,
    ) -> Result<()> {
        let Address::Express(url) = read_address(typed) else {
            return Ok(local.write_all(FORBIDDEN.as_bytes()).await?);
        };
        let key = relay_address(&url);
        let Some((info, pieces)) = on_disk(saved, move |s| s.load(&key)).await? else {
            return Ok(local.write_all(FORBIDDEN.as_bytes()).await?);
        };
        // First, because the sender chose the bar's place in the page.
        let bar = saved_bar(&url, &info);
        let head = format!("{}<!doctype html>{bar}", unchecked_head());
        send_stored(local, head, &pieces, "").await
    }

    /// Have the relay load a page that came from another device, and keep what it says. Returns
    /// what to show instead of the page when that fails, never the copy itself: its sender could
    /// have changed anything in it, a warning included.
    async fn check(
        &self,
        saved: &SavedPages,
        url: &Url,
        info: &SavedPage,
        pieces: Vec<StoredPiece>,
        browser: &Browser,
    ) -> Result<(), String> {
        let connected = async {
            let route = self.route.as_ref()?;
            let connected = tokio::time::timeout(CONNECT_FOR_CHECK, route.connected());
            connected.await.ok().map(|()| route)
        };
        let reason = match connected.await {
            None => "There is no connection to the SkyMux server to check it with.".to_string(),
            Some(route) => {
                let address = relay_address(url);
                match refresh(route, saved, address, info.kind, browser, pieces).await {
                    Ok(_) => return Ok(()),
                    // The site has no such page, whatever the sender says.
                    Err(SaveError::NoSimpleVersion) => return Err(redirect(url)),
                    Err(e) => e.to_string(),
                }
            }
        };
        let message = format!("Whoever sent it could have changed it. {reason}");
        let action = post_button(
            "/unchecked",
            url.as_str(),
            "Open it anyway",
            "Open the unchecked page",
        );
        Err(FormPage {
            status: "200 OK",
            title: "This page came from another device",
            message: &message,
            typed: url.as_str(),
            action,
            is_sealed: self.is_sealed(),
            ..FormPage::default()
        }
        .render())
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
                self.next.clear();
                self.home("Choices saved", saved_choices(choices)).await
            }
            ("/receive", _) if saved.is_listed() => {
                let Some(file) = file_in_form(form).map(<[u8]>::to_vec) else {
                    return Ok(None);
                };
                match on_disk(saved, move |s| receive_pages(s, &file[..])).await? {
                    Ok(received) => {
                        self.home("Pages from another device", &describe_received(received))
                            .await
                    }
                    Err(e) => self.home("Pages not added", &format!("{e}.")).await,
                }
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
        let turn = self.next.turn();
        if let Some(saved) = &self.saved {
            if let Err(e) = self.note_visit(saved, &url, &browser).await {
                tracing::debug!(error = %e, "a visit was not counted");
            }
            let key = relay_address(&url);
            let mut copy = on_disk(saved, move |s| s.load(&key)).await?;
            if let Some((info, pieces)) = copy.take_if(|(info, _)| info.is_unchecked) {
                if let Err(answer) = self.check(saved, &url, &info, pieces, &browser).await {
                    return Ok(Some(answer));
                }
                let key = relay_address(&url);
                copy = on_disk(saved, move |s| s.load(&key)).await?;
            }
            if let Some(copy) = copy {
                let head = page_head(header(headers, "host"));
                let (text, on_text) = oneshot::channel();
                // Fails only without the task that waits for it.
                let _ = text.send(copy.1.clone());
                self.load_next(turn, &url, &browser, on_text);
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
        let address = relay_address(&url);
        let head = page_head(header(headers, "host"));
        let early = self.next.get(&address, &browser);
        let (text, on_text) = oneshot::channel();
        self.load_next(turn, &url, &browser, on_text);
        // A sealed server's own operator sees sizes, which would show who has been on a site before.
        let recent = (!route.is_sealed()).then_some(&self.recent);
        let site = url.host_str().unwrap_or("");
        let mut had: Vec<_> = early
            .iter()
            .flat_map(|page| page.iter().flatten().map(|piece| piece[..].into()))
            .collect();
        had.extend(recent.map_or(Vec::new(), |recent| recent.of(site)));
        had.truncate(MAX_KNOWN_PIECES);
        let known = KnownPieces::of(&had);
        let output = Output::Browser {
            local,
            head,
            bar,
            pictures: &self.pictures,
            seen: Vec::new(),
            early,
            text: Some(text),
        };
        let mut page = PageWriter::new(output, known)?;
        let received = receive_page(&mut page, route, &address, &browser, GIVE_UP).await;
        if matches!(received, Ok(None)) {
            page.tell_text();
        }
        if let Some(recent) = recent {
            recent.add(site, page.into_seen());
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

    /// Load what the reader may open next, if they chose that.
    fn load_next(&self, turn: Turn, url: &Url, browser: &Browser, on_text: OnText) {
        let key = self.pictures.key();
        if let (Some(route), Some(saved), Some(picture_key)) = (&self.route, &self.saved, key) {
            let reader = Reader {
                route: route.clone(),
                saved: saved.clone(),
                recent: self.recent.clone(),
                browser: browser.clone(),
                picture_key,
            };
            self.next
                .load_after(turn, reader, relay_address(url), on_text);
        }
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
