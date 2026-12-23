//! Loads a page and everything it shows, and assembles the document.

use super::cpu::on_cpu;
use super::html::{self, Page};
use super::loader::{Loader, Response};
use super::pieces::Known;
use super::sink::PageSink;
use super::{browser, css, images};
use crate::edge::OriginFetcher;
use bytes::Bytes;
use futures_util::StreamExt;
use skymux_proto::express::{picture_address, ExpressReply, ExpressRequest};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tracing::debug;
use url::Url;

const ACCEPT: &str = "text/html,application/xhtml+xml,image/webp,*/*;q=0.8";
/// Pictures being loaded at once, for everyone.
const MAX_PICTURES: usize = 64;
const MAX_STYLESHEETS: usize = 16;
/// Imports stand at the start of a stylesheet.
const IMPORT_SCAN_BYTES: usize = 8 * 1024;
const PARALLEL_FETCHES: usize = 8;
/// Wait for another preview before sending a full image, which on a slow link would delay it.
const PREVIEW_WAIT: Duration = Duration::from_millis(300);
/// Room for a picture that has not been asked for yet, so that the ones below it stay off the
/// screen. A picture's own shape replaces this once it is there.
const UNLOADED_CSS: &str = "img[loading=lazy]{aspect-ratio:auto 3/2}";
const MAX_CSS_BYTES: usize = 1024 * 1024;
const RENDERED_TYPE: &str = "text/html; charset=utf-8";
/// Text that compresses well costs the relay little and saves satellite time.
const ZSTD_LEVEL: i32 = 12;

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
    let page = readable_page(url, resp, content_type, &loader, req.picture_key).await;
    let Some(mut page) = page.filter(|page| !page.is_sign_in()) else {
        return Err(original);
    };

    let mut slots = std::mem::take(&mut page.parts.images);
    if let Some(key) = req.picture_key {
        let backgrounds = slots.iter().filter(|slot| slot.background).map(|slot| {
            let address = picture_address(&key, slot.url.as_str());
            format!(".skymux-b{}{{background-image:url({address})}}", slot.id())
        });
        let named = slots.iter().filter(|slot| slot.background);
        page.parts
            .names
            .extend(named.map(|slot| format!("skymux-b{}", slot.id())));
        page.parts.inline_css += &(backgrounds.collect::<String>() + UNLOADED_CSS);
        slots.clear();
    }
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

/// One picture that a browser asked for, after its type and a line break.
pub(super) async fn picture(req: ExpressRequest, origin: OriginFetcher) -> Option<Vec<u8>> {
    static BUSY: Semaphore = Semaphore::const_new(MAX_PICTURES);
    let _place = BUSY.acquire().await.ok()?;
    let url = Url::parse(&req.url).ok()?;
    let headers = [
        ("User-Agent", req.user_agent),
        ("Accept-Language", req.accept_language),
    ];
    let headers = headers.into_iter().filter(|(_, v)| !v.is_empty());
    let loader = Loader {
        origin,
        headers: headers.map(|(k, v)| (k.to_string(), v)).collect(),
    };
    let resp = loader.load_part(url, usize::MAX).await?;
    on_cpu(move || {
        let content_type = resp.header("content-type").to_ascii_lowercase();
        Some(images::shrink(&content_type, resp.body)?.full.into_answer())
    })
    .await?
}

/// The page in a form that shows without scripts, or `None` when there is no such form.
pub(super) async fn readable_page(
    url: Url,
    resp: Response,
    content_type: String,
    loader: &Loader,
    picture_key: Option<[u8; 16]>,
) -> Option<Page> {
    let (address, body) = (url.clone(), resp.body.clone());
    let mut plain =
        on_cpu(move || html::simplify(&body, &content_type, &address, picture_key.as_ref()))
            .await??;
    let program = loader.origin.config.express_browser.clone();
    let Some(program) = program.filter(|_| plain.wants_scripts()) else {
        return (!plain.needs_scripts()).then_some(plain);
    };
    let rendered = browser::render(&program, &url, resp, &loader.for_scripts()).await;
    let finished = match rendered {
        Ok(rendered) => {
            let simplify = move || {
                let html = rendered.html.as_bytes();
                html::simplify(html, RENDERED_TYPE, &rendered.url, picture_key.as_ref())
            };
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
        Some(mut page) if page.text().all >= plain.text().all && !page.is_empty() => {
            page.keep_search_of(&mut plain);
            Some(page)
        }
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
    page.finish_forms();
}
