//! Cuts a page into pieces, so that a client with an earlier copy gets only what changed.

use skymux_proto::express::{piece_id, write_bar, write_known_piece, write_new_piece};
use skymux_proto::express::{ExpressRequest, MAX_KNOWN_PIECES};
use std::collections::HashMap;
use std::io::Write;
use zstd::zstd_safe::CParameter;

/// Marks where the client's bar goes. Comments in the page itself are removed.
pub(super) const BAR_MARK: &str = "<!--skymux-bar-->";

const MIN_PIECE: usize = 512;
const MAX_PIECE: usize = 8 * 1024;
/// Pieces end where this many bits of the running hash are zero: every 2 KB or so. Naming a piece
/// costs the client about 16 bytes, and sending one costs the relay a few hundred.
const CUT_BITS: u32 = 11;

/// The pieces that the client has already.
pub(super) struct Known {
    page_id: [u8; 16],
    places: HashMap<u64, usize>,
}

impl Known {
    pub(super) fn new(req: &ExpressRequest) -> Self {
        let ids = req.known.iter().take(MAX_KNOWN_PIECES);
        Self {
            page_id: req.page_id,
            places: ids.enumerate().map(|(place, id)| (*id, place)).collect(),
        }
    }

    /// Append `content` to `out` as one piece.
    pub(super) fn write(&self, content: &[u8], out: &mut Vec<u8>) {
        match self.places.get(&piece_id(&self.page_id, content)) {
            Some(place) => write_known_piece(*place, out),
            _ => write_new_piece(content, out),
        }
    }

    /// Append the page's text and layout to `out`.
    pub(super) fn write_page(&self, html: &[u8], out: &mut Vec<u8>) {
        let mark = BAR_MARK.as_bytes();
        let at = html.windows(mark.len()).position(|w| w == mark);
        // A page without a body element gets its bar at the end.
        let (before, after) = at.map_or((html, &[][..]), |at| {
            (&html[..at], &html[at + mark.len()..])
        });
        self.write_text(before, out);
        write_bar(out);
        self.write_text(after, out);
    }

    /// Append `text` to `out` in pieces that another page of the site may share.
    pub(super) fn write_text(&self, mut text: &[u8], out: &mut Vec<u8>) {
        while !text.is_empty() {
            let (piece, rest) = text.split_at(cut(text));
            self.write(piece, out);
            text = rest;
        }
    }
}

/// Length of the first piece of `text`. Where it ends depends on the bytes just before that point
/// and not on their position, so an edit moves only the cuts near it.
fn cut(text: &[u8]) -> usize {
    let mut hash = 0u64;
    for (i, byte) in text.iter().enumerate().take(MAX_PIECE) {
        // Each step shifts older bytes towards the top, so 64 bytes on they are gone.
        let mixed = (u64::from(*byte) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        hash = (hash << 1).wrapping_add(mixed);
        if i + 1 >= MIN_PIECE && hash >> (u64::BITS - CUT_BITS) == 0 {
            return i + 1;
        }
    }
    text.len().min(MAX_PIECE)
}

/// Text that compresses well costs the relay little and saves satellite time.
const ZSTD_LEVEL: i32 = 12;
/// How far back the compressor looks for repeats: 2 MB. The client needs as much to unpack.
const WINDOW_LOG: u32 = 21;
/// Size of the compressor's table of places to look at, which takes 5 bytes for each of its 2^19.
/// On its own the level takes 40 MB for it, and every page holds that until its last picture has
/// gone out, which on a stalled link takes minutes.
const HASH_LOG: u32 = 19;

/// Compresses the document as one stream, handing over whatever is ready at each flush.
pub(super) struct Compressor(zstd::stream::write::Encoder<'static, Vec<u8>>);

impl Compressor {
    pub(super) fn new() -> std::io::Result<Self> {
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), ZSTD_LEVEL)?;
        encoder.set_parameter(CParameter::WindowLog(WINDOW_LOG))?;
        encoder.set_parameter(CParameter::HashLog(HASH_LOG))?;
        Ok(Self(encoder))
    }

    /// For pages that repeat each other over a long distance. The tables take 2 MB, because this one
    /// lives for as long as someone reads.
    pub(super) fn for_many() -> std::io::Result<Self> {
        let mut out = zstd::stream::write::Encoder::new(Vec::new(), ZSTD_LEVEL)?;
        out.set_parameter(CParameter::WindowLog(22))?;
        out.set_parameter(CParameter::HashLog(17))?;
        out.set_parameter(CParameter::ChainLog(18))?;
        out.set_parameter(CParameter::EnableLongDistanceMatching(true))?;
        out.set_parameter(CParameter::LdmHashLog(17))?;
        Ok(Self(out))
    }

    pub(super) fn add(&mut self, content: &[u8]) -> std::io::Result<Vec<u8>> {
        self.0.write_all(content)?;
        self.0.flush()?;
        Ok(std::mem::take(self.0.get_mut()))
    }

    pub(super) fn finish(self) -> std::io::Result<Vec<u8>> {
        self.0.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skymux_proto::express::{Piece, PieceReader};

    fn send(html: &[u8], known: Vec<u64>) -> Vec<Piece> {
        let req = ExpressRequest {
            page_id: [0; 16],
            offset: 0,
            url: String::new(),
            user_agent: String::new(),
            accept_language: String::new(),
            is_for_later: false,
            ahead: Vec::new(),
            known,
            picture_key: None,
            wanted_picture: None,
            plays_video: false,
        };
        let mut wire = Vec::new();
        Known::new(&req).write_page(html, &mut wire);
        let mut reader = PieceReader::default();
        reader.add(&wire);
        reader.take().unwrap()
    }

    #[test]
    fn an_edit_costs_only_the_pieces_around_it() {
        let story = |n: usize| format!("<p>Story {n}, number {} of the day.</p>", n * 7919);
        let body: String = (0..3000).map(story).collect();
        let old = format!("<html><body>{BAR_MARK}{body}</body>");
        let first = send(old.as_bytes(), Vec::new());
        assert!(first.contains(&Piece::Bar));
        let had: Vec<Vec<u8>> = first
            .into_iter()
            .filter_map(|piece| match piece {
                Piece::New(content) => Some(content),
                _ => None,
            })
            .collect();
        assert!(had.len() > 20 && had.iter().all(|p| p.len() <= MAX_PIECE));

        let new = old
            .replace("<body>", "<body><h1>Breaking</h1>")
            .replace(&story(1500), "");
        let known = had.iter().map(|p| piece_id(&[0; 16], p)).collect();
        let mut sent = 0;
        let mut whole = Vec::new();
        for piece in send(new.as_bytes(), known) {
            match piece {
                Piece::New(content) => {
                    sent += content.len();
                    whole.extend(content);
                }
                Piece::Known(place) => whole.extend_from_slice(&had[place]),
                Piece::Bar => whole.extend_from_slice(BAR_MARK.as_bytes()),
                Piece::EndOf(_) => unreachable!("one page"),
            }
        }
        assert!(whole == new.as_bytes());
        assert!(sent < 4 * MAX_PIECE, "sent {sent} of {} bytes", new.len());
    }

    #[test]
    fn what_many_pages_share_goes_out_once() {
        let mut seed = 1u64;
        let mut noise = |len: usize| -> Vec<u8> {
            let mut next = || {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                (seed >> 56) as u8
            };
            std::iter::repeat_with(&mut next).take(len).collect()
        };
        let layout = noise(250_000);
        let mut out = Compressor::for_many().unwrap();
        let mut sizes = Vec::new();
        for _ in 0..12 {
            let page = [&layout[..], &noise(8_000)].concat();
            sizes.push(out.add(&page).unwrap().len());
        }
        assert!(sizes[1..].iter().all(|n| *n < 10_000), "{sizes:?}");
    }

    /// Every page that waits for a slow reader holds its compressor, and a relay with 1 GB has room
    /// for `MAX_PAGES` of them. Other tests share this process, so the limit is far above what 16
    /// take and far below what they took with the level's own settings, which was 680 MB.
    #[cfg(target_os = "linux")]
    #[test]
    fn waiting_pages_leave_the_relay_its_memory() {
        let resident_mb = || {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"));
            let kb = line.unwrap().trim().trim_end_matches(" kB");
            kb.parse::<usize>().unwrap() / 1024
        };
        let before = resident_mb();
        let waiting: Vec<_> = (0..16)
            .map(|_| {
                let mut page = Compressor::new().unwrap();
                page.add(b"<p>The text, with pictures to come.</p>")
                    .unwrap();
                page
            })
            .collect();
        let taken = resident_mb().saturating_sub(before);
        assert!(taken < 250, "{} pages take {taken} MB", waiting.len());
    }
}
