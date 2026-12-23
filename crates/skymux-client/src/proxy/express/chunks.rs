//! Puts a page back in order from chunks that arrive over several carriers.

use anyhow::{bail, Result};
use bytes::Bytes;
use skymux_proto::express::Chunk;
use std::collections::BTreeMap;
use std::ops::Range;

/// Cap on bytes that wait for an earlier chunk. The relay's largest page is 4 MiB.
const MAX_WAITING_BYTES: usize = 8 * 1024 * 1024;
/// What keeping a chunk costs on top of its bytes, so tiny ones count too.
const CHUNK_OVERHEAD: usize = 128;

#[derive(Default)]
pub(super) struct Chunks {
    /// Everything before this has been handed on.
    next: usize,
    waiting: BTreeMap<usize, Bytes>,
    waiting_bytes: usize,
    /// Length of the document, once the relay has said it.
    len: Option<usize>,
}

impl Chunks {
    /// Keep a chunk. Returns whether it told us anything new.
    pub(super) fn add(&mut self, chunk: Chunk) -> Result<bool> {
        let Chunk { offset, bytes } = chunk;
        if bytes.is_empty() {
            return Ok(self.len.replace(offset).is_none());
        }
        let known = self.waiting.get(&offset).map_or(0, Bytes::len);
        if offset + bytes.len() <= self.next || bytes.len() <= known {
            return Ok(false);
        }
        self.waiting_bytes += bytes.len() + CHUNK_OVERHEAD;
        if self.waiting_bytes > MAX_WAITING_BYTES {
            bail!("express page arrives too far out of order");
        }
        if let Some(shorter) = self.waiting.insert(offset, bytes) {
            self.waiting_bytes -= shorter.len() + CHUNK_OVERHEAD;
        }
        Ok(true)
    }

    /// The next bytes of the document, if they are here.
    pub(super) fn take(&mut self) -> Option<Bytes> {
        while let Some(first) = self.waiting.first_entry() {
            let offset = *first.key();
            if offset > self.next {
                return None;
            }
            let mut bytes = first.remove();
            self.waiting_bytes -= bytes.len() + CHUNK_OVERHEAD;
            if offset + bytes.len() > self.next {
                let fresh = bytes.split_off(self.next - offset);
                self.next += fresh.len();
                return Some(fresh);
            }
        }
        None
    }

    pub(super) fn knows_length(&self) -> bool {
        self.len.is_some()
    }

    pub(super) fn is_complete(&self) -> bool {
        self.len.is_some_and(|len| self.next >= len)
    }

    /// The parts that are here, in order. Empty if nothing has arrived.
    pub(super) fn have(&self) -> Vec<Range<usize>> {
        let mut parts: Vec<Range<usize>> = Vec::new();
        let first = (self.next > 0).then_some(0..self.next);
        let waiting = self.waiting.iter().map(|(at, b)| *at..at + b.len());
        for part in first.into_iter().chain(waiting) {
            match parts.last_mut() {
                Some(last) if part.start <= last.end => last.end = last.end.max(part.end),
                _ => parts.push(part),
            }
        }
        parts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(offset: usize, bytes: &'static str) -> Chunk {
        Chunk {
            offset,
            bytes: Bytes::from_static(bytes.as_bytes()),
        }
    }

    fn drain(chunks: &mut Chunks) -> String {
        let taken: Vec<u8> = std::iter::from_fn(|| chunks.take()).flatten().collect();
        String::from_utf8(taken).unwrap()
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn pieces_in_any_order_and_repeated_make_one_document() {
        let mut chunks = Chunks::default();
        assert!(chunks.add(chunk(6, "gh")).unwrap());
        assert!(chunks.add(chunk(3, "def")).unwrap());
        assert_eq!(drain(&mut chunks), "");
        assert_eq!(chunks.have(), [3..8]);
        assert!(chunks.add(chunk(9, "")).unwrap());
        assert!(!chunks.add(chunk(3, "def")).unwrap(), "a repeat is not new");
        assert!(chunks.add(chunk(0, "abcd")).unwrap(), "may overlap");
        assert_eq!(drain(&mut chunks), "abcdefgh");
        assert_eq!((chunks.have(), chunks.is_complete()), (vec![0..8], false));
        assert!(!chunks.add(chunk(3, "def")).unwrap());
        assert!(chunks.add(chunk(8, "i")).unwrap());
        assert_eq!(drain(&mut chunks), "i");
        assert!(chunks.is_complete());
        assert_eq!(chunks.waiting_bytes, 0);
    }

    #[test]
    fn a_hostile_relay_cannot_fill_memory_with_pieces_that_never_fit() {
        let mut chunks = Chunks::default();
        let kept = (1..).take_while(|n| chunks.add(chunk(n * 2, "x")).is_ok());
        assert!(kept.count() < MAX_WAITING_BYTES / CHUNK_OVERHEAD);
    }
}
