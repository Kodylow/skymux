//! What a relay reads from an origin for a device that has lost its connection.
//!
//! Most web servers give up on a download that takes nothing for a minute or a few, so it would be
//! gone when the device comes back. Taking a little now and then keeps the server waiting. The bytes
//! stay here until then.

use crate::room::Place;
use bytes::Bytes;
use skymux_proto::MAX_CHUNK_LEN;
use std::collections::VecDeque;
use std::io;
use std::time::Duration;

/// Reading [`MAX_CHUNK_LEN`] this often takes 2.6 MB a minute. A server with 4 MB waiting in its own
/// buffers, the most that Linux allows by default, only notices after a third of that is gone.
pub(crate) const SAVE_EVERY: Duration = Duration::from_millis(1500);
/// Most bytes saved for one stream, enough for a quarter of an hour.
const MAX_PER_STREAM: usize = 40 * 1024 * 1024;

pub(crate) struct Savings {
    chunks: VecDeque<Bytes>,
    len: usize,
    /// How the origin's side ended, which comes after all chunks.
    end: Option<io::Result<Bytes>>,
    place: Place,
}

impl Savings {
    pub(crate) fn new(place: Place) -> Self {
        Self {
            chunks: VecDeque::new(),
            len: 0,
            end: None,
            place,
        }
    }

    /// Takes room for one more read, until [`put`](Self::put) or [`take`](Self::take). Returns false
    /// if there is none, or nothing left to read.
    pub(crate) fn make_room(&mut self) -> bool {
        self.end.is_none()
            && self.len < MAX_PER_STREAM
            && self.place.resize(0, self.len + MAX_CHUNK_LEN)
    }

    /// Keeps the outcome of a read. An empty chunk is the end of the origin's data.
    pub(crate) fn put(&mut self, read: io::Result<Bytes>) {
        match read {
            Ok(chunk) if !chunk.is_empty() => {
                self.len += chunk.len();
                self.chunks.push_back(chunk);
            }
            end => self.end = Some(end),
        }
        self.place.resize(0, self.len);
    }

    /// The oldest outcome that was kept.
    pub(crate) fn take(&mut self) -> Option<io::Result<Bytes>> {
        let oldest = match self.chunks.pop_front() {
            Some(chunk) => {
                self.len -= chunk.len();
                Some(Ok(chunk))
            }
            None => self.end.take(),
        };
        self.place.resize(0, self.len);
        oldest
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room::Room;
    use std::sync::Arc;

    #[test]
    fn everything_comes_back_in_order_and_frees_its_room() {
        let room = Arc::new(Room::new(0, MAX_CHUNK_LEN + 2));
        let mut savings = Savings::new(room.enter(None));
        assert!(savings.make_room());
        savings.put(Ok(Bytes::from_static(b"first")));
        assert!(!savings.make_room());
        assert_eq!(savings.take().unwrap().unwrap(), "first");
        assert!(savings.make_room());
        savings.put(Ok(Bytes::from_static(b"2")));
        assert!(savings.make_room());
        savings.put(Err(io::ErrorKind::ConnectionReset.into()));
        assert!(!savings.make_room(), "nothing left to read");

        assert_eq!(savings.take().unwrap().unwrap(), "2");
        assert!(savings.take().unwrap().is_err());
        assert!(savings.take().is_none());
        assert!(room.enter(None).resize(0, MAX_CHUNK_LEN + 2));
    }
}
