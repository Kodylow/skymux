//! Packing pages for a flight from an app. Independent of the engine: it works while SkyMux is off,
//! with connections of its own.

use crate::config::{parse_start_plan, Route, StartPlan};
use anyhow::anyhow;
use skymux_client::{pack_once, wants_packing, PackReport};
use skymux_core::CarrierPool;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

static IS_RUNNING: AtomicBool = AtomicBool::new(false);
static STOP: Notify = Notify::const_new();

struct Running;

impl Drop for Running {
    fn drop(&mut self) {
        IS_RUNNING.store(false, Ordering::Release);
    }
}

/// End the round in progress. Pages that have arrived stay.
pub(crate) fn stop() {
    STOP.notify_waiters();
}

pub(crate) fn run(
    config: &str,
    user_agent: &str,
    accept_language: &str,
    is_metered: bool,
) -> anyhow::Result<PackReport> {
    let StartPlan { route, listen } = parse_start_plan(config)?;
    let saved = listen
        .saved_pages
        .ok_or_else(|| anyhow!("saved_pages_dir is missing"))?;
    if !wants_packing(&saved, is_metered) {
        return Ok(PackReport::default());
    }
    if IS_RUNNING.swap(true, Ordering::Acquire) {
        return Err(anyhow!("already packing"));
    }
    let _running = Running;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let stopped = STOP.notified();
        let pool = match route {
            Route::Direct(_) => return Err(anyhow!("packing needs a SkyMux server")),
            Route::WebSocket(config) => CarrierPool::start_ws(config)?,
            Route::Mtls(config, tls) => CarrierPool::start(config, tls)?,
        };
        let (agent, language) = (user_agent.to_string(), accept_language.to_string());
        tokio::select! {
            report = pack_once(&pool, saved, listen.express_loader, agent, language, is_metered) => report,
            () = stopped => Err(anyhow!("stopped")),
        }
    });
    // A lookup that hangs would otherwise keep this call from returning.
    runtime.shutdown_background();
    result
}
