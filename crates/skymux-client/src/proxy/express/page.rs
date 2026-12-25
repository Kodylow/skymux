//! Unpacks a page from the relay, for the browser or to keep on this device.

use super::pictures::{Picture, Pictures};
use crate::saved::{SavedPage, StoredPiece, MAX_PAGE_BYTES};
use anyhow::{anyhow, bail, Result};
use skymux_proto::express::{piece_id, read_picture_piece, Piece, PieceReader, MAX_KNOWN_PIECES};
use std::cmp::Reverse;
use std::io::{ErrorKind, Write};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use url::Url;

/// Every page shares this address, so nothing in one may run, or load anything but the pictures
/// that this proxy fetches for it. Its forms can only ask this proxy for a search. `host` is the
/// proxy's own address as the browser knows it.
pub(super) fn page_head(host: &str) -> String {
    head(
        &format!("img-src data: http://{host}/picture; form-action http://{host}/find"),
        "allow-forms allow-top-navigation-by-user-activation",
    )
}

/// For a copy that anyone could have written. Its forms go nowhere, because one could ask for a
/// password.
pub(super) fn unchecked_head() -> String {
    head(
        "img-src data:; form-action 'none'",
        "allow-top-navigation-by-user-activation",
    )
}

fn head(sources: &str, sandbox: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nCache-Control: no-store\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Security-Policy: default-src 'none'; {sources}; \
         style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'; \
         sandbox {sandbox}\r\n\
         Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
    )
}
const CUT_SHORT: &str = "<p style=\"padding:12px 16px;font:15px/1.4 system-ui;background:#fff1d9;\
    color:#102742\">The connection dropped before the rest of this page arrived. \
    Reload to try again.</p>";

pub(super) const LINK: &str = "style=\"color:#102742;text-decoration:underline\"";

pub(super) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('"', "&quot;")
}

/// An address on the local proxy that is about the page at `url`.
pub(super) fn local_link(path: &str, url: &str) -> String {
    let url: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
    format!("{path}?url={url}")
}

/// A button that asks the proxy to do something, about the page at `url` if there is one.
pub(super) fn post_button(action: &str, url: &str, label: &str, name: &str) -> String {
    let (url, name) = (escape(url), escape(name));
    format!(
        "<form action=\"{action}\" method=\"post\"><input type=\"hidden\" name=\"url\" value=\"{url}\">\
         <button class=\"second\" aria-label=\"{name}\">{label}</button></form>"
    )
}

pub(super) fn describe_age(age: Duration) -> String {
    let minutes = age.as_secs() / 60;
    let (n, unit) = match minutes {
        0 => return "just now".to_string(),
        1..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    let s = if n == 1 { "" } else { "s" };
    format!("{n} {unit}{s} ago")
}

fn bar(url: &Url, start: &str, end: &str) -> String {
    let full = escape(url.as_str());
    format!(
        "<p style=\"margin:0;padding:12px 16px;font:15px/1.4 system-ui;background:#f0e8d6;color:#102742\">\
         {start} <a {LINK} href=\"{full}\">Open the full page</a>{end}</p>"
    )
}

/// The bar on a page that comes from the relay now.
pub(super) fn live_bar(url: &Url, can_save: bool) -> String {
    let save = escape(&local_link("/save", url.as_str()));
    let save = format!(" &nbsp; <a {LINK} href=\"{save}\">Save for the flight</a>");
    let start = "Express page, loaded without your sign-in.";
    bar(url, start, if can_save { &save } else { "" })
}

pub(super) fn saved_bar(url: &Url, info: &SavedPage) -> String {
    if info.is_unchecked {
        return bar(url, "From another device. Nobody has checked it.", "");
    }
    let age = describe_age(info.age());
    bar(url, &format!("Saved {age}, without your sign-in."), "")
}

/// Goes after a saved page that is already on the screen. Pages run no scripts, so this is how the
/// reader learns what became of the update.
pub(super) fn notice(text: &str, link: Option<(&str, &str)>) -> String {
    let link = link.map_or(String::new(), |(href, label)| {
        format!(" <a {LINK} href=\"{}\">{label}</a>", escape(href))
    });
    format!(
        "<p style=\"position:fixed;z-index:2147483647;left:0;right:0;bottom:0;margin:0;padding:12px 16px;\
         font:15px/1.4 system-ui;background:#fff1d9;color:#102742\">{text}{link}</p>"
    )
}

/// Send a page that is on this device.
pub(super) async fn send_stored(
    local: &mut TcpStream,
    head: String,
    pieces: &[StoredPiece],
    bar: &str,
) -> Result<()> {
    let mut page = head.into_bytes();
    for piece in pieces {
        page.extend_from_slice(piece.as_deref().unwrap_or(bar.as_bytes()));
    }
    Ok(local.write_all(&page).await?)
}

/// The pieces of an earlier copy that the relay need not send again.
#[derive(Default)]
pub(super) struct KnownPieces<'a>(Vec<&'a [u8]>);

impl<'a> KnownPieces<'a> {
    pub(super) fn new(pieces: &'a [StoredPiece]) -> Self {
        let mut known: Vec<_> = pieces.iter().flatten().map(Vec::as_slice).collect();
        // The large ones save the most.
        known.sort_by_key(|piece| Reverse(piece.len()));
        known.truncate(MAX_KNOWN_PIECES);
        Self(known)
    }

    /// Pieces that are already few and in order.
    pub(super) fn of(pieces: &'a [Arc<[u8]>]) -> Self {
        Self(pieces.iter().map(|piece| &piece[..]).collect())
    }

    fn ids(&self, page_id: &[u8; 16]) -> Vec<u64> {
        self.0
            .iter()
            .map(|piece| piece_id(page_id, piece))
            .collect()
    }
}

/// Told a page's text once the browser has all of it.
pub(super) type OnText = oneshot::Sender<Vec<StoredPiece>>;
/// The text of a page that nobody has opened yet.
pub(super) type EarlyText = Arc<Vec<StoredPiece>>;

/// The texts of several pages that nobody has opened yet.
pub(super) struct AheadPages {
    pub(super) addresses: Vec<String>,
    /// What the pictures will be called.
    pub(super) picture_key: [u8; 16],
    /// Gets each page that is here whole, with its place in `addresses`.
    pub(super) done: mpsc::UnboundedSender<(usize, Vec<StoredPiece>)>,
    /// How many went there.
    pub(super) count: usize,
    /// The next one so far.
    pub(super) text: Vec<StoredPiece>,
}

pub(super) enum Output<'a> {
    Browser {
        local: &'a mut TcpStream,
        head: String,
        bar: String,
        /// Where the page's pictures go.
        pictures: &'a Pictures,
        /// The pieces that went to the browser.
        seen: Vec<Vec<u8>>,
        /// The text of the page, if it was loaded before the reader asked for it.
        early: Option<EarlyText>,
        /// Told the text once the browser has all of it.
        on_text: Option<OnText>,
    },
    Keep(Vec<StoredPiece>),
    Ahead(AheadPages),
}

/// Unpacks a page and passes it on as it arrives.
pub(super) struct PageWriter<'a> {
    output: Output<'a>,
    known: KnownPieces<'a>,
    zstd: zstd::stream::write::Decoder<'static, Vec<u8>>,
    pieces: PieceReader,
    size: usize,
    /// Whether the browser has part of the page, so that nothing else can be sent instead.
    is_started: bool,
    /// Whether only pictures are still to come.
    has_all_text: bool,
}

impl<'a> PageWriter<'a> {
    pub(super) fn new(output: Output<'a>, known: KnownPieces<'a>) -> Result<Self> {
        Ok(Self {
            output,
            known,
            zstd: zstd::stream::write::Decoder::new(Vec::new())?,
            pieces: PieceReader::default(),
            size: 0,
            is_started: false,
            has_all_text: false,
        })
    }

    pub(super) fn pictures(&self) -> Option<&'a Pictures> {
        match self.output {
            Output::Browser { pictures, .. } => Some(pictures),
            Output::Keep(_) | Output::Ahead(..) => None,
        }
    }

    pub(super) fn picture_key(&self) -> Option<[u8; 16]> {
        match self.output {
            Output::Browser { pictures, .. } => pictures.key(),
            Output::Ahead(ref pages) => Some(pages.picture_key),
            Output::Keep(_) => None,
        }
    }

    /// Show the text that is here already, so that only pictures are still to come.
    pub(super) async fn show_early(&mut self) -> Result<()> {
        let Output::Browser {
            local,
            head,
            bar,
            early: Some(early),
            seen,
            ..
        } = &mut self.output
        else {
            return Ok(());
        };
        send_stored(local, std::mem::take(head), early, bar).await?;
        seen.extend(early.iter().flatten().cloned());
        (self.is_started, self.has_all_text) = (true, true);
        self.tell_text();
        Ok(())
    }

    /// The browser has all the text.
    pub(super) fn tell_text(&mut self) {
        if let Output::Browser { seen, on_text, .. } = &mut self.output {
            if let Some(on_text) = on_text.take() {
                // Nobody may want it.
                let _ = on_text.send(seen.iter().cloned().map(Some).collect());
            }
        }
    }

    /// Returns once a reader who has all the text goes elsewhere. Until then, nothing is written
    /// that would show it.
    pub(super) async fn reader_left(&self) {
        let Output::Browser { local, .. } = &self.output else {
            return std::future::pending().await;
        };
        if !self.has_all_text {
            return std::future::pending().await;
        }
        while local.readable().await.is_ok() {
            match local.try_read(&mut [0; 512]) {
                Ok(1..) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                _ => return,
            }
        }
    }

    /// What the request `page_id` calls the pieces that the relay need not send.
    pub(super) fn known_ids(&self, page_id: &[u8; 16]) -> Vec<u64> {
        self.known.ids(page_id)
    }

    /// The pages that nobody has asked for yet, if these are such.
    pub(super) fn ahead(&self) -> Vec<String> {
        match &self.output {
            Output::Ahead(pages) => pages.addresses.clone(),
            Output::Browser { .. } | Output::Keep(_) => Vec::new(),
        }
    }

    /// Whether the page goes to this device's storage instead of a browser.
    pub(super) fn is_kept(&self) -> bool {
        matches!(self.output, Output::Keep(_))
    }

    pub(super) async fn add(&mut self, compressed: &[u8]) -> Result<()> {
        // Small steps, so the cap also bounds what one frame can unpack to.
        for part in compressed.chunks(1024) {
            self.zstd.write_all(part)?;
            self.pass_on().await?;
        }
        // Without this, zstd holds back the end of what has arrived.
        self.zstd.flush()?;
        self.pass_on().await
    }

    async fn pass_on(&mut self) -> Result<()> {
        self.grow(self.zstd.get_ref().len())?;
        self.pieces.add(self.zstd.get_mut());
        self.zstd.get_mut().clear();
        let pieces = self.pieces.take();
        for piece in pieces.map_err(|_| anyhow!("malformed express page"))? {
            let content = match piece {
                Piece::New(content) => Some(content),
                Piece::Known(place) => {
                    let known = self.known.0.get(place);
                    let known = known.ok_or_else(|| anyhow!("unknown piece in express page"))?;
                    let known = known.to_vec();
                    // Naming one large piece again and again must not fill the memory either.
                    self.grow(known.len())?;
                    Some(known)
                }
                Piece::Bar => None,
                Piece::EndOf(place) => {
                    let Output::Ahead(pages) = &mut self.output else {
                        bail!("several pages where one was wanted");
                    };
                    pages.count += 1;
                    if pages.count > pages.addresses.len() {
                        bail!("more pages than were wanted");
                    }
                    // Fails only if nobody wants them any more, which ends this too.
                    let _ = pages.done.send((place, std::mem::take(&mut pages.text)));
                    continue;
                }
            };
            match &mut self.output {
                Output::Browser {
                    local,
                    head,
                    bar,
                    pictures,
                    seen,
                    early,
                    ..
                } => {
                    let picture = content.as_deref().and_then(read_picture_piece);
                    if let Some((name, picture)) = picture {
                        pictures.add(name, Picture::read(picture));
                        if !std::mem::replace(&mut self.has_all_text, true) {
                            self.tell_text();
                        }
                        if let Output::Browser { seen, .. } = &mut self.output {
                            seen.extend(content);
                        }
                        continue;
                    }
                    if early.is_some() {
                        // The reader has this text, or one from a few minutes ago.
                        continue;
                    }
                    if !std::mem::replace(&mut self.is_started, true) {
                        local.write_all(head.as_bytes()).await?;
                    }
                    local
                        .write_all(content.as_deref().unwrap_or(bar.as_bytes()))
                        .await?;
                    seen.extend(content);
                }
                Output::Keep(kept) => kept.push(content),
                Output::Ahead(pages) => pages.text.push(content),
            }
        }
        Ok(())
    }

    fn grow(&mut self, by: usize) -> Result<()> {
        self.size += by;
        if self.size > MAX_PAGE_BYTES {
            bail!("express page too large");
        }
        Ok(())
    }

    /// Tell a reader who has part of the page that the rest is not coming. Returns whether there
    /// was such a reader.
    pub(super) async fn cut_short(&mut self) -> Result<bool> {
        if let Output::Browser { local, .. } = &mut self.output {
            if self.is_started && !self.has_all_text {
                local.write_all(CUT_SHORT.as_bytes()).await?;
            }
        }
        Ok(self.is_started)
    }

    /// What went to the browser, whether or not the page arrived whole.
    pub(super) fn into_seen(self) -> Vec<Vec<u8>> {
        match self.output {
            Output::Browser { seen, .. } => seen,
            Output::Keep(_) | Output::Ahead(..) => Vec::new(),
        }
    }

    /// The whole page, when it was to be kept.
    pub(super) fn into_kept(self) -> Option<Vec<StoredPiece>> {
        match self.output {
            Output::Keep(kept) if self.pieces.is_empty() && !kept.is_empty() => Some(kept),
            _ => None,
        }
    }
}

/// The text a reader sees, without tags and styles.
fn visible_text(pieces: &[StoredPiece]) -> Vec<u8> {
    let html = pieces.iter().flatten().flatten().copied();
    let html: Vec<u8> = html.collect();
    let mut rest = &html[..];
    let mut text = Vec::new();
    while let Some(at) = rest.iter().position(|b| *b == b'<') {
        text.extend_from_slice(&rest[..at]);
        rest = &rest[at..];
        let is_style = rest
            .get(..6)
            .is_some_and(|t| t.eq_ignore_ascii_case(b"<style"));
        let end: &[u8] = if is_style { b"</style>" } else { b">" };
        let at = rest.windows(end.len()).position(|w| w == end);
        rest = at.map_or(&[], |at| &rest[at + end.len()..]);
    }
    text.extend_from_slice(rest);
    text
}

/// Whether the piece is a style that holds an image, as the relay writes them.
fn is_image(piece: &[u8]) -> bool {
    let start = &piece[..piece.len().min(200)];
    let slot = b".skymux-i";
    start.starts_with(b"<style>") && start.windows(slot.len()).any(|w| w == slot)
}

/// Whether a reader would see a difference: other text, or an image that was not there.
pub(super) fn looks_different(old: &[StoredPiece], new: &[StoredPiece]) -> bool {
    let new_image = |piece: &&StoredPiece| piece.as_deref().is_some_and(is_image);
    let mut new_images = new.iter().filter(new_image);
    new_images.any(|image| !old.contains(image)) || visible_text(old) != visible_text(new)
}

pub(super) fn redirect(to: &Url) -> String {
    format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changes_a_reader_would_see_count() {
        let page = |parts: &[&str]| -> Vec<StoredPiece> {
            let piece = |p: &&str| Some(p.as_bytes().to_vec());
            parts.iter().map(piece).collect()
        };
        let old = page(&[
            "<style>a{b:c}</style><p id=1>Hi",
            " all</p>",
            "<style>.skymux-i1{}</style>",
        ]);
        let same = page(&[
            "<style>d{}</style><p id=2>Hi all</p>",
            "<style>.skymux-i1{}</style>",
        ]);
        assert!(!looks_different(&old, &same));
        assert!(looks_different(&old, &page(&["<p>Hi you</p>"])));
        assert!(looks_different(
            &old,
            &page(&["<p>Hi all</p>", "<style>.skymux-i2{}</style>"])
        ));
    }

    #[test]
    fn ages_read_naturally() {
        let age = |secs| describe_age(Duration::from_secs(secs));
        assert_eq!(age(59), "just now");
        assert_eq!(age(60), "1 minute ago");
        assert_eq!(age(7200), "2 hours ago");
        assert_eq!(age(90_000), "1 day ago");
    }

    #[tokio::test]
    async fn a_reference_to_an_unknown_piece_is_an_error() {
        let mut wire = Vec::new();
        skymux_proto::express::write_known_piece(1, &mut wire);
        let wire = zstd::encode_all(&wire[..], 0).unwrap();
        let old = [Some(b"x".to_vec())];
        let mut page = PageWriter::new(Output::Keep(Vec::new()), KnownPieces::new(&old)).unwrap();
        assert!(page.add(&wire).await.is_err());
    }
}
