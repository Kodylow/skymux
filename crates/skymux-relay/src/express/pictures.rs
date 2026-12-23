//! Sends a page's pictures after its text. Waiting for the browser to ask would cost a trip over the
//! satellite, so the relay starts with its best guess. What the browser asks for goes first.

use super::build::Compressor;
use super::cpu::on_cpu;
use super::html::Slot;
use super::images;
use super::loader::Loader;
use super::pieces::Known;
use super::sink::PageSink;
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use skymux_proto::express::{picture_piece, piece_id};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use url::Url;

const PARALLEL_FETCHES: usize = 8;
/// Pictures held ready for the link. They can still change places.
const MAX_READY: usize = 12;

/// A picture's type, a line break and the picture, or nothing if it did not load.
pub(super) async fn load(loader: Loader, url: Url) -> Vec<u8> {
    let load = async {
        let resp = loader.load_part(url, usize::MAX).await?;
        on_cpu(move || {
            let content_type = resp.header("content-type").to_ascii_lowercase();
            Some(images::shrink(&content_type, resp.body)?.full.into_answer())
        })
        .await?
    };
    load.await.unwrap_or_default()
}

/// When a picture goes. The smallest goes first.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Turn {
    Asked(usize),
    /// By the site's hint, then by its place in the page.
    Guess(u8, usize),
    Hidden(usize),
}

/// The turn of the picture at place `i` in the page. The browser asks in the order of the page, and
/// not for what is hidden, such as a closed menu. So one that it passed over is probably hidden.
fn turn(i: usize, is_asked: bool, last_asked: Option<usize>, hint: u8) -> Turn {
    match last_asked {
        _ if is_asked => Turn::Asked(i),
        Some(last) if i < last => Turn::Hidden(i),
        _ => Turn::Guess(hint, i),
    }
}

/// The pictures of a page whose text has been sent.
pub(super) struct PictureQueue {
    pub(super) slots: Vec<Slot>,
    pub(super) key: [u8; 16],
    pub(super) loader: Loader,
    pub(super) known: Arc<Known>,
    pub(super) out: Compressor,
}

impl PictureQueue {
    pub(super) async fn send(mut self, sink: &PageSink) {
        let hints: Vec<u8> = self.slots.iter().map(|slot| slot.hint).collect();
        let urls: Vec<String> = self.slots.iter().map(|slot| slot.url.to_string()).collect();
        let slots = std::mem::take(&mut self.slots);
        let mut waiting: Vec<_> = slots.into_iter().map(|slot| slot.url).enumerate().collect();
        let mut loading = FuturesUnordered::new();
        let mut ready: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
        let mut news = sink.asked.subscribe();
        let mut sent = HashSet::new();
        loop {
            let asked: HashSet<String> = news.borrow_and_update().clone();
            let last_asked = urls.iter().rposition(|url| asked.contains(url));
            let turn = |i: usize| turn(i, asked.contains(&urls[i]), last_asked, hints[i]);
            while loading.len() < PARALLEL_FETCHES {
                let next = (0..waiting.len()).min_by_key(|at| turn(waiting[*at].0));
                let is_wanted = |at: &usize| {
                    ready.len() < MAX_READY || matches!(turn(waiting[*at].0), Turn::Asked(_))
                };
                let Some(next) = next.filter(is_wanted) else {
                    break;
                };
                let (i, url) = waiting.swap_remove(next);
                let loader = self.loader.clone();
                loading.push(async move { (i, load(loader, url).await) });
            }
            if loading.is_empty() && ready.is_empty() {
                break;
            }
            tokio::select! {
                Some((i, picture)) = loading.next(), if !loading.is_empty() => {
                    ready.insert(i, picture);
                }
                () = sink.drained(), if !ready.is_empty() => {
                    let next = ready.keys().copied().min_by_key(|i| turn(*i));
                    let Some((i, picture)) = next.and_then(|i| Some((i, ready.remove(&i)?))) else {
                        break;
                    };
                    let name = piece_id(&self.key, urls[i].as_bytes());
                    let mut piece = Vec::new();
                    self.known.write(&picture_piece(name, &picture), &mut piece);
                    match self.out.add(&piece) {
                        Ok(bytes) if sink.has_room(bytes.len()) => {
                            sink.push(bytes);
                            sent.insert(urls[i].clone());
                        }
                        // Full. The browser can still ask for the others one by one.
                        _ => {
                            *sink.pictures() = sent;
                            return;
                        }
                    }
                }
                _ = news.changed() => {}
            }
        }
        if let Ok(end) = self.out.finish() {
            sink.push(end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_browser_asks_for_goes_first_and_what_it_skips_last() {
        let order = |asked: &[usize]| {
            // The site marks its main picture, which comes after a menu.
            let hint = |i| u8::from(i != 3);
            let last = asked.iter().copied().max();
            let mut order: Vec<usize> = (0..6).collect();
            order.sort_by_key(|i| turn(*i, asked.contains(i), last, hint(*i)));
            order
        };
        assert_eq!(order(&[]), [3, 0, 1, 2, 4, 5]);
        assert_eq!(order(&[2, 4]), [2, 4, 5, 0, 1, 3]);
    }
}
