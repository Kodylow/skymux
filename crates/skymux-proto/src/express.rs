//! Express pages: the relay loads a whole web page and sends one small document.
//!
//! The client opens a stream with an `ExpressReq` frame holding an [`ExpressRequest`]. The relay
//! answers on it with [`DOCUMENT`] and then the document, or with [`REPLY`] and then an
//! [`ExpressReply`] when there is no document to send.
//!
//! The document is one zstd stream of [`Piece`]s, which joined together are UTF-8 HTML. A client
//! that saved the page earlier names the pieces it still has, and the relay refers to those instead
//! of sending them again, so an update costs what changed. If the stream breaks off, the client
//! asks again with the same `page_id` and the number of bytes it already has.
//!
//! A relay can also pass these requests on to a sealed service that its operator cannot look into.
//! The client then opens an ordinary stream to [`SEALED_HOST`] and speaks TLS on it, so the relay
//! carries bytes it cannot read. Inside, the client sends [`SealedRequest`]s, each in JSON after its
//! length as a little-endian `u32`.

use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

/// First byte of an answer that is a document.
pub const DOCUMENT: u8 = 0;
/// First byte of an answer that is an [`ExpressReply`] in JSON.
pub const REPLY: u8 = 1;
/// First byte of an answer that is a video, in WebM. The rest comes for as long as it plays.
pub const VIDEO: u8 = 2;

/// Longest request in an `ExpressReq` frame. A full list of pages and known pieces takes about 40 KB,
/// and the relay can keep this much for as long as someone reads.
pub const MAX_REQUEST_BYTES: usize = 128 * 1024;
/// Most addresses a request may name in [`ExpressRequest::ahead`].
pub const MAX_AHEAD: usize = 12;
/// Most pieces a request may name.
pub const MAX_KNOWN_PIECES: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpressRequest {
    /// Random, so that nobody else can ask for the page while the relay still holds it.
    pub page_id: [u8; 16],
    /// Compressed bytes the client already has.
    pub offset: usize,
    pub url: String,
    pub user_agent: String,
    pub accept_language: String,
    /// The page is for later, so nobody waits for it and it needs no previews of its images.
    pub is_for_later: bool,
    /// Addresses that nobody has asked for yet, in place of `url`. Only their texts come, each ended
    /// by [`Piece::EndOf`], and they wait for everything else that the connection carries. In one
    /// document, because pages of one site repeat much of each other.
    pub ahead: Vec<String>,
    /// The [`piece_id`]s of an earlier copy, which [`Piece::Known`] counts into.
    pub known: Vec<u64>,
    /// Give pictures [`picture_address`]es under this key, and send them after the text as
    /// [`picture_piece`]s.
    pub picture_key: Option<[u8; 16]>,
    /// The browser wants the picture with this name, which moves to the front if the page `page_id`
    /// still has to send it. There is no answer, and nothing is loaded that the page does not list.
    pub wanted_picture: Option<u64>,
    /// `url` is a video. The answer is [`VIDEO`] and then a small copy of it, made as it is read.
    pub plays_video: bool,
}

/// First byte of a piece that is a picture. No UTF-8 text contains it.
const PICTURE_MARK: u8 = 0xff;
const PICTURE_NAME: usize = 8;

/// The content of a piece that brings the picture with this name: its type, a line break and the
/// picture, or nothing if it could not be loaded. Pieces like this follow all of the HTML: the text,
/// and then a style if some of the stylesheets came late.
pub fn picture_piece(name: u64, picture: &[u8]) -> Vec<u8> {
    [&[PICTURE_MARK], &name.to_le_bytes()[..], picture].concat()
}

/// The name and picture in the content of a [`picture_piece`].
pub fn read_picture_piece(content: &[u8]) -> Option<(u64, &[u8])> {
    let content = content.strip_prefix(&[PICTURE_MARK])?;
    let (name, picture) = content.split_first_chunk::<PICTURE_NAME>()?;
    Some((u64::from_le_bytes(*name), picture))
}

/// What the picture with this `id` is called under `key`. Only holders of the key can work it out, so
/// no website can find out which pictures this device has by asking for them.
pub fn picture_name(key: &[u8; 16], id: u64) -> u64 {
    piece_id(key, &id.to_le_bytes())
}

/// Where a page's browser asks this device for the picture with this `id`.
pub fn picture_address(key: &[u8; 16], id: u64) -> String {
    format!("{PICTURE_PATH}?{id:012x}{:012x}", picture_name(key, id))
}

/// The name in what follows the `?` of a [`picture_address`], if it fits the key.
pub fn read_picture_address(key: &[u8; 16], query: &str) -> Option<u64> {
    let (id, name) = query.split_at_checked(12)?;
    let read = |hex| u64::from_str_radix(hex, 16).ok();
    let name = read(name)?;
    (name == picture_name(key, read(id)?)).then_some(name)
}

pub const PICTURE_PATH: &str = "/picture";

/// The destination that means the relay's sealed Express service. No real host can have this name.
pub const SEALED_HOST: &str = "sealed-express.invalid";
pub const SEALED_PORT: u16 = 443;
/// Longest [`SealedRequest`], which holds one address and a full list of known pieces.
pub const MAX_SEALED_REQUEST_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SealedRequest {
    /// Prove which program is running, and that the TLS certificate of this connection is its own.
    /// The answer is an attestation document after its length. More requests may follow.
    Prove { challenge: [u8; 32] },
    /// Load a page. The answer is the one that an open relay gives, and ends the connection.
    Load(ExpressRequest),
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

/// Names a piece by its content, for one request. 48 bits keep a request small. They would be few
/// enough to search for a piece with the name of another site's text, so the names also depend on
/// the request's random `page_id`, which nobody can know when they write such a piece.
pub fn piece_id(page_id: &[u8; 16], content: &[u8]) -> u64 {
    let mut hash = Context::new(&SHA256);
    hash.update(page_id);
    hash.update(content);
    let hash = hash.finish();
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
    /// All since the last of these is the text of the page at this place in
    /// [`ExpressRequest::ahead`]. They come in any order, and those that did not load never do.
    EndOf(usize),
}

const TAG_NEW: u8 = 0;
const TAG_KNOWN: u8 = 1;
const TAG_BAR: u8 = 2;
const TAG_END_OF: u8 = 3;
/// A tag and a little-endian `u32`: the length of a new piece, or the place of a known one or a page.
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

/// Append a [`Piece::EndOf`] to `out`.
pub fn write_end_of(place: usize, out: &mut Vec<u8>) {
    write_header(TAG_END_OF, place, out);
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
                TAG_END_OF => Piece::EndOf(value),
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
    fn a_piece_has_another_name_in_another_request() {
        assert_eq!(piece_id(&[1; 16], b"text"), piece_id(&[1; 16], b"text"));
        assert_ne!(piece_id(&[1; 16], b"text"), piece_id(&[2; 16], b"text"));
    }

    #[test]
    fn only_addresses_made_with_the_key_are_read() {
        let address = picture_address(&[1; 16], 7);
        let query = address.split_once('?').unwrap().1;
        let name = picture_name(&[1; 16], 7);
        assert_eq!(read_picture_address(&[1; 16], query), Some(name));
        assert_eq!(read_picture_address(&[2; 16], query), None);

        let piece = picture_piece(name, b"image/png\n1");
        assert_eq!(
            read_picture_piece(&piece),
            Some((name, &b"image/png\n1"[..]))
        );
        assert_eq!(read_picture_piece(b"<p>"), None);
    }

    #[test]
    fn pieces_survive_arriving_a_byte_at_a_time() {
        let mut wire = Vec::new();
        write_new_piece(b"<p>", &mut wire);
        write_bar(&mut wire);
        write_known_piece(7, &mut wire);
        write_new_piece(b"", &mut wire);
        write_end_of(3, &mut wire);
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
            Piece::EndOf(3),
        ];
        assert_eq!(pieces, expected);
        assert!(reader.is_empty());
        reader.add(&[9; 5]);
        assert!(reader.take().is_err());
    }
}
