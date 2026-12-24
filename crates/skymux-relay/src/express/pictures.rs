//! Sends a page's pictures after its text. Waiting for the browser to ask would cost a trip over the
//! satellite, so the relay starts with its best guess. What the browser asks for goes first.

use super::html::Slot;
use super::images;
use super::loader::Loader;
use super::pieces::{Compressor, Known};
use super::sink::PageSink;
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use skymux_proto::express::{picture_name, picture_piece};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use url::Url;

const PARALLEL_FETCHES: usize = 8;

/// A picture's type, a line break and the picture, or nothing if it did not load.
pub(super) async fn load(loader: Loader, url: Url) -> Vec<u8> {
    let load = async {
        let cpu = loader.cpu.clone();
        let resp = loader.load_part(url, usize::MAX).await?;
        cpu.run(move || {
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
        let name = |slot: &Slot| picture_name(&self.key, slot.number());
        let names: Vec<u64> = self.slots.iter().map(name).collect();
        let slots = std::mem::take(&mut self.slots);
        // Always in the same order, or a site could learn from it what the browser asks for.
        let mut waiting: Vec<_> = slots.into_iter().map(|slot| slot.url).enumerate().collect();
        waiting.sort_by_key(|(i, _)| turn(*i, false, None, hints[*i]));
        let mut waiting = waiting.into_iter();
        let mut loading = FuturesUnordered::new();
        let mut ready: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
        let mut news = sink.asked.subscribe();
        loop {
            let asked: HashSet<u64> = news.borrow_and_update().clone();
            let last_asked = names.iter().rposition(|name| asked.contains(name));
            let turn = |i: usize| turn(i, asked.contains(&names[i]), last_asked, hints[i]);
            // What is ready counts too, or pictures that nobody reads would fill the memory.
            let held = ready.values().map(Vec::len).sum();
            while loading.len() < PARALLEL_FETCHES && sink.has_room(held) {
                let Some((i, url)) = waiting.next() else {
                    break;
                };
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
                    let mut piece = Vec::new();
                    self.known.write(&picture_piece(names[i], &picture), &mut piece);
                    match self.out.add(&piece) {
                        Ok(bytes) if sink.has_room(bytes.len()) => sink.push(bytes),
                        // Full. What is there is a complete page with some pictures missing.
                        _ => return,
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
