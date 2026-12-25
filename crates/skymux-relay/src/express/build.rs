//! Loads a page and everything it shows, and assembles the document.

use super::answers::{sought_word, Answer};
use super::html::{self, Page, Slot};
use super::images::Shrunk;
use super::loader::{Loader, Response};
use super::picture_loads::PictureLoads;
use super::pictures::PictureQueue;
use super::pieces::{Compressor, Known};
use super::sink::PageSink;
use super::styles::{self, Stylesheets};
use super::{browser, described, website};
use crate::edge::OriginFetcher;
use anyhow::anyhow;
use skymux_proto::express::{picture_address, picture_name, ExpressReply, ExpressRequest};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::debug;
use url::Url;

pub(super) const ACCEPT: &str = "text/html,application/xhtml+xml,image/webp,*/*;q=0.8";
/// Nobody vouches for a visitor of the website, so a page can make the relay ask for less.
const MAX_VISITOR_IMAGES: usize = 30;
/// For one page, without its pictures.
pub(super) const BUILD_DEADLINE: Duration = Duration::from_secs(20);
/// Wait for another preview before sending full images, which on a slow link would delay it. After
/// that they go at the pace of the link.
const PREVIEW_WAIT: Duration = Duration::from_millis(300);
/// Room for a picture that is not here yet. Its own shape replaces this once it is.
const UNLOADED_CSS: &str = "img{aspect-ratio:auto 3/2}";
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
    let Text {
        pieces,
        slots,
        page,
        css: sent,
        mut stylesheets,
    } = text;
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
    if !req.is_for_later && stylesheets.load_late().await {
        let (style_known, sheets) = (known.clone(), stylesheets.in_order());
        let compressed = loader.cpu.run(move || {
            let mut pieces = Vec::new();
            if let Some(style) = styles::late(&page, &sheets, &sent) {
                style_known.write_text(style.as_bytes(), &mut pieces);
            }
            let style = out.add(&pieces)?;
            std::io::Result::Ok((out, style))
        });
        let style;
        match compressed.await {
            Some(Ok(compressed)) => (out, style) = compressed,
            _ => return Ok(None),
        }
        if !sink.has_room(style.len()) {
            // Full. What is there is a readable page.
            return Ok(None);
        }
        sink.push(style);
    }
    // Pictures can take long, and the page needs no more styles.
    drop(stylesheets);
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
    let urls: Vec<_> = slots.iter().map(|slot| slot.url.clone()).collect();
    let styles = move |i: usize, image: Shrunk| {
        let preview = image.preview.filter(|_| previews);
        let preview = preview.map(|preview| preview.into_style(&slots[i]));
        (preview, image.full.into_style(&slots[i]))
    };
    let mut images = PictureLoads::new(urls.into_iter().enumerate(), loader, styles);
    let mut full_images = VecDeque::new();
    let mut has_waited = false;
    loop {
        let patience = async {
            if has_waited {
                sink.drained().await;
            } else {
                tokio::time::sleep(PREVIEW_WAIT).await;
            }
        };
        let next = tokio::select! {
            biased;
            next = images.next(true) => Some(next),
            () = patience => None,
        };
        // A later rule wins, so an image replaces its preview.
        let style = match next {
            Some(Some((_, None))) => continue,
            Some(Some((_, Some((preview, full))))) => {
                has_waited = false;
                match preview {
                    Some(preview) => {
                        full_images.push_back(full);
                        preview
                    }
                    None => full,
                }
            }
            // No more previews, or the next one takes long.
            ended => match full_images.pop_front() {
                Some(full) => {
                    has_waited = true;
                    full
                }
                None if ended.is_some() => break,
                None => {
                    has_waited = false;
                    continue;
                }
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
    /// What the styles that are still missing need.
    page: Page,
    /// The rules that go with the text.
    css: String,
    stylesheets: Stylesheets,
}

/// Load the page at `address` with its styles, or if it has a reader, those that come soon. Its
/// pictures get names under `picture_key`, if there is one, and its links lead to `home` on the
/// website, if that is where someone reads it. An error is the reply to send instead of the page.
pub(super) async fn load_text(
    address: &str,
    loader: &Loader,
    abilities: Abilities,
    picture_key: Option<[u8; 16]>,
    known: &Arc<Known>,
    home: Option<String>,
) -> Result<Text, ExpressReply> {
    let url = Url::parse(address).map_err(|_| failed("That address is not valid."))?;
    let asked = Instant::now();
    let (url, resp) = loader.load(url, usize::MAX).await.map_err(|e| failed(&e))?;
    let answer_time = asked.elapsed();
    let original = ExpressReply::OpenOriginal {
        url: url.to_string(),
    };
    // The address itself is fine, so a page that is wanted later is worth another try. DuckDuckGo says
    // 202 when it has had too many searches.
    if matches!(resp.status, 202 | 429 | 500..=599) && !abilities.has_reader {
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
    let urls = std::mem::take(&mut page.parts.stylesheets);
    let mut stylesheets = Stylesheets::new(loader, urls);
    let description = page.missing_description();
    let search = async { described::load(loader.clone(), description?).await };
    let styles = async {
        if abilities.has_reader {
            stylesheets.load_soon(answer_time).await;
        } else {
            stylesheets.load().await;
        }
    };
    let ((), search) = tokio::join!(styles, search);
    page.add_search(search);
    let (known, sheets) = (known.clone(), stylesheets.in_order());
    let pieces = loader.cpu.run(move || {
        let css = styles::rules(&page, &sheets);
        page.add_css(&css);
        page.finish_forms();
        if let Some(home) = home {
            page.html = website::lead_through(&page.html, &home);
        }
        let mut pieces = Vec::new();
        known.write_page(&page.html, &mut pieces);
        (page, css, pieces)
    });
    let pieces = pieces.await;
    let (page, css, pieces) =
        pieces.ok_or_else(|| failed("The SkyMux server could not prepare this page."))?;
    Ok(Text {
        pieces,
        slots,
        page,
        css,
        stylesheets,
    })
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
