//! Loads the texts of pages that nobody has asked for yet.

use super::build::{load_text, Abilities, ACCEPT, BUILD_DEADLINE};
use super::loader::Loader;
use super::pieces::{Compressor, Known};
use super::sink::PageSink;
use crate::edge::OriginFetcher;
use futures_util::StreamExt;
use skymux_proto::express::{write_end_of, ExpressRequest, MAX_AHEAD};
use std::sync::Arc;
use tracing::debug;

const PARALLEL: usize = 2;
/// Browsers and videos are few and costly, so they are for pages that someone asked for.
const ABILITIES: Abilities = Abilities {
    has_player: false,
    may_run_scripts: false,
    has_reader: false,
};

/// Load the pages into `sink`. Those that fail are left out, and a tap on one says why.
pub(super) async fn build(req: ExpressRequest, origin: OriginFetcher, sink: &PageSink) {
    debug!("asked for {} pages for later", req.ahead.len());
    let known = Arc::new(Known::new(&req));
    let loader = Loader::new(
        origin,
        &sink.owner,
        req.user_agent,
        req.accept_language,
        ACCEPT,
    );
    let pages = req.ahead.into_iter().take(MAX_AHEAD).enumerate();
    let texts = pages.map(|(place, address)| {
        let (loader, known) = (&loader, &known);
        async move {
            // The reader may move on, and then the rest need not be loaded.
            sink.drained().await;
            let text = load_text(&address, loader, ABILITIES, req.picture_key, known, None);
            let text = tokio::time::timeout(BUILD_DEADLINE, text).await.ok()?;
            Some((place, text.ok()?.pieces))
        }
    });
    let mut texts = futures_util::stream::iter(texts).buffer_unordered(PARALLEL);
    let Ok(mut out) = Compressor::for_many() else {
        return;
    };
    while let Some(text) = texts.next().await {
        let Some((place, mut pieces)) = text else {
            continue;
        };
        write_end_of(place, &mut pieces);
        let compressed = loader.cpu.run(move || {
            let text = out.add(&pieces)?;
            std::io::Result::Ok((out, text))
        });
        let Some(Ok((next, text))) = compressed.await else {
            return;
        };
        out = next;
        if !sink.has_room(text.len()) {
            return;
        }
        sink.push(text);
    }
    if let Ok(end) = out.finish() {
        sink.push(end);
    }
}
