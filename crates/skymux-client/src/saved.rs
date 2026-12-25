//! Pages the reader saved to open later, such as in a plane without Wi-Fi.
//!
//! Each page is one file: a line of JSON about it, then the page as the relay sends it, a zstd
//! stream of pieces. Files are replaced whole, so one can be listed or removed while another part
//! of the app, or another process, saves the same page.

use ring::digest::{digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use skymux_proto::express::{write_bar, write_new_piece, Piece, PieceReader};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Most pages that someone can ask for. Those that SkyMux packs by itself have their own limit.
const MAX_PAGES: usize = 100;
/// Most unchecked pages from other devices, so that nobody else can use up the reader's own places.
const MAX_UNCHECKED: usize = 50;
/// Longest first line of a file: an address and a title.
const MAX_INFO_BYTES: u64 = 64 * 1024;
const MAX_TITLE_CHARS: usize = 200;
/// How far into a page its title is looked for.
const MAX_HEAD_BYTES: usize = 256 * 1024;
/// Cap on an unpacked page, on disk or from the relay, so that neither can fill the memory.
pub(crate) const MAX_PAGE_BYTES: usize = 24 * 1024 * 1024;
const EXTENSION: &str = "page";
/// A page that did not open and was kept is news. After this it is only in the way.
const KEPT_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_KEPT: usize = 50;

/// What a page may take up in memory, checked while it is unpacked.
struct Limits {
    bytes: usize,
    pieces: usize,
}

/// For pages that the relay sent, which has limits of its own.
const OWN: Limits = Limits {
    bytes: MAX_PAGE_BYTES * 2,
    pieces: usize::MAX,
};
/// For pages that anyone could have written. An iPhone ends the part of the app that reads them when
/// it takes about 50 MB. The relay cuts text into pieces of about 2 KB.
const UNCHECKED: Limits = Limits {
    bytes: 8 * 1024 * 1024,
    pieces: 5000,
};
/// A sender could ask for a larger window, which zstd keeps in memory.
const MAX_WINDOW_LOG: u32 = 23;

/// Why a page is on this device, the strongest reason first. A page that someone asked for stays until they remove it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageKind {
    /// Someone picked it, so SkyMux keeps it current.
    #[default]
    Picked,
    /// Someone asked for it once, when it could not load.
    Later,
    /// It did not open for lack of a connection, and SkyMux loaded it afterwards. It leaves by
    /// itself.
    Kept,
    /// SkyMux packed it, because someone opens the site often.
    Visited,
    /// SkyMux packed it, because a page that it keeps current links there.
    Linked,
}

impl PageKind {
    pub(crate) fn is_packed(self) -> bool {
        matches!(self, Self::Linked | Self::Visited)
    }

    /// Whether it stays until someone removes it.
    pub(crate) fn is_asked_for(self) -> bool {
        matches!(self, Self::Picked | Self::Later)
    }
}

/// The folder that holds saved pages.
#[derive(Debug, Clone)]
pub struct SavedPages {
    dir: PathBuf,
    is_listed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPage {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub kind: PageKind,
    /// When the page was last known to be current, in seconds since 1970.
    pub saved_at: u64,
    /// The copy came from another device, and the relay has not confirmed what is in it.
    #[serde(default)]
    pub is_unchecked: bool,
    /// Space it takes on this device.
    #[serde(skip_deserializing)]
    pub bytes: u64,
}

/// A saved page and what its reader should know about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PageCopy {
    pub html: String,
    /// As in [`SavedPage`].
    pub saved_at: u64,
    /// As in [`SavedPage`]. Whoever sent it could have written anything.
    pub is_unchecked: bool,
}

impl SavedPage {
    pub(crate) fn age(&self) -> Duration {
        Duration::from_secs(now().saturating_sub(self.saved_at))
    }

    fn has_expired(&self) -> bool {
        self.kind == PageKind::Kept && self.age() > KEPT_FOR
    }
}

/// In seconds since 1970.
pub(crate) fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs()
}

/// A piece of a page on this device. `None` is the place of the client's bar.
pub(crate) type StoredPiece = Option<Vec<u8>>;

impl SavedPages {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            is_listed: true,
        }
    }

    /// Keep the list off the local web page. Any app on a phone can open that page, and the list
    /// says what its owner reads.
    pub fn unlisted(mut self) -> Self {
        self.is_listed = false;
        self
    }

    pub(crate) fn is_listed(&self) -> bool {
        self.is_listed
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, url: &str) -> PathBuf {
        let hash = digest(&SHA256, url.as_bytes());
        let name: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        self.dir.join(name).with_extension(EXTENSION)
    }

    fn files(&self) -> io::Result<Vec<PathBuf>> {
        let entries = match fs::read_dir(&self.dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let files = entries.filter_map(|entry| Some(entry.ok()?.path()));
        let is_page = |path: &PathBuf| path.extension().is_some_and(|e| e == EXTENSION);
        Ok(files.filter(is_page).collect())
    }

    /// Every saved page, newest first. Skips damaged files, and removes kept pages that are too old.
    pub fn list(&self) -> io::Result<Vec<SavedPage>> {
        let files = self.files()?;
        let mut pages: Vec<_> = files
            .iter()
            .filter_map(|path| Some(open(path).ok()?.0))
            .collect();
        pages.retain(|page| !page.has_expired() || self.remove(&page.url).is_err());
        pages.sort_by(|a, b| (b.saved_at, &a.url).cmp(&(a.saved_at, &b.url)));
        Ok(pages)
    }

    /// Returns whether the page was there.
    pub fn remove(&self, url: &str) -> io::Result<bool> {
        match fs::remove_file(self.path(url)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            removed => removed.map(|()| true),
        }
    }

    /// Whether the page can be opened without a connection.
    pub(crate) fn contains(&self, url: &str) -> bool {
        self.path(url).exists()
    }

    pub(crate) fn is_full(&self) -> bool {
        let is_own = |page: &&SavedPage| page.kind.is_asked_for() && !page.is_unchecked;
        self.list()
            .is_ok_and(|pages| pages.iter().filter(is_own).count() >= MAX_PAGES)
    }

    /// How many more pages from other devices fit.
    pub(crate) fn room_for_unchecked(&self) -> io::Result<usize> {
        let pages = self.list()?;
        let unchecked = pages.iter().filter(|page| page.is_unchecked).count();
        Ok(MAX_UNCHECKED.saturating_sub(unchecked))
    }

    /// Remove the oldest kept pages when there are too many, and all that are too old.
    pub(crate) fn drop_old_kept(&self) -> io::Result<()> {
        let pages = self.list()?.into_iter();
        let kept = pages.filter(|page| page.kind == PageKind::Kept);
        for page in kept.skip(MAX_KEPT) {
            self.remove(&page.url)?;
        }
        Ok(())
    }

    /// The whole page, for an app that shows it without the engine.
    pub fn copy(&self, url: &str) -> Option<PageCopy> {
        let (info, pieces) = self.load(url)?;
        if info.has_expired() {
            let _ = self.remove(url);
            return None;
        }
        let html = pieces.into_iter().flatten().collect::<Vec<_>>().concat();
        Some(PageCopy {
            html: String::from_utf8_lossy(&html).into_owned(),
            saved_at: info.saved_at,
            is_unchecked: info.is_unchecked,
        })
    }

    /// `None` when the page is not saved or its file is damaged.
    pub(crate) fn load(&self, url: &str) -> Option<(SavedPage, Vec<StoredPiece>)> {
        let (info, file) = open(&self.path(url)).ok()?;
        let limits = if info.is_unchecked { &UNCHECKED } else { &OWN };
        Some((info, unpack(file, limits)?))
    }

    /// The page as it is on disk. `None` when it is not saved.
    pub(crate) fn load_packed(&self, url: &str) -> Option<(SavedPage, Vec<u8>)> {
        let (info, mut file) = open(&self.path(url)).ok()?;
        let mut packed = Vec::new();
        file.read_to_end(&mut packed).ok()?;
        Some((info, packed))
    }

    /// Save the page as current from now on, replacing an earlier copy.
    pub(crate) fn store(
        &self,
        url: &str,
        kind: PageKind,
        pieces: &[StoredPiece],
    ) -> io::Result<()> {
        let mut unpacked = Vec::new();
        for piece in pieces {
            match piece {
                Some(content) => write_new_piece(content, &mut unpacked),
                None => write_bar(&mut unpacked),
            }
        }
        self.write(
            SavedPage {
                url: url.to_string(),
                title: title(pieces).unwrap_or_else(|| url.to_string()),
                kind,
                saved_at: now(),
                is_unchecked: false,
                bytes: 0,
            },
            &zstd::encode_all(&unpacked[..], 0)?,
        )
    }

    /// Save a copy that another device sent, which it says was current at `saved_at`. Returns
    /// whether `packed` is a page.
    pub(crate) fn store_unchecked(
        &self,
        url: &str,
        saved_at: u64,
        packed: &[u8],
    ) -> io::Result<bool> {
        let pieces = unpack(packed, &UNCHECKED);
        // The relay always leaves one place for the client's bar.
        let has_one_bar =
            |pieces: &Vec<_>| pieces.iter().filter(|p| Option::is_none(p)).count() == 1;
        let Some(pieces) = pieces.filter(has_one_bar) else {
            return Ok(false);
        };
        let title = title(&pieces).unwrap_or_else(|| url.to_string());
        drop(pieces);
        self.write(
            SavedPage {
                url: url.to_string(),
                title,
                kind: PageKind::Picked,
                saved_at: saved_at.min(now()),
                is_unchecked: true,
                bytes: 0,
            },
            packed,
        )?;
        Ok(true)
    }

    fn write(&self, info: SavedPage, packed: &[u8]) -> io::Result<()> {
        let mut content = serde_json::to_vec(&info)?;
        content.push(b'\n');
        content.extend_from_slice(packed);
        self.replace(&self.path(&info.url), &content)
    }

    /// Replace a file in the folder whole, so that nobody ever reads half of it.
    pub(crate) fn replace(&self, path: &Path, content: &[u8]) -> io::Result<()> {
        create_private_dir(&self.dir)?;
        let mut unique = [0; 8];
        if SystemRandom::new().fill(&mut unique).is_err() {
            return Err(io::Error::other("no random numbers available"));
        }
        let temp = self
            .dir
            .join(format!("{:016x}.new", u64::from_ne_bytes(unique)));
        let written = write_private(&temp, content);
        let saved = written.and_then(|()| fs::rename(&temp, path));
        if saved.is_err() {
            let _ = fs::remove_file(&temp);
        }
        saved
    }
}

/// The pieces of a page as it is on disk. `None` when it is damaged or too large.
fn unpack(packed: impl BufRead, limits: &Limits) -> Option<Vec<StoredPiece>> {
    let mut page = zstd::stream::read::Decoder::with_buffer(packed).ok()?;
    page.window_log_max(MAX_WINDOW_LOG).ok()?;
    let mut reader = PieceReader::default();
    let mut pieces = Vec::new();
    let mut size = 0;
    let mut part = [0; 16 * 1024];
    loop {
        let read = page.read(&mut part).ok()?;
        if read == 0 {
            return reader.is_empty().then_some(pieces);
        }
        size += read;
        reader.add(&part[..read]);
        for piece in reader.take().ok()? {
            pieces.push(match piece {
                Piece::New(content) => Some(content),
                Piece::Bar => None,
                // A saved page has nothing to refer to.
                Piece::Known(_) | Piece::EndOf(_) => return None,
            });
        }
        if size > limits.bytes || pieces.len() > limits.pieces {
            return None;
        }
    }
}

/// Read what is known about the page at `path`, leaving the page itself to be read.
fn open(path: &Path) -> io::Result<(SavedPage, BufReader<File>)> {
    let file = File::open(path)?;
    let bytes = file.metadata()?.len();
    let mut file = BufReader::new(file);
    let mut line = Vec::new();
    (&mut file)
        .take(MAX_INFO_BYTES)
        .read_until(b'\n', &mut line)?;
    let info = serde_json::from_slice::<SavedPage>(&line)?;
    Ok((SavedPage { bytes, ..info }, file))
}

/// Which pages someone saved is nobody else's business on a shared computer.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn write_private(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(content)?;
    // Without this a crash just after the rename could leave an empty page.
    file.sync_all()
}

fn find(text: &str, tag: &str) -> Option<usize> {
    text.as_bytes()
        .windows(tag.len())
        .position(|w| w.eq_ignore_ascii_case(tag.as_bytes()))
}

/// The page's title as plain text.
fn title(pieces: &[StoredPiece]) -> Option<String> {
    // The head comes before the bar.
    let head = pieces.iter().map_while(Option::as_deref);
    let head: Vec<u8> = head.flatten().take(MAX_HEAD_BYTES).copied().collect();
    let head = String::from_utf8_lossy(&head);
    let after = &head[find(&head, "<title")?..];
    let text = &after[after.find('>')? + 1..];
    let text = unescape(&text[..find(text, "</title")?]);
    let words: Vec<_> = text.split_whitespace().collect();
    let title: String = words.join(" ").chars().take(MAX_TITLE_CHARS).collect();
    (!title.is_empty()).then_some(title)
}

/// Turn the character references that titles use into the characters.
fn unescape(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let known = rest.split_once(';').and_then(|(name, after)| {
            let number = name.strip_prefix('#');
            let character = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                "ndash" => '–',
                "mdash" => '—',
                "lsquo" => '‘',
                "rsquo" => '’',
                "ldquo" => '“',
                "rdquo" => '”',
                "hellip" => '…',
                _ => char::from_u32(match number?.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => number?.parse().ok()?,
                })?,
            };
            Some((character, after))
        });
        match known {
            Some((character, after)) => {
                out.push(character);
                rest = after;
            }
            None => out.push('&'),
        }
    }
    out + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> SavedPages {
        let dir = format!("skymux-saved-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(dir);
        let _ = fs::remove_dir_all(&dir);
        SavedPages::new(dir)
    }

    #[test]
    fn pages_are_kept_listed_replaced_and_removed() {
        let saved = folder("keep");
        assert_eq!(saved.list().unwrap(), []);
        let page = |text: &str| {
            let head = b"<head><TITLE lang=en>\n Caf&eacute; &amp; &#x2615; </title>".to_vec();
            vec![Some(head), None, Some(text.as_bytes().to_vec())]
        };
        saved
            .store("https://a.b/", PageKind::Picked, &page("one"))
            .unwrap();
        saved
            .store("https://a.b/", PageKind::Picked, &page("two"))
            .unwrap();
        saved
            .store("https://c.d/", PageKind::Picked, &[None])
            .unwrap();

        let (info, pieces) = saved.load("https://a.b/").unwrap();
        assert_eq!(info.title, "Caf&eacute; & ☕");
        assert!(info.age() < Duration::from_secs(60) && info.bytes > 0);
        assert_eq!(pieces, page("two"));
        let titles: Vec<_> = saved.list().unwrap().into_iter().map(|p| p.title).collect();
        assert_eq!(titles.len(), 2);
        assert!(titles.contains(&"https://c.d/".to_string()));

        assert!(saved.remove("https://a.b/").unwrap());
        assert!(!saved.remove("https://a.b/").unwrap());
        assert!(saved.load("https://a.b/").is_none());
        fs::remove_dir_all(&saved.dir).unwrap();
    }

    #[test]
    fn kept_pages_leave_by_themselves() {
        let saved = folder("kept");
        let store = |url: &str, kind| saved.store(url, kind, &[None]).unwrap();
        store("https://a.b/old", PageKind::Kept);
        store("https://a.b/asked", PageKind::Later);
        for url in ["https://a.b/old", "https://a.b/asked"] {
            let path = saved.path(url);
            let content = fs::read(&path).unwrap();
            let line = content.iter().position(|b| *b == b'\n').unwrap();
            let mut info: SavedPage = serde_json::from_slice(&content[..line]).unwrap();
            info.saved_at -= KEPT_FOR.as_secs() + 60;
            let mut old = serde_json::to_vec(&info).unwrap();
            old.extend_from_slice(&content[line..]);
            fs::write(&path, old).unwrap();
        }
        for n in 0..=MAX_KEPT {
            store(&format!("https://a.b/{n}"), PageKind::Kept);
        }
        assert_eq!(saved.copy("https://a.b/old"), None, "nothing else runs");
        assert!(!saved.contains("https://a.b/old"));
        saved.drop_old_kept().unwrap();
        assert!(saved.contains("https://a.b/asked"));
        assert_eq!(saved.list().unwrap().len(), MAX_KEPT + 1);
        fs::remove_dir_all(&saved.dir).unwrap();
    }

    #[test]
    fn a_damaged_file_counts_as_not_saved() {
        let saved = folder("damaged");
        saved
            .store("https://a.b/", PageKind::Picked, &[Some(vec![7; 9000])])
            .unwrap();
        let path = saved.path("https://a.b/");
        let whole = fs::read(&path).unwrap();
        for length in [0, 10, whole.len() - 3] {
            fs::write(&path, &whole[..length]).unwrap();
            assert!(saved.load("https://a.b/").is_none(), "{length}");
        }
        fs::remove_dir_all(&saved.dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_can_read_saved_pages() {
        use std::os::unix::fs::PermissionsExt;
        let saved = folder("private");
        saved
            .store("https://a.b/", PageKind::Picked, &[None])
            .unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&saved.dir), 0o700);
        assert_eq!(mode(&saved.path("https://a.b/")), 0o600);
        fs::remove_dir_all(&saved.dir).unwrap();
    }
}
