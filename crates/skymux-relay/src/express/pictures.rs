//! Sends a page's pictures after its text. Waiting for the browser to ask would cost a trip over the
//! satellite, so the relay starts with its best guess. What the browser asks for goes first.

use super::html::Slot;
use super::images::{Preview, Shrunk};
use super::loader::Loader;
use super::picture_loads::PictureLoads;
use super::pieces::{Compressor, Known};
use super::sink::PageSink;
use skymux_proto::express::{picture_name, picture_piece};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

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
        let mut waiting: Vec<_> = slots.into_iter().map(|slot| slot.url).enumerate().collect();
        waiting.sort_by_key(|(i, _)| turn(*i, false, None, hints[*i]));
        let answer = |_, picture: Shrunk| picture.full.into_answer();
        let mut loads = PictureLoads::new(waiting, self.loader, Preview::Skip, answer);
        // A picture's type, a line break and the picture, or nothing if it did not load.
        let mut ready: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
        let mut news = sink.asked.subscribe();
        loop {
            let asked: HashSet<u64> = news.borrow_and_update().clone();
            let last_asked = names.iter().rposition(|name| asked.contains(name));
            let turn = |i: usize| turn(i, asked.contains(&names[i]), last_asked, hints[i]);
            // What is ready counts too, or pictures that nobody reads would fill the memory.
            let held = ready.values().map(Vec::len).sum();
            let has_room = sink.has_room(held);
            if loads.is_done(has_room) && ready.is_empty() {
                break;
            }
            tokio::select! {
                Some((i, picture)) = loads.next(has_room) => {
                    ready.insert(i, picture.unwrap_or_default());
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
