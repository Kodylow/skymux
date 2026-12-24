//! Saved pages in one file, for a device nearby that gets it over AirDrop, Quick Share or a cable.
//!
//! The file starts with [`START`]. Each page follows as a line of JSON about it and then the page
//! as it is on disk. Nothing in the file is believed: whoever sent it could have changed a page, so
//! a copy from it stays marked as unchecked until the relay has loaded the same page. The relay
//! then sends only the pieces that differ.

use super::save::read_page_address;
use crate::saved::{unpack, SavedPages};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Read, Write};

const START: &[u8] = b"SKYMUX PAGES\n";
/// Longest line about a page: an address and two numbers.
const MAX_LINE_BYTES: u64 = 64 * 1024;
/// Most that one page may take in a file. The relay sends at most half of that.
const MAX_PACKED_BYTES: u64 = 8 * 1024 * 1024;
/// Most pages read from one file, those that are left out included.
const MAX_PAGES: usize = 200;
/// Largest file that is read at once.
pub(super) const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;

/// What the file says about a page. Not why it was saved, which is its owner's business.
#[derive(Serialize, Deserialize)]
struct SentPage {
    url: String,
    saved_at: u64,
    bytes: u64,
}

/// What became of the pages in a file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ReceivedPages {
    pub added: usize,
    /// This device had them, and kept its own copy.
    pub had: usize,
    /// There was no room for them, or they were damaged.
    pub left_out: usize,
}

/// Write saved pages into one file for another device: the page at `url`, or all that someone asked
/// for. Never all that SkyMux packed by itself, because those show which sites are opened often.
/// Pages that would make the file too large to read are left out. If there is no page, that is an
/// error, and nothing is written.
pub fn send_pages(saved: &SavedPages, url: Option<&str>, file: &mut impl Write) -> io::Result<()> {
    let mut pages = saved.list()?;
    pages.retain(|page| url.map_or(!page.kind.is_packed(), |url| page.url == url));
    let mut size = 0;
    // One page in memory at a time, because an iPhone gives the part of the app that keeps pages
    // little of it.
    for page in pages {
        // It may have been removed just now.
        let Some((info, packed)) = saved.load_packed(&page.url) else {
            continue;
        };
        let sent = SentPage {
            url: info.url,
            saved_at: info.saved_at,
            bytes: packed.len() as u64,
        };
        let mut line = serde_json::to_vec(&sent)?;
        line.push(b'\n');
        let start = if size == 0 { START } else { b"" };
        let more = start.len() + line.len() + packed.len();
        if size + more <= MAX_FILE_BYTES {
            for part in [start, &line, &packed] {
                file.write_all(part)?;
            }
            size += more;
        }
    }
    if size == 0 {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no such page"));
    }
    file.flush()
}

/// Keep the pages in a file from another device, as unchecked. An error if it holds no pages or
/// this device could not store them.
pub fn receive_pages(saved: &SavedPages, file: impl BufRead) -> io::Result<ReceivedPages> {
    let mut file = file.take(MAX_FILE_BYTES as u64);
    let mut start = Vec::new();
    (&mut file)
        .take(START.len() as u64)
        .read_to_end(&mut start)?;
    if start != START {
        let problem = "this file does not hold SkyMux pages";
        return Err(io::Error::new(io::ErrorKind::InvalidData, problem));
    }
    let mut received = ReceivedPages::default();
    for _ in 0..MAX_PAGES {
        let mut line = Vec::new();
        (&mut file)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut line)?;
        if line.is_empty() {
            break;
        }
        let page = serde_json::from_slice::<SentPage>(&line).ok();
        let Some(page) = page.filter(|page| page.bytes <= MAX_PACKED_BYTES) else {
            received.left_out += 1;
            break;
        };
        let mut packed = Vec::new();
        (&mut file).take(page.bytes).read_to_end(&mut packed)?;
        // One that SkyMux would not save itself could never be checked.
        let is_page = read_page_address(&page.url).is_some_and(|url| url == page.url);
        if is_page && saved.contains(&page.url) {
            received.had += 1;
            continue;
        }
        match unpack(&packed[..]) {
            Some(pieces) if is_page && !saved.is_full() => {
                saved.store_unchecked(&page.url, page.saved_at, &pieces)?;
                received.added += 1;
            }
            _ => received.left_out += 1,
        }
    }
    Ok(received)
}

/// The file in a form that a browser sent with one file field.
pub(super) fn file_in_form(form: &[u8]) -> Option<&[u8]> {
    let find = |bytes: &[u8], end: &[u8]| bytes.windows(end.len()).position(|w| w == end);
    let boundary = &form[..find(form, b"\r\n")?];
    let start = find(form, b"\r\n\r\n")? + 4;
    let end = [b"\r\n", boundary, b"--"].concat();
    // From the end, because a file could hold anything.
    let tail = form.len().checked_sub(end.len() + 2)?;
    (tail >= start && form[tail..].starts_with(&end)).then(|| &form[start..tail])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saved::PageKind;

    fn folder(name: &str) -> SavedPages {
        let dir = format!("skymux-send-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(dir);
        let _ = std::fs::remove_dir_all(&dir);
        SavedPages::new(dir)
    }

    fn sent(saved: &SavedPages, url: Option<&str>) -> io::Result<Vec<u8>> {
        let mut file = Vec::new();
        send_pages(saved, url, &mut file).map(|()| file)
    }

    fn page(text: &str) -> Vec<Option<Vec<u8>>> {
        let head = b"<title>T</title>".to_vec();
        vec![Some(head), None, Some(text.as_bytes().to_vec())]
    }

    #[test]
    fn pages_arrive_unchecked_and_say_nothing_about_their_owner() {
        let (mine, theirs) = (folder("mine"), folder("theirs"));
        let store = |s: &SavedPages, url, kind, text| s.store(url, kind, &page(text)).unwrap();
        store(&mine, "https://a.b/", PageKind::Picked, "mine");
        store(&mine, "https://c.d/", PageKind::Later, "late");
        store(&mine, "https://often.b/", PageKind::Visited, "often");
        store(&theirs, "https://a.b/", PageKind::Picked, "theirs");

        let file = sent(&mine, None).unwrap();
        let text = String::from_utf8_lossy(&file);
        assert!(!text.contains("often.b") && !text.contains("kind"));
        let received = receive_pages(&theirs, &file[..]).unwrap();
        let expected = ReceivedPages {
            added: 1,
            had: 1,
            left_out: 0,
        };
        assert_eq!(received, expected);
        let (info, pieces) = theirs.load("https://c.d/").unwrap();
        assert!(info.is_unchecked && info.kind == PageKind::Picked);
        assert_eq!(pieces, page("late"));
        let (info, pieces) = theirs.load("https://a.b/").unwrap();
        assert!(!info.is_unchecked, "a received copy replaced this device's");
        assert_eq!(pieces, page("theirs"));

        assert!(sent(&mine, Some("https://often.b/")).is_ok());
        assert!(sent(&mine, Some("https://no.b/")).is_err());
        for saved in [mine, theirs] {
            std::fs::remove_dir_all(saved.dir()).unwrap();
        }
    }

    #[test]
    fn bad_files_are_refused_without_harm() {
        let (mine, theirs) = (folder("bad-mine"), folder("bad-theirs"));
        mine.store("https://a.b/", PageKind::Picked, &page("x"))
            .unwrap();
        let file = sent(&mine, None).unwrap();
        assert!(receive_pages(&theirs, &b"%PDF"[..]).is_err());
        for length in START.len() + 1..file.len() {
            let received = receive_pages(&theirs, &file[..length]).unwrap();
            assert_eq!((received.added, received.left_out), (0, 1), "{length}");
        }
        let packed = mine.load_packed("https://a.b/").unwrap().1;
        for (url, bytes) in [
            ("https://a.b/reset?token=1", packed.len() as u64),
            ("file:///etc/passwd", packed.len() as u64),
            ("A.b", packed.len() as u64),
            ("https://a.b/", u64::MAX),
        ] {
            let page = SentPage {
                url: url.to_string(),
                saved_at: u64::MAX,
                bytes,
            };
            let line = serde_json::to_vec(&page).unwrap();
            let file = [START, &line, b"\n", &packed].concat();
            let received = receive_pages(&theirs, &file[..]).unwrap();
            assert_eq!((received.added, received.left_out), (0, 1), "{url}");
        }
        assert_eq!(theirs.list().unwrap(), []);
        std::fs::remove_dir_all(mine.dir()).unwrap();
    }

    #[test]
    fn a_file_is_found_in_a_form() {
        let form = |file: &str| {
            format!(
                "--x\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\n{file}\r\n--x--\r\n"
            )
        };
        for file in ["", "abc", "\r\n--x\r\n\r\n--x--\r\n"] {
            let form = form(file);
            assert_eq!(file_in_form(form.as_bytes()), Some(file.as_bytes()));
        }
        for bad in [
            "",
            "\r\n",
            "--x\r\n\r\n",
            "--x\r\n\r\nabc",
            "--x\r\n--x--\r\n",
        ] {
            assert_eq!(file_in_form(bad.as_bytes()), None, "{bad:?}");
        }
    }
}
