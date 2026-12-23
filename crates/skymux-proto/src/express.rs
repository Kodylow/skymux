//! Express pages: the relay loads a whole web page and sends one small document.
//!
//! The client sends an `ExpressReq` frame holding an [`ExpressRequest`] on several carriers at
//! once, all with the same `page_id`. The relay splits the document between them, so that a new
//! page has the starting speed of every carrier instead of one. It answers with `Data` frames
//! under each stream's credit, or with one `EdgeResp` frame holding an [`ExpressReply`] when there
//! is no document to send.
//!
//! Each `Data` payload is a [`Chunk`]: its place in the document, then the bytes. Chunks may
//! arrive in any order and more than once. An empty chunk tells how long the document is, and is
//! the last on its stream. The client asks again for whatever a carrier lost.
//!
//! The document is one zstd stream of [`Piece`]s, which joined together are UTF-8 HTML. A client
//! that saved the page earlier names the pieces it still has, and the relay refers to those instead
//! of sending them again, so an update costs what changed.

use bytes::{BufMut, Bytes, BytesMut};
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use std::ops::Range;

/// Most pieces a request may name.
pub const MAX_KNOWN_PIECES: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpressRequest {
    /// Random, so that nobody else can ask for the page while the relay still holds it.
    pub page_id: [u8; 16],
    /// The parts of the document the client has, in order, when it is replacing a stream that
    /// failed. The relay then sends the gaps first. `None` when it is asking for a new page.
    pub have: Option<Vec<Range<usize>>>,
    pub url: String,
    pub user_agent: String,
    pub accept_language: String,
    /// The page is for later, so nobody waits for it and it needs no previews of its images.
    pub is_for_later: bool,
    /// The [`piece_id`]s of an earlier copy, which [`Piece::Known`] counts into.
    pub known: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExpressReply {
    /// This page has no useful simple version, so open `url` itself.
    OpenOriginal { url: String },
    /// The relay's operator has not turned Express pages on.
    TurnedOff,
    /// The page could not be loaded. `reason` is a sentence for the reader.
    Failed { reason: String },
}

/// Bytes of the document at `offset`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub offset: usize,
    pub bytes: Bytes,
}

impl Chunk {
    pub fn encode(offset: usize, bytes: &[u8]) -> Bytes {
        let mut payload = BytesMut::with_capacity(4 + bytes.len());
        // The relay caps documents far below 4 GiB.
        payload.put_u32(u32::try_from(offset).unwrap_or(u32::MAX));
        payload.put_slice(bytes);
        payload.freeze()
    }

    pub fn decode(payload: &Bytes) -> Option<Self> {
        let offset = u32::from_be_bytes(payload.get(..4)?.try_into().ok()?);
        Some(Self {
            offset: offset as usize,
            bytes: payload.slice(4..),
        })
    }
}

/// Names a piece by its content. 48 bits keep a request small, and are enough to tell the pieces of
/// two copies of one page apart.
pub fn piece_id(content: &[u8]) -> u64 {
    let hash = digest(&SHA256, content);
    let start = hash.as_ref().iter().take(6);
    start.fold(0, |id, byte| id << 8 | u64::from(*byte))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    New(Vec<u8>),
    /// The piece at this place in [`ExpressRequest::known`].
    Known(usize),
    /// Where the client puts its own bar, which says how old the page is.
    Bar,
}

const TAG_NEW: u8 = 0;
const TAG_KNOWN: u8 = 1;
const TAG_BAR: u8 = 2;
/// A tag and a little-endian `u32`: the length of a new piece, or the place of a known one.
const PIECE_HEADER: usize = 5;

/// Append a [`Piece::New`] to `out`.
pub fn write_new_piece(content: &[u8], out: &mut Vec<u8>) {
    write_header(TAG_NEW, content.len(), out);
    out.extend_from_slice(content);
}

/// Append a [`Piece::Known`] to `out`.
pub fn write_known_piece(place: usize, out: &mut Vec<u8>) {
    write_header(TAG_KNOWN, place, out);
}

/// Append a [`Piece::Bar`] to `out`.
pub fn write_bar(out: &mut Vec<u8>) {
    write_header(TAG_BAR, 0, out);
}

fn write_header(tag: u8, value: usize, out: &mut Vec<u8>) {
    out.push(tag);
    // Documents are capped far below 4 GiB.
    out.extend_from_slice(&(value as u32).to_le_bytes());
}

/// Splits an unpacked document back into pieces as it arrives.
#[derive(Default)]
pub struct PieceReader(Vec<u8>);

/// The document holds something that is not a piece.
#[derive(Debug)]
pub struct BadPiece;

impl PieceReader {
    pub fn add(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    /// Whether part of a piece is still waiting for the rest.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The pieces that have arrived whole since the last call.
    pub fn take(&mut self) -> Result<Vec<Piece>, BadPiece> {
        let mut pieces = Vec::new();
        let mut rest = &self.0[..];
        while let Some((&[tag, a, b, c, d], after)) = rest.split_first_chunk::<PIECE_HEADER>() {
            let value = u32::from_le_bytes([a, b, c, d]) as usize;
            rest = after;
            pieces.push(match tag {
                TAG_NEW => {
                    let Some((content, after)) = after.split_at_checked(value) else {
                        // Keep the header with the content that is still to come.
                        rest = &self.0[self.0.len() - after.len() - PIECE_HEADER..];
                        break;
                    };
                    rest = after;
                    Piece::New(content.to_vec())
                }
                TAG_KNOWN => Piece::Known(value),
                TAG_BAR => Piece::Bar,
                _ => return Err(BadPiece),
            });
        }
        let used = self.0.len() - rest.len();
        self.0.drain(..used);
        Ok(pieces)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_survive_arriving_a_byte_at_a_time() {
        let mut wire = Vec::new();
        write_new_piece(b"<p>", &mut wire);
        write_bar(&mut wire);
        write_known_piece(7, &mut wire);
        write_new_piece(b"", &mut wire);
        let mut reader = PieceReader::default();
        let mut pieces = Vec::new();
        for byte in &wire {
            reader.add(&[*byte]);
            pieces.extend(reader.take().unwrap());
        }
        let expected = [
            Piece::New(b"<p>".to_vec()),
            Piece::Bar,
            Piece::Known(7),
            Piece::New(Vec::new()),
        ];
        assert_eq!(pieces, expected);
        assert!(reader.is_empty());
        reader.add(&[9; 5]);
        assert!(reader.take().is_err());
    }

    #[test]
    fn pieces_survive_the_wire_and_short_ones_are_refused() {
        let payload = Chunk::encode(70_000, b"abc");
        let chunk = Chunk::decode(&payload).unwrap();
        assert_eq!((chunk.offset, &chunk.bytes[..]), (70_000, &b"abc"[..]));
        assert!(Chunk::decode(&Chunk::encode(9, b""))
            .unwrap()
            .bytes
            .is_empty());
        assert_eq!(Chunk::decode(&Bytes::from_static(b"abc")), None);
    }
}
