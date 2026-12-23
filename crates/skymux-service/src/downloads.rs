//! Serves the apps from the website itself.
//!
//! A download from GitHub needs fresh connections to two more hosts, about 5 seconds on a
//! 600 ms link before the first byte. The browser already has a connection to this server, so
//! from here the file starts after one round trip. GitHub stays the source and the fallback.

use crate::public_tls;
use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use rustls_pki_types::ServerName;
use skymux_net::Head;
use skymux_relay::{HttpRequest, HttpResponse};
use std::ops::Range;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Semaphore};
use tokio::time::{timeout, Instant};
use tokio_rustls::TlsConnector;
use tracing::warn;

/// The release that the website offers.
const RELEASE: &str = "/Kodylow/skymux/releases/download/v0.6.8";
const MAX_FILE_BYTES: usize = 32 * 1024 * 1024;
const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_REDIRECTS: usize = 3;
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a tap waits for the first copy to arrive before going to GitHub instead.
const FIRST_COPY_WAIT: Duration = Duration::from_secs(4);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(60);
/// Downloads share the relay's connection limit with people's tunnels, so they get a part of it.
static SLOTS: Semaphore = Semaphore::const_new(64);

static ANDROID: LazyLock<Arc<Download>> = LazyLock::new(|| {
    Download::new(
        "skymux-android.apk",
        "skymux-v0.6.8-android-release.apk",
        "application/vnd.android.package-archive",
    )
});
static MAC: LazyLock<Arc<Download>> = LazyLock::new(|| {
    Download::new(
        "skymux-macos-arm64.zip",
        "skymux-v0.6.8-macos-arm64.zip",
        "application/zip",
    )
});

struct Download {
    /// Name on this site and on the visitor's device.
    name: &'static str,
    release_file: &'static str,
    content_type: &'static str,
    copy: Mutex<LocalCopy>,
}

#[derive(Default)]
struct LocalCopy {
    file: Option<File>,
    failed_at: Option<Instant>,
}

#[derive(Clone)]
struct File {
    bytes: Bytes,
    etag: String,
}

impl File {
    fn new(bytes: Bytes) -> Self {
        let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
        let hex: String = digest.as_ref()[..12]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Self {
            bytes,
            etag: format!("\"{hex}\""),
        }
    }
}

impl Download {
    fn new(
        name: &'static str,
        release_file: &'static str,
        content_type: &'static str,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            release_file,
            content_type,
            copy: Mutex::default(),
        })
    }

    fn github_url(&self) -> String {
        format!("https://github.com{RELEASE}/{}", self.release_file)
    }

    /// The file, fetched once however many people ask at the same time.
    async fn load(&self) -> Option<File> {
        let mut copy = self.copy.lock().await;
        if copy.file.is_some()
            || copy
                .failed_at
                .is_some_and(|at| at.elapsed() < RETRY_AFTER_FAILURE)
        {
            return copy.file.clone();
        }
        let fetched = timeout(FETCH_TIMEOUT, fetch(&self.github_url())).await;
        match fetched.context("timed out").and_then(|result| result) {
            Ok(bytes) => copy.file = Some(File::new(bytes)),
            Err(error) => {
                warn!(file = self.name, %error, "could not copy a download from GitHub");
                copy.failed_at = Some(Instant::now());
            }
        }
        copy.file.clone()
    }
}

/// Fetch the file this visitor will want while they are still reading the page.
pub(crate) fn warm(user_agent: &str) {
    let download = if user_agent.contains("Android") {
        &ANDROID
    } else if user_agent.contains("Macintosh") {
        &MAC
    } else {
        return;
    };
    let download = Arc::clone(download);
    tokio::spawn(async move { download.load().await });
}

/// Use the same release on the preview gateway, which does not serve app binaries.
pub fn preview_download(path: &str) -> Option<String> {
    let name = path.strip_prefix("/download/")?;
    [&ANDROID, &MAC]
        .into_iter()
        .find(|download| download.name == name)
        .map(|download| download.github_url())
}

/// Answers `/download/...`.
pub(crate) async fn respond(request: &HttpRequest) -> Option<HttpResponse> {
    let name = request.path.strip_prefix("/download/")?;
    let download = [&ANDROID, &MAC].into_iter().find(|d| d.name == name)?;
    if !request.is_read() {
        return None;
    }
    let Ok(slot) = SLOTS.try_acquire() else {
        return Some(redirect(&download.github_url()));
    };
    let loading = Arc::clone(download);
    // Spawned, so the copy still completes when this visitor stops waiting.
    let loading = tokio::spawn(async move { loading.load().await });
    let file = timeout(FIRST_COPY_WAIT, loading)
        .await
        .ok()
        .and_then(Result::ok)
        .flatten();
    Some(match file {
        Some(file) => {
            let mut answer = file_response(request, download, &file);
            answer.hold = Some(Box::new(slot));
            answer
        }
        None => redirect(&download.github_url()),
    })
}

fn redirect(location: &str) -> HttpResponse {
    let mut answer = HttpResponse::uncached("302 Found", "text/plain", "");
    answer
        .headers
        .push_str(&format!("Location: {location}\r\n"));
    answer
}

fn file_response(request: &HttpRequest, download: &Download, file: &File) -> HttpResponse {
    let size = file.bytes.len();
    // Only resume the same file: after an update the browser must start again.
    let if_range = request.header("if-range");
    let same_file = if_range.is_empty() || if_range == file.etag;
    let wanted = match request.header("range") {
        "" => Wanted::All,
        range if same_file => parse_range(range, size),
        _ => Wanted::All,
    };
    let (status, range, content_range) = match wanted {
        Wanted::All => ("200 OK", 0..size, String::new()),
        Wanted::Part(part) => {
            let line = format!(
                "Content-Range: bytes {}-{}/{size}\r\n",
                part.start,
                part.end - 1
            );
            ("206 Partial Content", part, line)
        }
        Wanted::Nothing => (
            "416 Range Not Satisfiable",
            0..0,
            format!("Content-Range: bytes */{size}\r\n"),
        ),
    };
    HttpResponse {
        status,
        content_type: download.content_type,
        headers: format!(
            "Content-Disposition: attachment; filename=\"{}\"\r\n{content_range}\
             Accept-Ranges: bytes\r\nETag: {}\r\nCache-Control: public, max-age=600\r\n",
            download.name, file.etag,
        ),
        body: file.bytes.slice(range),
        hold: None,
    }
}

#[derive(Debug, PartialEq)]
enum Wanted {
    All,
    Part(Range<usize>),
    /// The range starts past the end of the file.
    Nothing,
}

/// Reads a `Range` header. Several ranges or bad syntax get the whole file, as HTTP allows.
fn parse_range(value: &str, size: usize) -> Wanted {
    let Some((first, last)) = value
        .strip_prefix("bytes=")
        .and_then(|range| range.split_once('-'))
    else {
        return Wanted::All;
    };
    let range = match (first.parse::<usize>(), last.parse::<usize>()) {
        (Ok(first), Ok(last)) if first <= last => first..last.saturating_add(1).min(size),
        (Ok(first), Err(_)) if last.is_empty() => first..size,
        (Err(_), Ok(count)) if first.is_empty() => size.saturating_sub(count)..size,
        _ => return Wanted::All,
    };
    if range.is_empty() {
        Wanted::Nothing
    } else {
        Wanted::Part(range)
    }
}

/// Download `url`, following GitHub's redirect to its file host.
async fn fetch(url: &str) -> Result<Bytes> {
    let mut url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let rest = url
            .strip_prefix("https://")
            .context("not an https address")?;
        let (host, path) = rest.split_once('/').context("address has no path")?;
        let tcp = TcpStream::connect((host, 443)).await?;
        let name = ServerName::try_from(host.to_string())?;
        let mut tls = TlsConnector::from(Arc::new(public_tls::client_config()))
            .connect(name, tcp)
            .await?;
        match get(&mut tls, host, path).await? {
            Answer::File(bytes) => return Ok(bytes),
            Answer::Redirect(location) => url = location,
        }
    }
    bail!("too many redirects")
}

#[derive(Debug)]
enum Answer {
    File(Bytes),
    Redirect(String),
}

async fn get<S>(stream: &mut S, host: &str, path: &str) -> Result<Answer>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // HTTP/1.0, so the body is never chunked.
    let request = format!(
        "GET /{path} HTTP/1.0\r\nHost: {host}\r\nUser-Agent: skymux-relay\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    let mut raw = Vec::with_capacity(MAX_HEAD_BYTES);
    let head = loop {
        if let Some(head) = Head::parse(&raw) {
            break head;
        }
        ensure!(raw.len() < MAX_HEAD_BYTES, "HTTP header is too long");
        ensure!(stream.read_buf(&mut raw).await? > 0, "no HTTP header");
    };
    match head.status().context("no HTTP status")? {
        200 => {
            let length: usize = head
                .header("content-length")
                .context("no length")?
                .parse()?;
            ensure!(
                (1..=MAX_FILE_BYTES).contains(&length),
                "bad length {length}"
            );
            let mut file = raw.split_off(head.body_start());
            ensure!(file.len() <= length, "more data than promised");
            let have = file.len();
            file.resize(length, 0);
            // Stops at the promised length, because the file host may keep the connection open.
            stream.read_exact(&mut file[have..]).await?;
            Ok(Answer::File(file.into()))
        }
        301 | 302 | 303 | 307 | 308 => {
            let location = head
                .header("location")
                .context("redirect without an address")?;
            Ok(Answer::Redirect(location.to_string()))
        }
        other => bail!("GitHub answered {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "skymux-android.apk";

    fn answer(request: &[(&str, &str)], file: &File) -> HttpResponse {
        let request = HttpRequest {
            peer: std::net::Ipv4Addr::LOCALHOST.into(),
            method: "GET".to_string(),
            path: format!("/download/{NAME}"),
            headers: request
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: Vec::new(),
        };
        let download = Download::new(NAME, "x.apk", "application/octet-stream");
        file_response(&request, &download, file)
    }

    async fn github_says(answer: &str) -> Result<Answer> {
        let (mut ours, mut theirs) = tokio::io::duplex(4096);
        theirs.write_all(answer.as_bytes()).await.unwrap();
        theirs.shutdown().await.unwrap();
        get(&mut ours, "github.com", "file").await
    }

    #[test]
    fn the_landing_page_links_to_files_that_exist_here() {
        let landing = include_str!("landing.html");
        for download in [&ANDROID, &MAC] {
            let link = format!("href=\"/download/{}\"", download.name);
            assert!(landing.contains(&link), "{link}");
        }
    }

    #[test]
    fn ranges_follow_the_http_rules() {
        assert_eq!(parse_range("bytes=0-3", 10), Wanted::Part(0..4));
        assert_eq!(parse_range("bytes=4-", 10), Wanted::Part(4..10));
        assert_eq!(parse_range("bytes=4-99", 10), Wanted::Part(4..10));
        assert_eq!(parse_range("bytes=-3", 10), Wanted::Part(7..10));
        assert_eq!(parse_range("bytes=-99", 10), Wanted::Part(0..10));
        assert_eq!(parse_range("bytes=10-", 10), Wanted::Nothing);
        assert_eq!(parse_range("bytes=-0", 10), Wanted::Nothing);
        for whole in ["bytes=5-2", "bytes=0-1,4-5", "bytes=-", "items=0-1", ""] {
            assert_eq!(parse_range(whole, 10), Wanted::All, "{whole}");
        }
        let max = format!("bytes=0-{}", usize::MAX);
        assert_eq!(parse_range(&max, 10), Wanted::Part(0..10));
    }

    #[test]
    fn an_interrupted_download_resumes_only_if_the_file_is_the_same() {
        let file = File::new(Bytes::from_static(b"0123456789"));
        let whole = answer(&[], &file);
        assert_eq!(whole.status, "200 OK");
        assert!(whole.headers.contains("filename=\"skymux-android.apk\""));
        assert_eq!(&whole.body[..], b"0123456789");

        let rest = [("range", "bytes=6-"), ("if-range", file.etag.as_str())];
        let resumed = answer(&rest, &file);
        assert_eq!(resumed.status, "206 Partial Content");
        assert!(resumed.headers.contains("Content-Range: bytes 6-9/10\r\n"));
        assert_eq!(&resumed.body[..], b"6789");

        let updated = File::new(Bytes::from_static(b"abcdefghij"));
        let restarted = answer(&rest, &updated);
        assert_eq!(restarted.status, "200 OK");
        assert_eq!(&restarted.body[..], b"abcdefghij");
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_is_complete_even_if_the_host_keeps_the_connection_open() {
        let (mut ours, mut theirs) = tokio::io::duplex(4096);
        theirs
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nfile")
            .await
            .unwrap();
        let answer = timeout(FETCH_TIMEOUT, get(&mut ours, "github.com", "file")).await;
        assert!(matches!(answer.unwrap().unwrap(), Answer::File(f) if &f[..] == b"file"));
    }

    #[tokio::test]
    async fn a_short_or_missing_file_is_never_offered() {
        let moved = github_says("HTTP/1.1 302 Found\r\nLocation: https://a.test/b\r\n\r\n").await;
        assert!(matches!(moved.unwrap(), Answer::Redirect(to) if to == "https://a.test/b"));
        for bad in [
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nfile",
            "HTTP/1.1 200 OK\r\n\r\nfile",
            "HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\n\r\nfile",
            "",
        ] {
            assert!(github_says(bad).await.is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn visitors_go_to_github_while_there_is_no_copy() {
        let download = Download::new(NAME, "x.apk", "application/octet-stream");
        download.copy.lock().await.failed_at = Some(Instant::now());
        assert!(download.load().await.is_none());

        let answer = redirect(&download.github_url());
        assert_eq!(answer.status, "302 Found");
        assert!(answer
            .headers
            .contains("Location: https://github.com/Kodylow/skymux/"));
    }
}
