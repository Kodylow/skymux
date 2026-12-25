//! Remembers pieces of the pages opened lately, so that the next page of the same site costs only
//! what is new on it.
//!
//! They stay in this device's memory, never on its disk, and are gone when SkyMux stops. The relay
//! learns the names of pieces that it sent itself, and keeps nothing.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Names go out with the request, which should stay within one packet.
const MAX_NAMED: usize = 60;
/// Smaller pieces save less than their names cost.
const MIN_PIECE_BYTES: usize = 256;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const REMEMBER_FOR: Duration = Duration::from_secs(60 * 60);

type Piece = Arc<[u8]>;

struct Entry {
    site: String,
    piece: Piece,
    seen: Instant,
}

/// Pieces of recent pages, the oldest first.
#[derive(Clone, Default)]
pub(crate) struct RecentPages(Arc<Mutex<VecDeque<Entry>>>);

impl RecentPages {
    fn entries(&self) -> MutexGuard<'_, VecDeque<Entry>> {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|entry| entry.seen.elapsed() < REMEMBER_FOR);
        entries
    }

    /// The pieces from `site` that would save the most.
    pub(super) fn of(&self, site: &str) -> Vec<Piece> {
        self.most_of(site, MAX_NAMED)
    }

    /// Up to `most` of them.
    pub(super) fn most_of(&self, site: &str, most: usize) -> Vec<Piece> {
        let entries = self.entries();
        let ours = entries.iter().filter(|entry| entry.site == site);
        let mut pieces: Vec<_> = ours.map(|entry| entry.piece.clone()).collect();
        pieces.sort_by_key(|piece| std::cmp::Reverse(piece.len()));
        pieces.truncate(most);
        pieces
    }

    pub(super) fn add(&self, site: &str, page: Vec<Vec<u8>>) {
        let new: HashSet<&[u8]> = page.iter().map(Vec::as_slice).collect();
        let mut entries = self.entries();
        entries.retain(|entry| entry.site != site || !new.contains(&*entry.piece));
        for piece in page {
            if piece.len() >= MIN_PIECE_BYTES {
                entries.push_back(Entry {
                    site: site.to_string(),
                    piece: piece.into(),
                    seen: Instant::now(),
                });
            }
        }
        let mut bytes: usize = entries.iter().map(|entry| entry.piece.len()).sum();
        while bytes > MAX_BYTES {
            let Some(oldest) = entries.pop_front() else {
                return;
            };
            bytes -= oldest.piece.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_site_gets_only_its_own_pieces() {
        let recent = RecentPages::default();
        let piece = |byte: u8, len| vec![byte; len];
        recent.add(
            "a.example",
            vec![piece(1, 300), piece(2, 9000), piece(3, 10)],
        );
        recent.add("b.example", vec![piece(4, 400)]);
        let of = |site| -> Vec<_> { recent.of(site).iter().map(|p| (p[0], p.len())).collect() };
        assert_eq!(of("a.example"), [(2, 9000), (1, 300)]);
        assert_eq!(of("b.example"), [(4, 400)]);
        assert!(of("c.example").is_empty());
    }

    #[test]
    fn the_oldest_pieces_make_room() {
        let recent = RecentPages::default();
        for byte in 0..10 {
            recent.add("a.example", vec![vec![byte; 1024 * 1024]]);
        }
        let left: Vec<_> = recent.of("a.example").iter().map(|p| p[0]).collect();
        assert_eq!(left, [2, 3, 4, 5, 6, 7, 8, 9]);
    }
}
