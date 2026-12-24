//! What a relay reads from an origin for a device that has lost its connection.
//!
//! Most web servers give up on a download that takes nothing for a minute, so it would be gone when
//! the device comes back. Taking a little now and then keeps the server waiting. The bytes stay here
//! until then.

use bytes::Bytes;
use skymux_proto::MAX_CHUNK_LEN;
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Reading [`MAX_CHUNK_LEN`] this often takes 2.6 MB a minute. A server with 4 MB waiting in its own
/// buffers, the most that Linux allows by default, only notices after a third of that is gone.
pub(crate) const SAVE_EVERY: Duration = Duration::from_millis(1500);
/// Most bytes saved for one stream, enough for a quarter of an hour.
const MAX_PER_STREAM: usize = 40 * 1024 * 1024;

pub(crate) struct Savings {
    chunks: VecDeque<(Bytes, Option<OwnedSemaphorePermit>)>,
    len: usize,
    /// How the origin's side ended, which comes after all chunks.
    end: Option<io::Result<Bytes>>,
    /// A permit for each byte that the relay may still save.
    room: Arc<Semaphore>,
}

impl Savings {
    pub(crate) fn new(room: Arc<Semaphore>) -> Self {
        Self {
            chunks: VecDeque::new(),
            len: 0,
            end: None,
            room,
        }
    }

    pub(crate) fn has_room(&self) -> bool {
        self.end.is_none()
            && self.len < MAX_PER_STREAM
            && self.room.available_permits() >= MAX_CHUNK_LEN
    }

    /// Keeps the outcome of a read. An empty chunk is the end of the origin's data.
    pub(crate) fn put(&mut self, read: io::Result<Bytes>) {
        match read {
            Ok(chunk) if !chunk.is_empty() => {
                // Others may have taken the room since. A read is small, so going over is fine.
                let permit = self.room.clone().try_acquire_many_owned(chunk.len() as u32);
                self.len += chunk.len();
                self.chunks.push_back((chunk, permit.ok()));
            }
            end => self.end = Some(end),
        }
    }

    /// The oldest outcome that was kept.
    pub(crate) fn take(&mut self) -> Option<io::Result<Bytes>> {
        match self.chunks.pop_front() {
            Some((chunk, _permit)) => {
                self.len -= chunk.len();
                Some(Ok(chunk))
            }
            None => self.end.take(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_comes_back_in_order_and_frees_its_room() {
        let room = Arc::new(Semaphore::new(MAX_CHUNK_LEN + 2));
        let mut savings = Savings::new(room.clone());
        assert!(savings.has_room());
        savings.put(Ok(Bytes::from_static(b"first")));
        assert!(!savings.has_room());
        // It was already read when the room ran out, so it must be kept.
        let large = Bytes::from(vec![1; 2 * MAX_CHUNK_LEN]);
        savings.put(Ok(large.clone()));
        savings.put(Err(io::ErrorKind::ConnectionReset.into()));

        assert_eq!(savings.take().unwrap().unwrap(), "first");
        assert_eq!(savings.take().unwrap().unwrap(), large);
        assert!(savings.take().unwrap().is_err());
        assert!(savings.take().is_none());
        assert_eq!(room.available_permits(), MAX_CHUNK_LEN + 2);
    }
}
