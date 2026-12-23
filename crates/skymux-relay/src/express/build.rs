//! Loads a page and everything it shows, and assembles the document.

use super::html::{self, Page};
use super::pieces::Known;
use super::{browser, css, images, PageSink};
use crate::edge::OriginFetcher;
use bytes::Bytes;
use futures_util::StreamExt;
use skymux_net::{EgressPolicy, Head};
use skymux_proto::express::{ExpressReply, ExpressRequest};
use skymux_proto::EdgeRequest;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::Semaphore;
use tracing::debug;
use url::Url;

const PART_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT: &str = "text/html,application/xhtml+xml,image/webp,*/*;q=0.8";
const MAX_REDIRECTS: usize = 5;
/// For anything that came compressed. The relay's own limit holds for what is sent, and the home
/// pages of large news sites are over 4 MiB.
const MAX_UNPACKED_BYTES: usize = 8 * 1024 * 1024;
const MAX_STYLESHEETS: usize = 16;
/// Imports stand at the start of a stylesheet.
const IMPORT_SCAN_BYTES: usize = 8 * 1024;
const PARALLEL_FETCHES: usize = 8;
/// Wait for another preview before sending a full image, which on a slow link would delay it.
const PREVIEW_WAIT: Duration = Duration::from_millis(300);
const MAX_CSS_BYTES: usize = 1024 * 1024;
const RENDERED_TYPE: &str = "text/html; charset=utf-8";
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

#[derive(Clone)]
pub(super) struct Response {
    pub(super) status: u16,
    pub(super) head: Head,
    pub(super) body: Bytes,
}

impl Response {
    /// `None` when it is not a response, or its body unpacks to more than `max_bytes`.
    async fn parse(raw: &Bytes, max_bytes: usize) -> Option<Self> {
        let head = Head::parse(raw)?;
        let packed = raw.slice(head.body_start()..);
        let packing = head.header("content-encoding").unwrap_or("identity");
        let body = match &*packing.to_ascii_lowercase() {
            _ if packed.is_empty() => packed,
            "identity" | "" => packed,
            "gzip" | "x-gzip" => on_cpu(move || unpack(&packed, max_bytes)).await??,
            _ => return None,
        };
        Some(Self {
            status: head.status()?,
            head,
            body,
        })
    }

    fn header(&self, name: &str) -> &str {
        self.head.header(name).unwrap_or("")
    }
}

fn unpack(gzip: &[u8], max_bytes: usize) -> Option<Bytes> {
    let mut body = Vec::new();
    let limit = max_bytes as u64 + 1;
    let mut unpacked = flate2::read::MultiGzDecoder::new(gzip).take(limit);
    unpacked.read_to_end(&mut body).ok()?;
    (body.len() <= max_bytes).then(|| body.into())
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

/// Something a page's script asked for.
#[cfg(target_os = "linux")]
pub(super) struct BrowserRequest {
    pub(super) method: String,
    pub(super) url: Url,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

/// Loads the parts of one page. It sends no cookies and nothing else about the reader except what
/// the request names.
#[derive(Clone)]
pub(super) struct Loader {
    origin: OriginFetcher,
    headers: Vec<(String, String)>,
}

impl Loader {
    #[cfg(test)]
    pub(super) fn for_tests(origin: OriginFetcher) -> Self {
        let headers = vec![("User-Agent".to_string(), "Test Mobi".to_string())];
        Self { origin, headers }
    }

    /// Load `url`, following redirects. Returns the final URL, or a sentence for the reader.
    pub(super) async fn load(
        &self,
        mut url: Url,
        max_bytes: usize,
    ) -> Result<(Url, Response), String> {
        for _ in 0..=MAX_REDIRECTS {
            let headers = self.headers.clone();
            let resp = self.request("GET", &mut url, headers, Vec::new(), max_bytes);
            let resp = resp.await?;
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

    /// One request and its answer, which may be a redirect.
    async fn request(
        &self,
        method: &str,
        url: &mut Url,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        max_bytes: usize,
    ) -> Result<Response, String> {
        url.set_fragment(None);
        prefer_allowed_port(url, &self.origin.config.egress_policy);
        if self.origin.config.https_only && url.scheme() != "https" {
            return Err("The site is not encrypted, so SkyMux does not load it here.".to_string());
        }
        let req = EdgeRequest {
            method: method.to_string(),
            url: url.to_string(),
            headers,
            body,
        };
        let raw = self.origin.fetch_gzip(&req, max_bytes).await;
        // Here and below, reasons go without the address, which is the reader's business.
        let raw = raw.map_err(|(status, problem)| {
            debug!("part of a page did not load: {problem}");
            match status {
                403 => "The SkyMux server does not connect to that address.",
                504 => "The site took too long to answer.",
                _ => "The site could not be reached.",
            }
            .to_string()
        })?;
        let resp = Response::parse(&raw, max_bytes.min(MAX_UNPACKED_BYTES)).await;
        resp.ok_or("The site sent an unreadable answer.".to_string())
    }

    /// The same loader, limited to public addresses whatever the relay's settings allow. A page's
    /// scripts choose the address, read the answer and can send it on, so on a relay that may reach
    /// a private network, any website could otherwise read what is there.
    pub(super) fn for_scripts(&self) -> Self {
        let mut config = (*self.origin.config).clone();
        config.egress_policy = EgressPolicy {
            allow_loopback: false,
            allow_private: false,
            allowed_ports: config.egress_policy.allowed_ports,
        };
        let mut public = self.clone();
        public.origin.config = Arc::new(config);
        public
    }

    /// Load something the page can do without.
    async fn load_part(self, url: Url, max_bytes: usize) -> Option<Response> {
        let loaded = tokio::time::timeout(PART_TIMEOUT, self.load(url, max_bytes)).await;
        let (_, resp) = loaded.ok()?.ok()?;
        (resp.status == 200).then_some(resp)
    }
}

/// For the browser that runs a page's scripts.
#[cfg(target_os = "linux")]
impl Loader {
    /// Load something for a page's script. The relay adds nothing about the reader to it, and
    /// passes on no cookie, even one that the site itself has just set. A redirect goes to the
    /// browser, which asks again and knows what to leave out for another site.
    pub(super) async fn load_for_browser(self, wanted: BrowserRequest) -> Option<Response> {
        let mut headers = self.headers.clone();
        headers.extend(wanted.headers.into_iter().filter(|(name, _)| {
            let name = name.to_ascii_lowercase();
            let ours = [
                "cookie",
                "user-agent",
                "accept-language",
                "accept-encoding",
                "accept",
            ];
            let prefixes = ["x-skymux-", "sec-"];
            !ours.contains(&&*name) && !prefixes.iter().any(|p| name.starts_with(p))
        }));
        let mut url = wanted.url;
        let load = self.request(&wanted.method, &mut url, headers, wanted.body, usize::MAX);
        tokio::time::timeout(PART_TIMEOUT, load).await.ok()?.ok()
    }

    fn header(&self, name: &str) -> &str {
        let found = self.headers.iter().find(|(k, _)| k == name);
        found.map_or("", |(_, v)| v)
    }

    pub(super) fn user_agent(&self) -> &str {
        self.header("User-Agent")
    }

    pub(super) fn accept_language(&self) -> &str {
        self.header("Accept-Language")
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
    let previews = !req.is_for_later;
    let url = Url::parse(&req.url).map_err(|_| failed("That address is not valid."))?;
    let headers = [
        ("User-Agent", req.user_agent),
        ("Accept-Language", req.accept_language),
        // Some sites turn away requests without it.
        ("Accept", ACCEPT.to_string()),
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
        debug!("a page opens directly: {} {content_type}", resp.status);
        return Err(original);
    }
    let Some(mut page) = readable_page(url, resp, content_type, &loader).await else {
        return Err(original);
    };

    let slots = std::mem::take(&mut page.parts.images);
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
    // Scripts can make a page far larger than anything the relay would load.
    if !sink.has_room(text.len()) {
        return Err(original);
    }
    sink.push(text);
    sink.text_done();

    // They finish in any order, because each one names the slot it fills.
    let images = slots.into_iter().map(|slot| {
        let loaded = loader.clone().load_part(slot.url.clone(), usize::MAX);
        async move {
            let resp = loaded.await?;
            on_cpu(move || {
                let content_type = resp.header("content-type").to_ascii_lowercase();
                let image = images::shrink(&content_type, resp.body)?;
                let preview = image.preview.filter(|_| previews);
                Some((
                    preview.map(|p| p.into_style(&slot)),
                    image.full.into_style(&slot),
                ))
            })
            .await?
        }
    });
    let mut images = futures_util::stream::iter(images).buffer_unordered(PARALLEL_FETCHES);
    let mut full_images = VecDeque::new();
    loop {
        // A later rule wins, so an image replaces its preview.
        let style = match tokio::time::timeout(PREVIEW_WAIT, images.next()).await {
            Ok(Some(None)) => continue,
            Ok(Some(Some((Some(preview), full)))) => {
                full_images.push_back(full);
                preview
            }
            Ok(Some(Some((None, full)))) => full,
            // No more previews, or the next one takes long.
            ended => match full_images.pop_front() {
                Some(full) => full,
                None if ended.is_ok() => break,
                None => continue,
            },
        };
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

/// The page in a form that shows without scripts, or `None` when there is no such form.
pub(super) async fn readable_page(
    url: Url,
    resp: Response,
    content_type: String,
    loader: &Loader,
) -> Option<Page> {
    let (address, body) = (url.clone(), resp.body.clone());
    let plain = on_cpu(move || html::simplify(&body, &content_type, &address)).await??;
    let program = loader.origin.config.express_browser.clone();
    let Some(program) = program.filter(|_| plain.wants_scripts()) else {
        return (!plain.needs_scripts()).then_some(plain);
    };
    let rendered = browser::render(&program, &url, resp, &loader.for_scripts()).await;
    let finished = match rendered {
        Ok(rendered) => {
            let simplify =
                move || html::simplify(rendered.html.as_bytes(), RENDERED_TYPE, &rendered.url);
            on_cpu(simplify).await.flatten()
        }
        Err(e) => {
            debug!("a page's scripts could not be run: {e:#}");
            None
        }
    };
    let before = plain.text().all;
    let after = finished.as_ref().map(|page| page.text().all);
    debug!("scripts took a page from {before} characters to {after:?}");
    match finished {
        Some(page) if page.text().all >= plain.text().all && !page.is_empty() => Some(page),
        _ => (!plain.needs_scripts()).then_some(plain),
    }
}

/// In order, because later rules win over earlier ones.
async fn load_stylesheets(loader: &Loader, urls: Vec<Url>) -> Vec<Bytes> {
    let sheets = load_all(loader, urls).await;
    let imports = sheets.iter().map(|(url, body)| {
        let start = String::from_utf8_lossy(&body[..body.len().min(IMPORT_SCAN_BYTES)]);
        let imports = css::imports(&start);
        imports.iter().filter_map(|i| url.join(i).ok()).collect()
    });
    let imports: Vec<Vec<Url>> = imports.collect();
    let mut imported = load_all(loader, imports.concat()).await;
    let mut ordered = Vec::new();
    for ((_, body), imports) in sheets.into_iter().zip(imports) {
        // An imported stylesheet counts as standing before the one that asks for it.
        for url in imports {
            if let Some(at) = imported.iter().position(|(loaded, _)| *loaded == url) {
                ordered.push(imported.remove(at).1);
            }
        }
        ordered.push(body);
    }
    ordered
}

async fn load_all(loader: &Loader, urls: Vec<Url>) -> Vec<(Url, Bytes)> {
    let loads = urls.into_iter().take(MAX_STYLESHEETS).map(|url| {
        let load = loader.clone().load_part(url.clone(), MAX_CSS_BYTES);
        async move { Some((url, load.await?.body)) }
    });
    futures_util::stream::iter(loads)
        .buffered(PARALLEL_FETCHES)
        .filter_map(std::future::ready)
        .collect()
        .await
}

fn add_styles(page: &mut Page, stylesheets: &[Bytes]) {
    let inline = page.parts.inline_css.as_bytes();
    let mut css = String::new();
    let sheets = stylesheets.iter().map(|s| &s[..]).chain([inline]);
    let sheets: Vec<_> = sheets.map(String::from_utf8_lossy).collect();
    for sheet in &sheets {
        if css.len() + sheet.len() <= MAX_CSS_BYTES {
            css::prune(sheet, &page.parts.names, &mut css);
        }
    }
    for sheet in &sheets {
        css::add_keyframes(sheet, &mut css);
    }
    let css = css::drop_unused_variables(css, &String::from_utf8_lossy(&page.html));
    page.add_css(&css);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_is_unpacked_up_to_a_limit() {
        let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        packed.write_all(&[b'a'; 1000]).unwrap();
        let packed = packed.finish().unwrap();
        assert_eq!(unpack(&packed, 1000).unwrap(), [b'a'; 1000][..]);
        assert_eq!(unpack(&packed, 999), None);
        assert_eq!(unpack(b"not gzip", 1000), None);
        assert_eq!(unpack(&packed[..packed.len() / 2], 1000), None);
    }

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
