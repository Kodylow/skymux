//! Pictures of the pages opened lately. The browser asks for each one as it comes near the screen,
//! so those go first. The rest of a page's pictures follow while nothing else is wanted.
//!
//! They stay in this device's memory, never on its disk, and are gone when SkyMux stops.

use super::receive::{receive_picture, ExpressRoute};
use crate::pack_list::Browser;
use ring::rand::{SecureRandom, SystemRandom};
use skymux_proto::express::{read_picture_address, PICTURE_PATH};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::OnceCell;

const MAX_BYTES: usize = 24 * 1024 * 1024;
const REMEMBER_FOR: Duration = Duration::from_secs(60 * 60);
/// Quiet before pictures that nobody asked for are loaded.
const QUIET: Duration = Duration::from_millis(1500);
const QUIET_CHECK: Duration = Duration::from_millis(100);

type Picture = (String, Vec<u8>);
/// Filled once, however many ask for it meanwhile.
type Place = Arc<OnceCell<Option<Picture>>>;

#[derive(Default)]
struct Shelf {
    places: HashMap<String, Place>,
    /// The oldest first.
    order: VecDeque<(String, Instant)>,
}

pub(crate) struct Pictures {
    /// Changes with every start of SkyMux. `None` if the device has no random numbers.
    key: Option<[u8; 16]>,
    shelf: Mutex<Shelf>,
    wanted: AtomicUsize,
    last_wanted: Mutex<Instant>,
    /// Counts pages, so that a new one ends the quiet work for the one before.
    page: AtomicU64,
}

impl Default for Pictures {
    fn default() -> Self {
        let mut key = [0; 16];
        let filled = SystemRandom::new().fill(&mut key);
        Self {
            key: filled.is_ok().then_some(key),
            shelf: Mutex::default(),
            wanted: AtomicUsize::new(0),
            last_wanted: Mutex::new(Instant::now()),
            page: AtomicU64::new(0),
        }
    }
}

/// Counts a picture as wanted until it has arrived or the browser has given up on it.
struct Wanted<'a>(&'a Pictures);

impl Drop for Wanted<'_> {
    fn drop(&mut self) {
        self.0.wanted.fetch_sub(1, Ordering::Relaxed);
        self.0.touch();
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pictures {
    pub(super) fn key(&self) -> Option<[u8; 16]> {
        self.key
    }

    fn touch(&self) {
        *locked(&self.last_wanted) = Instant::now();
    }

    fn place(&self, url: &str) -> Place {
        let mut shelf = locked(&self.shelf);
        let shelf = &mut *shelf;
        let size = |place: &Place| {
            place
                .get()
                .and_then(Option::as_ref)
                .map_or(0, |p| p.1.len())
        };
        let mut bytes: usize = shelf.places.values().map(size).sum();
        while let Some((oldest, at)) = shelf.order.front() {
            if bytes <= MAX_BYTES && at.elapsed() < REMEMBER_FOR {
                break;
            }
            bytes -= shelf.places.remove(oldest).as_ref().map_or(0, size);
            shelf.order.pop_front();
        }
        if let Some(place) = shelf.places.get(url) {
            // One that did not load may load now.
            if !matches!(place.get(), Some(None)) {
                return place.clone();
            }
        } else {
            shelf.order.push_back((url.to_string(), Instant::now()));
        }
        let place = Place::default();
        shelf.places.insert(url.to_string(), place.clone());
        place
    }

    /// Answer the browser's request for the picture that `query` names.
    pub(super) async fn serve(
        &self,
        local: &mut TcpStream,
        route: &ExpressRoute,
        query: &str,
        reader: &Browser,
    ) -> anyhow::Result<bool> {
        let url = self.key.and_then(|key| read_picture_address(&key, query));
        let Some(url) = url else { return Ok(false) };
        self.wanted.fetch_add(1, Ordering::Relaxed);
        let _wanted = Wanted(self);
        self.touch();
        let place = self.place(&url);
        let picture = place.get_or_init(|| receive_picture(route, &url, reader, false));
        let Some((kind, body)) = picture.await else {
            return Ok(false);
        };
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nCache-Control: no-store\r\n\
             Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; sandbox\r\n\
             X-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        local.write_all(head.as_bytes()).await?;
        local.write_all(body).await?;
        Ok(true)
    }

    /// A page starts loading. Returns its number.
    pub(super) fn new_page(&self) -> u64 {
        self.touch();
        self.page.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn is_quiet(&self) -> bool {
        self.wanted.load(Ordering::Relaxed) == 0 && locked(&self.last_wanted).elapsed() >= QUIET
    }

    /// Load the pictures in `html` that nobody has asked for yet, one at a time and only while
    /// nothing else is wanted. A tunnel or a slow minute then finds them already here.
    pub(super) async fn load_rest(
        &self,
        page: u64,
        html: Vec<Vec<u8>>,
        route: ExpressRoute,
        reader: Browser,
    ) {
        let Some(key) = self.key else { return };
        self.touch();
        for url in addresses(&key, &html.concat()) {
            while !self.is_quiet() {
                if self.page.load(Ordering::Relaxed) != page {
                    return;
                }
                tokio::time::sleep(QUIET_CHECK).await;
            }
            if self.page.load(Ordering::Relaxed) != page {
                return;
            }
            let place = self.place(&url);
            place
                .get_or_init(|| receive_picture(&route, &url, &reader, true))
                .await;
        }
    }
}

/// The web addresses of the pictures in a page, in order.
fn addresses(key: &[u8; 16], html: &[u8]) -> Vec<String> {
    let html = String::from_utf8_lossy(html);
    let start = format!("{PICTURE_PATH}?");
    let mut seen = HashSet::new();
    let found = html.split(&*start).skip(1).filter_map(|rest| {
        let end = rest.find(['"', '\'', ')', ' ', '>'])?;
        read_picture_address(key, &rest[..end])
    });
    found.filter(|url| seen.insert(url.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use skymux_proto::express::picture_address;

    #[test]
    fn only_addresses_made_with_the_key_are_read() {
        let (key, other) = ([1; 16], [2; 16]);
        let url = "https://a.example/i.jpg?a=1&b=\"2\"";
        let ours = picture_address(&key, url);
        let html = format!(
            "<img src=\"{ours}\"><img src=\"{ours}\"><img src=\"{}\"><p>/picture?x",
            picture_address(&other, url)
        );
        assert_eq!(addresses(&key, html.as_bytes()), [url]);
    }
}
