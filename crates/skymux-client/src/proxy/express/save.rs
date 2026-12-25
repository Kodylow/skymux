//! Saves pages on this device, and brings saved ones up to date.

use super::address::{read_address, relay_address, Address};
use super::page::{looks_different, KnownPieces, Output, PageWriter};
use super::receive::{receive_page, ExpressRoute};
use crate::pack_list::Browser;
use crate::saved::{PageKind, SavedPages, StoredPiece};
use anyhow::Result;
use skymux_proto::express::ExpressReply;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Time without anything new before giving up, longer than the relay takes to load a page.
const GIVE_UP: Duration = Duration::from_secs(30);
/// Saved pages to bring up to date at once. The relay works on 32 for everyone.
const PARALLEL_UPDATES: usize = 3;

/// Why a page was not saved. An earlier copy of it is left as it was.
#[derive(Debug)]
pub enum SaveError {
    /// SkyMux runs without a relay, or has nowhere to keep pages.
    NoRelay,
    NotAnAddress,
    /// The address may hold a secret, which the relay must not see.
    PrivateAddress,
    /// The relay does not allow Express pages.
    TurnedOff,
    /// Nothing useful is left of the page without its scripts.
    NoSimpleVersion,
    /// The page or the relay could not be reached. Holds a sentence for the reader.
    NotLoaded(String),
    /// There are as many saved pages as SkyMux keeps.
    Full,
    Storage(std::io::Error),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoRelay => "Saving a page needs a SkyMux server.",
            Self::NotAnAddress => "That is not a web address.",
            Self::PrivateAddress => {
                "This link may hold a secret, such as a sign-in code, so SkyMux does not send it to the server."
            }
            Self::TurnedOff => "Saving needs Express, which is off on the SkyMux server.",
            Self::NoSimpleVersion => "This page only works in full, so it can't be saved.",
            Self::NotLoaded(reason) => reason,
            Self::Full => "There is no room for more pages. Remove one and try again.",
            Self::Storage(e) => return write!(f, "The page could not be stored: {e}."),
        })
    }
}

impl std::error::Error for SaveError {}

fn not_loaded(e: impl fmt::Display) -> SaveError {
    tracing::debug!(error = %e, "saving a page failed");
    SaveError::NotLoaded("The page did not arrive whole. Try again.".to_string())
}

/// Files are small, but storage can still stall, and the carriers must not wait for it.
pub(super) async fn on_disk<T: Send + 'static>(
    saved: &SavedPages,
    work: impl FnOnce(&SavedPages) -> T + Send + 'static,
) -> Result<T, SaveError> {
    let saved = saved.clone();
    let task = tokio::task::spawn_blocking(move || work(&saved));
    task.await
        .map_err(|e| SaveError::Storage(std::io::Error::other(e)))
}

/// Save the page at `address`, or bring the saved copy up to date by loading only what changed.
/// The relay can read the page, as with any Express page.
pub(crate) async fn save_page(
    route: &ExpressRoute,
    saved: &SavedPages,
    address: &str,
    kind: PageKind,
    browser: &Browser,
) -> Result<(), SaveError> {
    let url = match read_address(address) {
        Address::Express(url) => relay_address(&url),
        Address::Private(_) => return Err(SaveError::PrivateAddress),
        Address::Invalid => return Err(SaveError::NotAnAddress),
    };
    let key = url.clone();
    let (old, is_full) = on_disk(saved, move |s| (s.load(&key), s.is_full())).await?;
    if is_full && !kind.is_packed() && old.as_ref().is_none_or(|(old, _)| old.kind.is_packed()) {
        return Err(SaveError::Full);
    }
    let Some((info, old)) = old else {
        let new = load_changes(route, &url, browser, &[]).await?;
        return store(saved, url, kind, new).await;
    };
    // The strongest reason to keep a page wins.
    let kind = kind.min(info.kind);
    refresh(route, saved, url, kind, browser, old).await?;
    Ok(())
}

/// The address of a page that may be loaded without anyone looking at it first, or `None` when it
/// is not one or may hold a secret.
pub(crate) fn read_page_address(address: &str) -> Option<String> {
    match read_address(address) {
        Address::Express(url) => Some(relay_address(&url)),
        _ => None,
    }
}

/// Whether the page at `address` opens from this device. The address may be written as people type
/// it.
pub fn is_page_saved(saved: &SavedPages, address: &str) -> bool {
    read_page_address(address).is_some_and(|url| saved.contains(&url))
}

async fn store(
    saved: &SavedPages,
    url: String,
    kind: PageKind,
    page: Vec<StoredPiece>,
) -> Result<(), SaveError> {
    let stored = on_disk(saved, move |s| s.store(&url, kind, &page)).await?;
    stored.map_err(SaveError::Storage)
}

/// Bring a saved page up to date. Returns whether a reader would see a difference.
pub(super) async fn refresh(
    route: &ExpressRoute,
    saved: &SavedPages,
    url: String,
    kind: PageKind,
    browser: &Browser,
    old: Vec<StoredPiece>,
) -> Result<bool, SaveError> {
    let new = load_changes(route, &url, browser, &old).await?;
    let is_different = looks_different(&old, &new);
    let key = url.clone();
    // The reader may have removed it in the meantime.
    if on_disk(saved, move |s| s.contains(&key)).await? {
        store(saved, url, kind, new).await?;
    }
    Ok(is_different)
}

/// The page as it is now, put together from `old` and what the relay sends.
pub(super) async fn load_changes(
    route: &ExpressRoute,
    url: &str,
    browser: &Browser,
    old: &[StoredPiece],
) -> Result<Vec<StoredPiece>, SaveError> {
    load_into(Output::Keep(Vec::new()), route, url, browser, old).await
}

/// Load the page into `output`, which is not a browser.
pub(super) async fn load_into(
    output: Output<'_>,
    route: &ExpressRoute,
    url: &str,
    browser: &Browser,
    old: &[StoredPiece],
) -> Result<Vec<StoredPiece>, SaveError> {
    let mut page = PageWriter::new(output, KnownPieces::new(old)).map_err(not_loaded)?;
    let received = receive_page(&mut page, route, url, browser, GIVE_UP).await;
    match received.map_err(not_loaded)? {
        None => page.into_kept().ok_or_else(|| not_loaded("incomplete")),
        Some(ExpressReply::OpenOriginal { .. }) => Err(SaveError::NoSimpleVersion),
        Some(ExpressReply::TurnedOff) => Err(SaveError::TurnedOff),
        Some(ExpressReply::Failed { reason }) => Err(SaveError::NotLoaded(reason)),
    }
}

/// Returns how many saved pages are now up to date, and how many there are.
pub(super) async fn update_all(
    route: &ExpressRoute,
    saved: &SavedPages,
    browser: &Browser,
) -> Result<(usize, usize)> {
    let pages = on_disk(saved, |s| s.list()).await??;
    let all = pages.len();
    let slots = Arc::new(Semaphore::new(PARALLEL_UPDATES));
    let mut updates = JoinSet::new();
    for page in pages {
        let (route, saved, slots) = (route.clone(), saved.clone(), slots.clone());
        let browser = browser.clone();
        updates.spawn(async move {
            let _slot = slots.acquire().await;
            save_page(&route, &saved, &page.url, page.kind, &browser).await
        });
    }
    let results = updates.join_all().await;
    Ok((results.iter().filter(|r| r.is_ok()).count(), all))
}
