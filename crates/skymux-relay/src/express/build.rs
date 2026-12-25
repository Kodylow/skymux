//! Loads a page and everything it shows, and assembles the document.

use super::answers::{sought_word, Answer};
use super::html::{self, Page, Slot};
use super::loader::{Loader, Response};
use super::pictures::PictureQueue;
use super::pieces::{Compressor, Known};
use super::sink::PageSink;
use super::{browser, css, described, images, website};
use crate::edge::OriginFetcher;
use anyhow::anyhow;
use bytes::Bytes;
use futures_util::StreamExt;
use skymux_proto::express::{picture_address, picture_name, ExpressReply, ExpressRequest};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tracing::debug;
use url::Url;

pub(super) const ACCEPT: &str = "text/html,application/xhtml+xml,image/webp,*/*;q=0.8";
/// Nobody vouches for a visitor of the website, so a page can make the relay ask for less.
const MAX_VISITOR_IMAGES: usize = 30;
const MAX_STYLESHEETS: usize = 16;
/// Imports stand at the start of a stylesheet.
const IMPORT_SCAN_BYTES: usize = 8 * 1024;
/// For one page, without its pictures.
pub(super) const BUILD_DEADLINE: Duration = Duration::from_secs(20);
const PARALLEL_FETCHES: usize = 8;
/// Wait for another preview before sending a full image, which on a slow link would delay it.
const PREVIEW_WAIT: Duration = Duration::from_millis(300);
/// Room for a picture that is not here yet. Its own shape replaces this once it is.
const UNLOADED_CSS: &str = "img{aspect-ratio:auto 3/2}";
const MAX_CSS_BYTES: usize = 1024 * 1024;
const RENDERED_TYPE: &str = "text/html; charset=utf-8";
/// How long scripts may take to add results to an answer that may already have them.
const DOUBTFUL_ANSWER_TIME: Duration = Duration::from_secs(4);

fn failed(reason: &str) -> ExpressReply {
    ExpressReply::Failed {
        reason: reason.to_string(),
    }
}

/// Build the page into `sink`. Returns the pictures that are still to be sent, if the client wants
/// them by themselves. An error is the reply to send instead of a document.
pub(super) async fn build(
    req: ExpressRequest,
    origin: OriginFetcher,
    sink: &PageSink,
    home: Option<String>,
) -> Result<Option<PictureQueue>, ExpressReply> {
    let known = Arc::new(Known::new(&req));
    let previews = !req.is_for_later;
    let abilities = Abilities {
        has_player: !req.is_for_later && origin.config.express_video_encoder.is_some(),
        may_run_scripts: true,
        has_reader: !req.is_for_later,
    };
    let loader = Loader::new(
        origin,
        &sink.owner,
        req.user_agent,
        req.accept_language,
        ACCEPT,
    );
    let text = load_text(&req.url, &loader, abilities, req.picture_key, &known, home).await?;
    let Text { pieces, slots } = text;
    let compressed = loader.cpu.run(move || {
        let mut out = Compressor::new()?;
        let text = out.add(&pieces)?;
        std::io::Result::Ok((out, text))
    });
    let Some(Ok((mut out, text))) = compressed.await else {
        return Err(failed("The SkyMux server could not prepare this page."));
    };
    // Scripts can make a page far larger than anything the relay would load.
    if !sink.has_room(text.len()) {
        return Err(ExpressReply::OpenOriginal { url: req.url });
    }
    if let Some(key) = req.picture_key {
        let names = slots.iter().map(|slot| picture_name(&key, slot.number()));
        *sink.pictures() = names.collect();
    }
    sink.push(text);
    sink.text_done();
    if let Some(key) = req.picture_key {
        return Ok(Some(PictureQueue {
            slots,
            key,
            loader,
            known,
            out,
        }));
    }

    // They finish in any order, because each one names the slot it fills.
    let images = slots.into_iter().map(|slot| {
        let cpu = loader.cpu.clone();
        let loaded = loader.clone().load_part(slot.url.clone(), usize::MAX);
        async move {
            let resp = loaded.await?;
            cpu.run(move || {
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
            _ => return Ok(None),
        }
    }
    if let Ok(end) = out.finish() {
        sink.push(end);
    }
    Ok(None)
}

/// A page without its pictures.
pub(super) struct Text {
    /// Ready to be compressed.
    pub(super) pieces: Vec<u8>,
    slots: Vec<Slot>,
}

/// Load the page at `address` with its styles. Its pictures get names under `picture_key`, if there
/// is one, and its links lead to `home` on the website, if that is where someone reads it. An error is
/// the reply to send instead of the page.
pub(super) async fn load_text(
    address: &str,
    loader: &Loader,
    abilities: Abilities,
    picture_key: Option<[u8; 16]>,
    known: &Arc<Known>,
    home: Option<String>,
) -> Result<Text, ExpressReply> {
    let url = Url::parse(address).map_err(|_| failed("That address is not valid."))?;
    let (url, resp) = loader.load(url, usize::MAX).await.map_err(|e| failed(&e))?;
    let original = ExpressReply::OpenOriginal {
        url: url.to_string(),
    };
    // The address itself is fine, so a page that is wanted later is worth another try.
    if matches!(resp.status, 429 | 500..=599) && !abilities.has_reader {
        debug!("a site turned a page down for now: {}", resp.status);
        return Err(failed("The site is too busy. Try again in a minute."));
    }
    let content_type = resp.header("content-type").to_ascii_lowercase();
    if resp.status != 200 || !content_type.contains("html") {
        debug!("a page opens directly: {} {content_type}", resp.status);
        return Err(original);
    }
    let page = readable_page(url, resp, content_type, loader, abilities).await;
    let Some(mut page) = page.filter(|page| !page.is_sign_in()) else {
        return Err(original);
    };

    let mut slots = std::mem::take(&mut page.parts.images);
    if home.is_some() {
        slots.truncate(MAX_VISITOR_IMAGES);
    }
    if let Some(key) = picture_key {
        for slot in &slots {
            let (id, address) = (slot.id(), picture_address(&key, slot.number()));
            let uses = [
                (slot.content, "i", "content"),
                (slot.background, "b", "background-image"),
            ];
            for (_, kind, property) in uses.into_iter().filter(|(is_used, ..)| *is_used) {
                let class = format!("skymux-{kind}{id}");
                page.parts.inline_css += &format!(".{class}{{{property}:url({address})}}");
                page.parts.names.insert(class);
            }
        }
        page.parts.inline_css += UNLOADED_CSS;
    }
    let stylesheets = std::mem::take(&mut page.parts.stylesheets);
    let description = page.missing_description();
    let search = async { described::load(loader.clone(), description?).await };
    let (stylesheets, search) = tokio::join!(load_stylesheets(loader, stylesheets), search);
    page.add_search(search);
    let known = known.clone();
    let pieces = loader.cpu.run(move || {
        add_styles(&mut page, &stylesheets);
        if let Some(home) = home {
            page.html = website::lead_through(&page.html, &home);
        }
        let mut pieces = Vec::new();
        known.write_page(&page.html, &mut pieces);
        pieces
    });
    let pieces = pieces.await;
    let pieces = pieces.ok_or_else(|| failed("The SkyMux server could not prepare this page."))?;
    Ok(Text { pieces, slots })
}

/// What the relay may do for a page.
#[derive(Clone, Copy)]
pub(super) struct Abilities {
    pub(super) has_player: bool,
    pub(super) may_run_scripts: bool,
    /// Someone waits for the page, and their browser can open it directly instead.
    pub(super) has_reader: bool,
}

/// The page in a form that shows without scripts, or `None` when there is no such form.
pub(super) async fn readable_page(
    url: Url,
    resp: Response,
    content_type: String,
    loader: &Loader,
    abilities: Abilities,
) -> Option<Page> {
    let (address, body) = (url.clone(), resp.body.clone());
    let sought = sought_word(&url);
    // The page, and what it says about the word if it answers a search.
    let simplify = move |body: &[u8], content_type: &str, address: &Url| {
        let page = html::simplify(body, content_type, address, abilities.has_player)?;
        let answer = sought.as_ref().map(|word| Answer::read(&page.html, word));
        Some((page, answer))
    };
    let simplify_plain = simplify.clone();
    let plain = loader
        .cpu
        .run(move || simplify_plain(&body, &content_type, &address));
    let (mut plain, plain_answer) = plain.await??;
    // Such an answer counts for little without its results.
    let lacks_results =
        plain.has_scripts() && plain_answer.is_some_and(|answer| !answer.has_results());
    let program = loader.origin.config.express_browser.clone();
    let Some(program) = program.filter(|_| lacks_results || plain.wants_scripts()) else {
        return (!plain.needs_scripts()).then_some(plain);
    };
    if !abilities.may_run_scripts {
        return None;
    }
    let loader = loader.for_scripts();
    let render = browser::render(&program, &url, resp, &loader);
    let may_be_done = lacks_results && plain_answer.is_some_and(Answer::may_have_results);
    let limit = if may_be_done {
        DOUBTFUL_ANSWER_TIME
    } else {
        Duration::MAX
    };
    let rendered = tokio::time::timeout(limit, render).await;
    let rendered = rendered.unwrap_or_else(|_| Err(anyhow!("no results came in time")));
    let finished = match rendered {
        Ok(rendered) => {
            let finished = move || simplify(rendered.html.as_bytes(), RENDERED_TYPE, &rendered.url);
            loader.cpu.run(finished).await.flatten()
        }
        Err(e) => {
            debug!("a page's scripts could not be run: {e:#}");
            None
        }
    };
    let before = plain.text().all;
    let after = finished.as_ref().map(|(page, _)| page.text().all);
    debug!("scripts took a page from {before} characters to {after:?}");
    let mentions = |answer: Option<Answer>| answer.map(|answer| answer.mentions);
    let is_better = |page: &Page, answer: Option<Answer>| {
        page.text().all >= plain.text().all
            || (lacks_results && mentions(answer) > mentions(plain_answer))
    };
    match finished {
        Some((mut page, answer)) if is_better(&page, answer) && !page.is_empty() => {
            page.keep_described(&mut plain);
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
