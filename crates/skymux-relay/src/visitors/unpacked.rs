//! Sends an Express page to a browser that has no client, unpacked and packed again in a way that
//! the browser knows.

use crate::express::Answer;
use crate::http::CHUNK_TIMEOUT;
use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use flate2::write::GzEncoder;
use skymux_proto::express::{ExpressReply, Piece, PieceReader, DOCUMENT, REPLY};
use std::io::Write;
use tokio::io::{AsyncWrite, AsyncWriteExt};

/// Unpacks in steps of this many bytes, so that a page which packs very well fills no memory.
const STEP: usize = 1024;
/// Text that packs well costs the relay little and saves time on the plane.
const ZSTD_LEVEL: i32 = 9;
const GZIP_LEVEL: u32 = 6;

/// What a browser can unpack.
pub(super) enum Packer {
    Zstd(zstd::stream::write::Encoder<'static, Vec<u8>>),
    Gzip(GzEncoder<Vec<u8>>),
    Nothing(Vec<u8>),
}

impl Packer {
    /// The best one that an `Accept-Encoding` header allows.
    pub(super) fn new(accepted: &str) -> Result<Self> {
        let accepts = |wanted: &str| {
            accepted.split(',').any(|entry| {
                let (name, options) = entry.split_once(';').unwrap_or((entry, ""));
                let weight = options.trim().strip_prefix("q=");
                let is_refused = weight.is_some_and(|q| q.parse::<f32>().is_ok_and(|q| q <= 0.0));
                name.trim().eq_ignore_ascii_case(wanted) && !is_refused
            })
        };
        Ok(if accepts("zstd") {
            Self::Zstd(zstd::stream::write::Encoder::new(Vec::new(), ZSTD_LEVEL)?)
        } else if accepts("gzip") {
            let level = flate2::Compression::new(GZIP_LEVEL);
            Self::Gzip(GzEncoder::new(Vec::new(), level))
        } else {
            Self::Nothing(Vec::new())
        })
    }

    /// The header line that names it.
    fn header(&self) -> &'static str {
        match self {
            Self::Zstd(_) => "Content-Encoding: zstd\r\n",
            Self::Gzip(_) => "Content-Encoding: gzip\r\n",
            Self::Nothing(_) => "",
        }
    }

    fn add(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Zstd(out) => out.write_all(bytes),
            Self::Gzip(out) => out.write_all(bytes),
            Self::Nothing(out) => Write::write_all(out, bytes),
        }
    }

    /// Everything so far, in a form that the browser can show at once.
    fn take(&mut self) -> std::io::Result<Vec<u8>> {
        Ok(match self {
            Self::Zstd(out) => {
                out.flush()?;
                std::mem::take(out.get_mut())
            }
            Self::Gzip(out) => {
                out.flush()?;
                std::mem::take(out.get_mut())
            }
            Self::Nothing(out) => std::mem::take(out),
        })
    }

    fn finish(self) -> std::io::Result<Vec<u8>> {
        match self {
            Self::Zstd(out) => out.finish(),
            Self::Gzip(out) => out.finish(),
            Self::Nothing(out) => Ok(out),
        }
    }
}

/// The browser at the other end, which gets a page as it arrives.
pub(super) struct UnpackedPage<W> {
    out: W,
    /// Header lines of a page, with the status line.
    head: String,
    /// Goes where the page has room for it.
    bar: String,
    packer: Packer,
    unpacked: zstd::stream::write::Decoder<'static, Vec<u8>>,
    pieces: PieceReader,
    is_started: bool,
    /// What came instead of a page.
    reply: Option<ExpressReply>,
}

impl<W: AsyncWrite + Unpin + Send> UnpackedPage<W> {
    pub(super) fn new(out: W, head: String, bar: String, packer: Packer) -> Result<Self> {
        Ok(Self {
            out,
            head,
            bar,
            packer,
            unpacked: zstd::stream::write::Decoder::new(Vec::new())?,
            pieces: PieceReader::default(),
            is_started: false,
            reply: None,
        })
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        let sent = tokio::time::timeout(CHUNK_TIMEOUT, self.out.write_all(bytes)).await;
        Ok(sent.context("the browser stopped reading")??)
    }

    async fn send_chunk(&mut self, body: &[u8]) -> Result<()> {
        // An empty chunk would end the page.
        if body.is_empty() {
            return Ok(());
        }
        let chunk = [format!("{:x}\r\n", body.len()).as_bytes(), body, b"\r\n"].concat();
        self.send(&chunk).await
    }

    fn unpack(&mut self, packed: &[u8]) -> Result<()> {
        for step in packed.chunks(STEP) {
            self.unpacked.write_all(step)?;
            self.pass_on()?;
        }
        self.unpacked.flush()?;
        self.pass_on()
    }

    fn pass_on(&mut self) -> Result<()> {
        self.pieces.add(self.unpacked.get_ref());
        self.unpacked.get_mut().clear();
        let Ok(pieces) = self.pieces.take() else {
            bail!("malformed express page");
        };
        for piece in pieces {
            match piece {
                Piece::New(content) => self.packer.add(&content)?,
                Piece::Bar => self.packer.add(self.bar.as_bytes())?,
                Piece::Known(_) => bail!("a page for a browser named an earlier piece"),
                Piece::EndOf(_) => bail!("a page for a browser came with others"),
            }
        }
        Ok(())
    }

    /// Ends the page, or returns what came instead of one.
    pub(super) async fn finish(mut self) -> Result<Option<ExpressReply>> {
        if !self.is_started {
            return Ok(self.reply);
        }
        let packer = std::mem::replace(&mut self.packer, Packer::Nothing(Vec::new()));
        let end = packer.finish()?;
        self.send_chunk(&end).await?;
        self.send(b"0\r\n\r\n").await?;
        Ok(None)
    }
}

impl<W: AsyncWrite + Unpin + Send> Answer for UnpackedPage<W> {
    /// [`write`](Answer::write) waits for room itself.
    async fn ready(&mut self) {}

    async fn nearly_sent(&mut self, _left: usize) {}

    async fn write(&mut self, bytes: Bytes) -> Result<()> {
        let mut packed = &bytes[..];
        if !self.is_started {
            let (kind, rest) = packed.split_first().context("an empty answer")?;
            if *kind == REPLY {
                self.reply = Some(serde_json::from_slice(rest)?);
                return Ok(());
            }
            ensure!(*kind == DOCUMENT, "an unknown kind of answer");
            self.is_started = true;
            let head = format!(
                "{}{}Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                self.head,
                self.packer.header()
            );
            self.send(head.as_bytes()).await?;
            packed = rest;
        }
        self.unpack(packed)?;
        let body = self.packer.take()?;
        self.send_chunk(&body).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_packing_that_the_browser_knows() {
        for (accepted, header) in [
            ("gzip, deflate, br, zstd", "zstd"),
            ("gzip, deflate, br", "gzip"),
            ("zstd;q=0, GZIP;q=0.5", "gzip"),
            ("br", ""),
            ("", ""),
        ] {
            let named = Packer::new(accepted).unwrap().header();
            assert!(named.contains(header), "{accepted}: {named}");
            assert_eq!(named.is_empty(), header.is_empty(), "{accepted}");
        }
    }
}
