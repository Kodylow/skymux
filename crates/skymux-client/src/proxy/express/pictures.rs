//! Pictures of the pages opened lately. The relay sends a page's pictures right after its text, and
//! the browser asks for each one as it comes near the screen. A picture that is not here yet when
//! the browser asks moves to the front.
//!
//! They stay in this device's memory, never on its disk, and are gone when SkyMux stops.

use ring::rand::{SecureRandom, SystemRandom};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;

const MAX_BYTES: usize = 24 * 1024 * 1024;
const REMEMBER_FOR: Duration = Duration::from_secs(60 * 60);

/// A picture as the browser gets it. Without a body if it could not be loaded.
#[derive(Default)]
pub(super) struct Picture {
    pub(super) kind: String,
    pub(super) body: Vec<u8>,
}

impl Picture {
    /// Reads a type, a line break and a picture.
    pub(super) fn read(answer: &[u8]) -> Self {
        let read = || {
            let end = answer.iter().position(|b| *b == b'\n')?;
            let kind = std::str::from_utf8(&answer[..end]).ok()?;
            let is_plain = |c: char| c.is_ascii_alphanumeric() || "/+-.".contains(c);
            let fits = kind.starts_with("image/") && kind.chars().all(is_plain);
            fits.then(|| Self {
                kind: kind.to_string(),
                body: answer[end + 1..].to_vec(),
            })
        };
        read().unwrap_or_default()
    }
}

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
    pub(super) arriving: watch::Sender<Option<PageId>>,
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

    pub(super) fn place(&self, name: u64) -> Place {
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
