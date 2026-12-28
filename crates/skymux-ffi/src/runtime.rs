use crate::config::{
    dns_servers, parse_extra_network, parse_start_plan, parse_tun_options, Route, StartPlan,
};
use skymux_client::{Engine, Mode, SaveError};
use skymux_core::{CarrierPool, DeviceEvent};
use skymux_tun::{Names, Tun, TunConfig};
use std::os::fd::OwnedFd;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;
use tokio::runtime::{Handle, Runtime};
use zeroize::Zeroizing;

struct Running {
    rt: Runtime,
    engine: Arc<Engine>,
    /// Held to keep the VPN interface open.
    tun: Option<Tun>,
    /// The config of an engine that only waits for the person to turn SkyMux on.
    prepared: Option<Zeroizing<String>>,
}

static STATE: Mutex<Option<Running>> = Mutex::new(None);

/// Outlives the engine, because Android keeps its answers to lookups when only the engine restarts.
static NAMES: LazyLock<Names> = LazyLock::new(Names::default);

/// Serializes `start` and `stop` so status calls never wait on an engine that is starting.
static LIFECYCLE: Mutex<()> = Mutex::new(());

fn state_lock() -> MutexGuard<'static, Option<Running>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn lifecycle_lock() -> MutexGuard<'static, ()> {
    LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner())
}

fn running() -> Option<(Handle, Arc<Engine>)> {
    let guard = state_lock();
    let running = guard.as_ref()?;
    Some((running.rt.handle().clone(), running.engine.clone()))
}

/// Start the engine, replacing any running one. An invalid config leaves the running engine
/// untouched; a valid one stops it first, because both use the same listener ports. An engine that
/// [`prepare`] started with the same config carries on instead, with the connections it has.
pub(crate) fn start(cfg_str: &str) -> anyhow::Result<()> {
    let plan = parse_start_plan(cfg_str)?;
    let _lifecycle = lifecycle_lock();
    if let Some(running) = state_lock().as_mut() {
        let is_ready = running.prepared.as_ref().is_some_and(|p| **p == cfg_str);
        if is_ready {
            running.prepared = None;
            return Ok(());
        }
    }
    stop_running();
    launch(plan, None)
}

/// Connect ahead of a likely [`start`]. Leaves an engine that already runs alone.
pub(crate) fn prepare(cfg_str: &str) -> anyhow::Result<()> {
    let plan = parse_start_plan(cfg_str)?;
    let _lifecycle = lifecycle_lock();
    if state_lock().is_some() {
        return Ok(());
    }
    launch(plan, Some(cfg_str.to_string().into()))
}

/// Stop the engine if nobody has turned it on since [`prepare`].
pub(crate) fn stop_prepared() {
    let _lifecycle = lifecycle_lock();
    let is_waiting = state_lock().as_ref().is_some_and(|r| r.prepared.is_some());
    if is_waiting {
        stop_running();
    }
}

fn launch(plan: StartPlan, prepared: Option<Zeroizing<String>>) -> anyhow::Result<()> {
    let StartPlan { route, listen } = plan;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("skymux")
        .enable_all()
        .build()?;
    let started = rt.block_on(async {
        let mode: Mode = match route {
            Route::Direct(accel) => accel.into(),
            Route::WebSocket(pool) => CarrierPool::start_ws(pool)?.into(),
            Route::Mtls(pool, tls) => CarrierPool::start(pool, tls)?.into(),
        };
        Engine::start(mode, listen).await
    });
    let engine = match started {
        Ok(engine) => engine,
        Err(e) => {
            // The relay connections have begun, and dropping a runtime waits for their lookups.
            rt.shutdown_background();
            return Err(e);
        }
    };
    *state_lock() = Some(Running {
        rt,
        engine: Arc::new(engine),
        tun: None,
        prepared,
    });
    Ok(())
}

/// Carry the packets of a VPN interface through the running engine. The engine owns `fd` from
/// here on and closes it when it stops or restarts, or if this fails.
pub(crate) fn attach_tun(fd: OwnedFd, options: &str) -> anyhow::Result<()> {
    let options = parse_tun_options(options)?;
    let _lifecycle = lifecycle_lock();
    let mut state = state_lock();
    let running = state
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("SkyMux is not running"))?;
    let traffic = running.engine.app_traffic().clone();
    let config = TunConfig {
        mtu: options.mtu,
        dns_servers: dns_servers(options.dns_servers),
        names: NAMES.clone(),
    };
    let _runtime = running.rt.enter();
    running.tun = Some(Tun::start(fd, config, traffic)?);
    Ok(())
}

pub(crate) fn status_json() -> Option<String> {
    let (handle, engine) = running()?;
    serde_json::to_string(&handle.block_on(engine.status())).ok()
}

pub(crate) fn diagnostics_json() -> Option<String> {
    let (handle, engine) = running()?;
    serde_json::to_string_pretty(&handle.block_on(engine.diagnostics())).ok()
}

pub(crate) fn page_times_json(rounds: u32) -> anyhow::Result<String> {
    let (handle, engine) = running().ok_or_else(|| anyhow::anyhow!("SkyMux is not running"))?;
    let times = handle.block_on(engine.page_times(rounds))?;
    Ok(serde_json::to_string(&times)?)
}

pub(crate) fn save_page(
    url: &str,
    user_agent: &str,
    accept_language: &str,
) -> Result<(), SaveError> {
    let (handle, engine) = running().ok_or(SaveError::NoRelay)?;
    handle.block_on(engine.save_page(url, user_agent, accept_language))
}

/// Let the running engine, if there is one, load what was just asked for.
pub(crate) fn pack_list_changed() {
    if let Some((_, engine)) = running() {
        engine.pack_list_changed();
    }
}

pub(crate) fn set_direct_sites(sites: &str) -> anyhow::Result<()> {
    let sites: Vec<String> = serde_json::from_str(sites)?;
    let (_, engine) = running().ok_or_else(|| anyhow::anyhow!("SkyMux is not running"))?;
    engine.set_direct_sites(&sites)
}

pub(crate) fn set_metered(is_metered: bool) {
    if let Some((_, engine)) = running() {
        engine.set_metered(is_metered);
    }
}

pub(crate) fn load_next_pages(on: bool) {
    if let Some((_, engine)) = running() {
        engine.load_next_pages(on);
    }
}

/// Does nothing without a VPN interface, which gets its servers when it is attached.
pub(crate) fn use_dns_servers(servers: &str) -> anyhow::Result<()> {
    let servers = dns_servers(serde_json::from_str(servers)?);
    if let Some(tun) = state_lock().as_ref().and_then(|r| r.tun.as_ref()) {
        tun.use_dns_servers(servers);
    }
    Ok(())
}

pub(crate) fn use_fast_names(on: bool) {
    if let Some((_, engine)) = running() {
        engine.use_public_names(on);
    }
}

pub(crate) fn share_learning(share: bool) {
    if let Some((_, engine)) = running() {
        engine.share_learning(share);
    }
}

pub(crate) fn stop() {
    let _lifecycle = lifecycle_lock();
    stop_running();
    NAMES.clear();
}

fn stop_running() {
    let prev = state_lock().take();
    if let Some(Running {
        rt, engine, tun, ..
    }) = prev
    {
        drop(tun);
        drop(engine);
        rt.shutdown_timeout(Duration::from_millis(300));
    }
}

pub(crate) fn use_extra_network(options: Option<&str>) -> anyhow::Result<()> {
    let extra = options.map(parse_extra_network).transpose()?;
    let (handle, engine) = running().ok_or_else(|| anyhow::anyhow!("SkyMux is not running"))?;
    handle.block_on(engine.set_extra_network(extra))
}

/// Hand a device change to the running engine without waiting for it to be processed.
pub(crate) fn device_event(event: DeviceEvent) {
    if let Some((handle, engine)) = running() {
        handle.spawn(async move { engine.device_event(event).await });
    }
}
