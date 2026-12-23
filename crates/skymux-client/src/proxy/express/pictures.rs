//! Pictures of the pages opened lately. The relay sends a page's pictures right after its text, and
//! the browser asks for each one as it comes near the screen. A picture that is not here yet when
//! the browser asks moves to the front.
//!
//! They stay in this device's memory, never on its disk, and are gone when SkyMux stops.

use super::receive::{ask_for_picture, ExpressRoute, Picture};
use crate::pack_list::Browser;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_proto::express::read_picture_address;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::watch;

const MAX_BYTES: usize = 24 * 1024 * 1024;
const REMEMBER_FOR: Duration = Duration::from_secs(60 * 60);

/// Holds one picture once it has arrived.
type Place = Arc<watch::Sender<Option<Arc<Picture>>>>;
type PageId = [u8; 16];

#[derive(Default)]
struct Shelf {
    places: HashMap<u64, Place>,
    /// The oldest first.
    order: VecDeque<(u64, Instant)>,
}

pub(crate) struct Pictures {
    /// Changes with every start of SkyMux. `None` if the device has no random numbers.
    key: Option<[u8; 16]>,
    shelf: Mutex<Shelf>,
    /// The page whose pictures are on their way.
    arriving: watch::Sender<Option<PageId>>,
}

impl Default for Pictures {
    fn default() -> Self {
        let mut key = [0; 16];
        let filled = SystemRandom::new().fill(&mut key);
        Self {
            key: filled.is_ok().then_some(key),
            shelf: Mutex::default(),
            arriving: watch::Sender::default(),
        }
    }
}

fn size(place: &Place) -> usize {
    place.borrow().as_ref().map_or(0, |p| p.body.len())
}

impl Pictures {
    pub(super) fn key(&self) -> Option<[u8; 16]> {
        self.key
    }

    fn place(&self, name: u64) -> Place {
        let mut shelf = self.shelf.lock().unwrap_or_else(PoisonError::into_inner);
        let shelf = &mut *shelf;
        let mut bytes: usize = shelf.places.values().map(size).sum();
        while let Some((oldest, at)) = shelf.order.front() {
            if bytes <= MAX_BYTES && at.elapsed() < REMEMBER_FOR {
                break;
            }
            bytes -= shelf.places.remove(oldest).as_ref().map_or(0, size);
            shelf.order.pop_front();
        }
        let place = shelf.places.entry(name).or_insert_with(|| {
            shelf.order.push_back((name, Instant::now()));
            Place::default()
        });
        place.clone()
    }

    /// Keep a picture that came with a page.
    pub(super) fn add(&self, name: u64, picture: Picture) {
        self.place(name).send_replace(Some(picture.into()));
    }

    /// The pictures of this page are next. Those of an earlier page stop coming.
    pub(super) fn expect(&self, page: PageId) -> Arriving<'_> {
        self.arriving.send_replace(Some(page));
        Arriving(self, page)
    }

    /// Answer the browser's request for the picture that `query` names.
    pub(super) async fn serve(
        &self,
        local: &mut TcpStream,
        route: &ExpressRoute,
        query: &str,
        browser: &Browser,
    ) -> anyhow::Result<bool> {
        let named = self.key.and_then(|key| read_picture_address(&key, query));
        let Some((name, url)) = named else {
            return Ok(false);
        };
        let place = self.place(name);
        let mut news = place.subscribe();
        // One that did not load may load now.
        let is_here = |p: &Option<Arc<Picture>>| p.as_ref().is_some_and(|p| !p.body.is_empty());
        let here = Some(news.borrow_and_update().clone()).filter(is_here);
        let picture = if let Some(picture) = here {
            picture
        } else {
            tokio::select! {
                biased;
                _ = news.changed() => news.borrow().clone(),
                picture = self.fetch(route, &url, browser) => {
                    if let Some(picture) = &picture {
                        place.send_replace(Some(picture.clone()));
                    }
                    picture
                }
            }
        };
        let Some(picture) = picture.filter(|p| !p.body.is_empty()) else {
            return Ok(false);
        };
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nCache-Control: no-store\r\n\
             Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; sandbox\r\n\
             X-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            picture.kind,
            picture.body.len()
        );
        local.write_all(head.as_bytes()).await?;
        local.write_all(&picture.body).await?;
        Ok(true)
    }

    /// Ask the relay for a picture. If it comes with its page, wait for as long as that lasts.
    async fn fetch(
        &self,
        route: &ExpressRoute,
        url: &str,
        browser: &Browser,
    ) -> Option<Arc<Picture>> {
        let mut arriving = self.arriving.subscribe();
        loop {
            let page = *arriving.borrow_and_update();
            match ask_for_picture(route, page, url, browser).await {
                Some(picture) => return Some(picture.into()),
                None if page.is_none() => return None,
                // The page brings it, unless it ends first.
                None => arriving.wait_for(|now| *now != page).await.ok()?,
            };
        }
    }
}

/// Lasts while the pictures of a page are on their way.
pub(super) struct Arriving<'a>(&'a Pictures, PageId);

impl Arriving<'_> {
    /// Returns once the reader has gone on to another page.
    pub(super) async fn is_over(&self) {
        let mut arriving = self.0.arriving.subscribe();
        // Fails only without a sender, which is here.
        let _ = arriving.wait_for(|now| *now != Some(self.1)).await;
    }
}

impl Drop for Arriving<'_> {
    fn drop(&mut self) {
        self.0.arriving.send_if_modified(|now| {
            let is_ours = *now == Some(self.1);
            if is_ours {
                *now = None;
            }
            is_ours
        });
    }
}
