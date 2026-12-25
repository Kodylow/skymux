//! Plays a video of an Express page. The relay makes a small copy while it plays, and the browser
//! shows it on a page of this proxy's own.
//!
//! The browser gets the video from `/video?` and a ticket that only the player page holds. So no
//! website can have a video loaded without the reader seeing it.

use super::form_page::{open_button, FormPage};
use super::page::{escape, LINK};
use super::receive::ExpressRoute;
use crate::pack_list::Browser;
use anyhow::{bail, Result};
use bytes::Buf;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_core::StreamEvent;
use skymux_proto::express::{ExpressRequest, VIDEO};
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use url::Url;

/// Player pages that can still start their video.
const MAX_TICKETS: usize = 16;
/// The relay gives up sooner by itself.
const STALL_TIME: Duration = Duration::from_secs(60);

struct Ticket {
    id: String,
    url: String,
    browser: Browser,
}

/// The videos that a player page is open for, the oldest first.
#[derive(Default)]
pub(crate) struct Videos(Mutex<VecDeque<Ticket>>);

impl Videos {
    fn add(&self, url: &Url, browser: Browser) -> Result<String> {
        let mut id = [0; 16];
        if SystemRandom::new().fill(&mut id).is_err() {
            bail!("no random numbers available");
        }
        let id = format!("{:032x}", u128::from_ne_bytes(id));
        let mut tickets = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        tickets.truncate(MAX_TICKETS - 1);
        tickets.push_front(Ticket {
            id: id.clone(),
            url: url.to_string(),
            browser,
        });
        Ok(id)
    }

    fn find(&self, id: &str) -> Option<(String, Browser)> {
        let tickets = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let ticket = tickets.iter().find(|ticket| ticket.id == id)?;
        Some((ticket.url.clone(), ticket.browser.clone()))
    }

    /// The page that plays the video at `address`, or `None` if that is no web address. The relay
    /// put this link on an Express page, so it knows the address already, and nothing in it needs to
    /// be kept from the relay.
    pub(super) fn open(
        &self,
        has_relay: bool,
        address: &str,
        host: &str,
        browser: Browser,
    ) -> Result<Option<String>> {
        let url = Url::parse(address).ok();
        let Some(url) = url.filter(|url| matches!(url.scheme(), "http" | "https")) else {
            return Ok(None);
        };
        if has_relay {
            return self.player(host, &url, browser).map(Some);
        }
        let page = FormPage {
            status: "502 Bad Gateway",
            title: "This video needs a SkyMux server",
            message: "SkyMux is running without one. The original video still works.",
            action: open_button(url.as_str(), "Open the original video"),
            ..FormPage::default()
        };
        Ok(Some(page.render()))
    }

    /// The page that plays the video at `url`. `host` is the proxy's own address as the browser
    /// knows it.
    fn player(&self, host: &str, url: &Url, browser: Browser) -> Result<String> {
        let ticket = self.add(url, browser)?;
        let full = escape(url.as_str());
        let body = format!(
            "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width\"><title>Video</title>\
             <style>body{{margin:0;background:#102742}}video{{display:block;width:100%;\
             max-width:960px;max-height:80vh;margin:auto;background:#000}}\
             p{{margin:0;padding:12px 16px;font:15px/1.4 system-ui;background:#f0e8d6;\
             color:#102742}}</style>\
             <p>Small copy for slow Wi-Fi. Small text and fine detail can be wrong or missing. \
             If it doesn't start, the server can't play it. \
             <a {LINK} href=\"{full}\">Open the original video</a></p>\
             <video controls autoplay playsinline src=\"/video?{ticket}\"></video></html>"
        );
        Ok(format!(
            "HTTP/1.1 200 OK\r\nCache-Control: no-store\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             Content-Security-Policy: default-src 'none'; media-src http://{host}/video; \
             style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; \
             frame-ancestors 'none'\r\n\
             Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ))
    }

    /// Send the browser the video that `id` names, if a player of ours asks for it. Returns false if
    /// there is none to send.
    pub(super) async fn serve(
        &self,
        local: &mut TcpStream,
        route: Option<&ExpressRoute>,
        dest: &str,
        id: &str,
    ) -> Result<bool> {
        let found = self.find(id).filter(|_| matches!(dest, "" | "video"));
        let (Some((url, browser)), Some(route)) = (found, route) else {
            return Ok(false);
        };
        let request = ExpressRequest {
            page_id: [0; 16],
            offset: 0,
            url,
            user_agent: browser.user_agent,
            accept_language: browser.accept_language,
            is_for_later: false,
            ahead: Vec::new(),
            known: Vec::new(),
            picture_key: None,
            wanted_picture: None,
            plays_video: true,
        };
        let Some(mut stream) = route.play(&request).await? else {
            return Ok(false);
        };
        let mut started = false;
        // The relay sends only what has been read here, so a paused video waits there too.
        loop {
            let event = tokio::time::timeout(STALL_TIME, stream.recv()).await?;
            let Some(StreamEvent::Data(mut chunk)) = event else {
                return Ok(started);
            };
            if !started && !chunk.is_empty() {
                if chunk.get_u8() != VIDEO {
                    return Ok(false);
                }
                started = true;
                let head = "HTTP/1.1 200 OK\r\nContent-Type: video/webm\r\n\
                    Accept-Ranges: none\r\nCache-Control: no-store\r\n\
                    Content-Security-Policy: default-src 'none'; sandbox\r\n\
                    X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n";
                local.write_all(head.as_bytes()).await?;
            }
            local.write_all(&chunk).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_player_page_cannot_be_broken_out_of_and_old_ones_are_forgotten() {
        let videos = Videos::default();
        let url = Url::parse("https://a.example/v.mp4?x=\"><script>").unwrap();
        let page = videos.player("127.0.0.1:8080", &url, Browser::default());
        let page = page.unwrap();
        assert!(!page.contains("<script"), "{page}");
        let ticket = |page: &str| {
            let after = page.split_once("src=\"/video?").unwrap().1;
            after.split_once('"').unwrap().0.to_string()
        };
        let first = ticket(&page);
        assert_eq!(videos.find(&first).unwrap().0, url.as_str());
        assert!(videos.find("").is_none());
        for _ in 0..MAX_TICKETS {
            videos.add(&url, Browser::default()).unwrap();
        }
        assert!(videos.find(&first).is_none());
    }
}
