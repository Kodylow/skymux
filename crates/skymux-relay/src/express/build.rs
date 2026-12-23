//! Loads a page and everything it shows, and assembles the document.

use super::html::{self, Page};
use super::pieces::Known;
use super::{css, images, PageSink};
use crate::edge::OriginFetcher;
use bytes::Bytes;
use futures_util::StreamExt;
use skymux_net::EgressPolicy;
use skymux_proto::express::{ExpressReply, ExpressRequest};
use skymux_proto::EdgeRequest;
use std::io::Write;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::Semaphore;
use url::Url;

const PART_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REDIRECTS: usize = 5;
const MAX_STYLESHEETS: usize = 16;
const PARALLEL_FETCHES: usize = 8;
const MAX_CSS_BYTES: usize = 1024 * 1024;
/// Text that compresses well costs the relay little and saves satellite time.
const ZSTD_LEVEL: i32 = 12;

/// Page work that keeps a core busy. Holding it to the number of cores leaves the async workers,
/// which carry everyone's traffic, their share of the machine.
static CPU: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    Arc::new(Semaphore::new(cores))
});

async fn on_cpu<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let permit = CPU.clone().acquire_owned().await.ok()?;
    let task = tokio::task::spawn_blocking(move || {
        // Held by the work itself, which goes on even if the page is given up.
        let _permit = permit;
        work()
    });
    task.await.ok()
}

struct Response {
    status: u16,
    head: String,
    body: Bytes,
}

impl Response {
    fn parse(raw: &Bytes) -> Option<Self> {
        let end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = String::from_utf8_lossy(&raw[..end]).into_owned();
        Some(Self {
            status: head.get(9..12)?.parse().ok()?,
            body: raw.slice(end + 4..),
            head,
        })
    }

    fn header(&self, name: &str) -> &str {
        let mut lines = self.head.lines().skip(1).filter_map(|l| l.split_once(':'));
        lines
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            .map_or("", |(_, v)| v.trim())
    }
}

/// Ask for the `https` version when the relay may not connect to port 80, as most may not. Nearly
/// every site has one, and the only other choice is no page.
fn prefer_allowed_port(url: &mut Url, policy: &EgressPolicy) {
    let ports = policy.allowed_ports.as_ref();
    let blocked = ports.is_some_and(|ports| !ports.contains(&80));
    if blocked && url.scheme() == "http" && url.port().is_none() {
        // Both are web schemes, so this cannot fail.
        let _ = url.set_scheme("https");
    }
}

/// Loads the parts of one page. It sends no cookies and nothing else about the reader except what
/// the request names.
#[derive(Clone)]
struct Loader {
    origin: OriginFetcher,
    headers: Vec<(String, String)>,
}

impl Loader {
    /// Load `url`, following redirects. Returns the final URL, or a sentence for the reader.
    async fn load(&self, mut url: Url, max_bytes: usize) -> Result<(Url, Response), String> {
        for _ in 0..=MAX_REDIRECTS {
            url.set_fragment(None);
            prefer_allowed_port(&mut url, &self.origin.config.egress_policy);
            let req = EdgeRequest {
                method: "GET".to_string(),
                url: url.to_string(),
                headers: self.headers.clone(),
                body: Vec::new(),
            };
            let raw = self.origin.fetch(&req, max_bytes).await;
            let raw = raw.map_err(|(status, _)| {
                match status {
                    403 => "The SkyMux server does not connect to that address.",
                    504 => "The site took too long to answer.",
                    _ => "The site could not be reached.",
                }
                .to_string()
            })?;
            let resp = Response::parse(&raw).ok_or("The site sent an unreadable answer.")?;
            let to = resp.header("location");
            if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) || to.is_empty() {
                return Ok((url, resp));
            }
            url = url
                .join(to)
                .map_err(|_| "The site redirected to an invalid address.")?;
        }
        Err("The site redirected too many times.".to_string())
    }

    /// Load something the page can do without.
    async fn load_part(self, url: Url, max_bytes: usize) -> Option<Response> {
        let loaded = tokio::time::timeout(PART_TIMEOUT, self.load(url, max_bytes)).await;
        let (_, resp) = loaded.ok()?.ok()?;
        (resp.status == 200).then_some(resp)
    }
}

/// Compresses the document as one stream, handing over whatever is ready at each flush.
struct Compressor(zstd::stream::write::Encoder<'static, Vec<u8>>);

impl Compressor {
    fn new() -> std::io::Result<Self> {
        zstd::stream::write::Encoder::new(Vec::new(), ZSTD_LEVEL).map(Self)
    }

    fn add(&mut self, content: &[u8]) -> std::io::Result<Vec<u8>> {
        self.0.write_all(content)?;
        self.0.flush()?;
        Ok(std::mem::take(self.0.get_mut()))
    }
}

/// Build the page into `sink`. An error is the reply to send instead of a document.
pub(super) async fn build(
    req: ExpressRequest,
    origin: OriginFetcher,
    sink: &PageSink,
) -> Result<(), ExpressReply> {
    let failed = |reason: &str| ExpressReply::Failed {
        reason: reason.to_string(),
    };
    let known = Arc::new(Known::new(&req));
    let url = Url::parse(&req.url).map_err(|_| failed("That address is not valid."))?;
    let headers = [
        ("User-Agent", req.user_agent),
        ("Accept-Language", req.accept_language),
    ];
    let loader = Loader {
        origin,
        headers: headers
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    };
    let (url, resp) = loader.load(url, usize::MAX).await.map_err(|e| failed(&e))?;
    let original = ExpressReply::OpenOriginal {
        url: url.to_string(),
    };
    let content_type = resp.header("content-type").to_ascii_lowercase();
    if resp.status != 200 || !content_type.contains("html") {
        return Err(original);
    }
    let base = url.clone();
    let page = on_cpu(move || {
        html::simplify(&resp.body, &content_type, &base).filter(|page| !page.needs_scripts())
    });
    let Some(Some(mut page)) = page.await else {
        return Err(original);
    };

    let image_urls = std::mem::take(&mut page.parts.images);
    let stylesheets = std::mem::take(&mut page.parts.stylesheets);
    let stylesheets = load_stylesheets(&loader, stylesheets).await;
    let text_known = known.clone();
    let compressed = on_cpu(move || {
        add_styles(&mut page, &stylesheets);
        let mut out = Compressor::new()?;
        let mut pieces = Vec::new();
        text_known.write_page(&page.html, &mut pieces);
        let text = out.add(&pieces)?;
        std::io::Result::Ok((out, text))
    });
    let Some(Ok((mut out, text))) = compressed.await else {
        return Err(failed("The SkyMux server could not prepare this page."));
    };
    sink.push(text);
    sink.text_done();

    // They finish in any order, because each one names the slot it fills.
    let images = image_urls.into_iter().map(|url| {
        let slot = html::slot_class(&url);
        let loaded = loader.clone().load_part(url, usize::MAX);
        async move {
            let resp = loaded.await?;
            on_cpu(move || {
                let content_type = resp.header("content-type").to_ascii_lowercase();
                Some(images::shrink(&content_type, resp.body)?.into_style(&slot))
            })
            .await?
        }
    });
    let mut images = futures_util::stream::iter(images).buffer_unordered(PARALLEL_FETCHES);
    while let Some(image) = images.next().await {
        let Some(style) = image else { continue };
        let mut piece = Vec::new();
        known.write(style.as_bytes(), &mut piece);
        match out.add(&piece) {
            Ok(bytes) if sink.has_room(bytes.len()) => sink.push(bytes),
            // Full. What is there is a complete page with some images missing.
            _ => return Ok(()),
        }
    }
    if let Ok(end) = out.0.finish() {
        sink.push(end);
    }
    Ok(())
}

/// In order, because later rules win over earlier ones.
async fn load_stylesheets(loader: &Loader, urls: Vec<Url>) -> Vec<Bytes> {
    let loads = urls
        .into_iter()
        .take(MAX_STYLESHEETS)
        .map(|url| loader.clone().load_part(url, MAX_CSS_BYTES));
    futures_util::stream::iter(loads)
        .buffered(PARALLEL_FETCHES)
        .filter_map(|sheet| std::future::ready(sheet.map(|s| s.body)))
        .collect()
        .await
}

fn add_styles(page: &mut Page, stylesheets: &[Bytes]) {
    let inline = page.parts.inline_css.as_bytes();
    let mut css = String::new();
    for sheet in stylesheets.iter().map(|s| &s[..]).chain([inline]) {
        if css.len() + sheet.len() <= MAX_CSS_BYTES {
            css::prune(&String::from_utf8_lossy(sheet), &page.parts.names, &mut css);
        }
    }
    page.add_css(&css);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_is_upgraded_only_where_port_80_is_closed() {
        let asked = |url: &str, allowed_ports: Option<Vec<u16>>| {
            let mut url = Url::parse(url).unwrap();
            let policy = EgressPolicy {
                allowed_ports,
                ..EgressPolicy::default()
            };
            prefer_allowed_port(&mut url, &policy);
            url.to_string()
        };
        assert_eq!(asked("http://a.b/c", Some(vec![443])), "https://a.b/c");
        assert_eq!(asked("http://a.b/c", Some(vec![80, 443])), "http://a.b/c");
        assert_eq!(asked("http://a.b/c", None), "http://a.b/c");
        assert_eq!(asked("http://a.b:81/c", Some(vec![443])), "http://a.b:81/c");
    }
}
