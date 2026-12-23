//! Serves the apps from the website itself.
//!
//! A download from GitHub needs fresh connections to two more hosts, about 5 seconds on a
//! 600 ms link before the first byte. The browser already has a connection to this server, so
//! from here the file starts after one round trip. GitHub stays the source and the fallback.

use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use rustls_pki_types::ServerName;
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
const CHUNK_BYTES: usize = 64 * 1024;
const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);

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

/// Answers `/download/...`. Returns `false`, having written nothing, for any other request.
pub(crate) async fn serve(
    tcp: &mut TcpStream,
    method: &str,
    path: &str,
    headers: &[(String, String)],
) -> bool {
    let Some(name) = path.strip_prefix("/download/") else {
        return false;
    };
    let Some(download) = [&ANDROID, &MAC].into_iter().find(|d| d.name == name) else {
        return false;
    };
    if method != "GET" && method != "HEAD" {
        return false;
    }
    let slot = SLOTS.try_acquire();
    let file = if slot.is_ok() {
        let loading = Arc::clone(download);
        // Spawned, so the copy still completes when this visitor stops waiting.
        let loading = tokio::spawn(async move { loading.load().await });
        timeout(FIRST_COPY_WAIT, loading)
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
    } else {
        None
    };
    // A failed write means the visitor left; their browser resumes or retries.
    let _ = match file {
        Some(file) => write_file(tcp, method, headers, download, &file).await,
        None => write_redirect(tcp, &download.github_url()).await,
    };
    true
}

async fn write_redirect(tcp: &mut (impl AsyncWrite + Unpin), location: &str) -> Result<()> {
    let head = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    Ok(tcp.write_all(head.as_bytes()).await?)
}

async fn write_file(
    tcp: &mut (impl AsyncWrite + Unpin),
    method: &str,
    headers: &[(String, String)],
    download: &Download,
    file: &File,
) -> Result<()> {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let size = file.bytes.len();
    // Only resume the same file: after an update the browser must start again.
    let same_file = header("if-range").is_none_or(|etag| etag == file.etag);
    let wanted = match header("range").filter(|_| same_file) {
        Some(value) => parse_range(value, size),
        None => Wanted::All,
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
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {}\r\nContent-Disposition: attachment; filename=\"{}\"\r\n\
         Content-Length: {}\r\n{content_range}Accept-Ranges: bytes\r\nETag: {}\r\n\
         Cache-Control: public, max-age=600\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        download.content_type,
        download.name,
        range.len(),
        file.etag,
    );
    tcp.write_all(head.as_bytes()).await?;
    if method == "HEAD" {
        return Ok(());
    }
    for chunk in file.bytes[range].chunks(CHUNK_BYTES) {
        timeout(CHUNK_TIMEOUT, tcp.write_all(chunk)).await??;
    }
    Ok(())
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
        let mut tls = TlsConnector::from(tls_config()).connect(name, tcp).await?;
        match get(&mut tls, host, path).await? {
            Answer::File(bytes) => return Ok(bytes),
            Answer::Redirect(location) => url = location,
        }
    }
    bail!("too many redirects")
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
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
    let head_end = loop {
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        ensure!(raw.len() < MAX_HEAD_BYTES, "HTTP header is too long");
        ensure!(stream.read_buf(&mut raw).await? > 0, "no HTTP header");
    };
    let head = std::str::from_utf8(&raw[..head_end])?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .context("no HTTP status")?;
    let header = |name: &str| {
        lines.clone().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    };
    match status {
        "200" => {
            let length: usize = header("content-length").context("no length")?.parse()?;
            ensure!(
                (1..=MAX_FILE_BYTES).contains(&length),
                "bad length {length}"
            );
            let mut file = raw.split_off(head_end + 4);
            ensure!(file.len() <= length, "more data than promised");
            let have = file.len();
            file.resize(length, 0);
            // Stops at the promised length, because the file host may keep the connection open.
            stream.read_exact(&mut file[have..]).await?;
            Ok(Answer::File(file.into()))
        }
        "301" | "302" | "303" | "307" | "308" => {
            let location = header("location").context("redirect without an address")?;
            Ok(Answer::Redirect(location.to_string()))
        }
        other => bail!("GitHub answered {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "skymux-android.apk";

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    async fn answer(method: &str, request: &[(&str, &str)], file: &File) -> String {
        let download = Download::new(NAME, "x.apk", "application/octet-stream");
        let mut out = Vec::new();
        write_file(&mut out, method, &headers(request), &download, file)
            .await
            .unwrap();
        String::from_utf8(out).unwrap()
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

    #[tokio::test]
    async fn an_interrupted_download_resumes_only_if_the_file_is_the_same() {
        let file = File::new(Bytes::from_static(b"0123456789"));
        let whole = answer("GET", &[], &file).await;
        assert!(whole.starts_with("HTTP/1.1 200 OK"));
        assert!(whole.contains("filename=\"skymux-android.apk\""));
        assert!(whole.ends_with("\r\n\r\n0123456789"));

        let rest = [("range", "bytes=6-"), ("if-range", file.etag.as_str())];
        let resumed = answer("GET", &rest, &file).await;
        assert!(resumed.starts_with("HTTP/1.1 206 "));
        assert!(resumed.contains("Content-Range: bytes 6-9/10\r\n"));
        assert!(resumed.ends_with("\r\n\r\n6789"));

        let updated = File::new(Bytes::from_static(b"abcdefghij"));
        let restarted = answer("GET", &rest, &updated).await;
        assert!(restarted.starts_with("HTTP/1.1 200 OK"));
        assert!(restarted.ends_with("abcdefghij"));

        let head = answer("HEAD", &[], &file).await;
        assert!(head.contains("Content-Length: 10\r\n"));
        assert!(head.ends_with("\r\n\r\n"));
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

        let mut out = Vec::new();
        write_redirect(&mut out, &download.github_url())
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.starts_with("HTTP/1.1 302 Found\r\nLocation: https://github.com/Kodylow/skymux/")
        );
    }
}
