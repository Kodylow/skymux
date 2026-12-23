use crate::config::{parse_start_plan, RelayStartPlan, RelayTransport, StartPlan};
use crate::marshal::set_last_error;
use skymux_client::direct::{run_direct_listeners, DirectAccelerator};
use skymux_client::{
    compare_with_direct, run_ab_probe, run_client_listeners, SaveError, SavedPages,
    DEFAULT_PROBE_TIMEOUT,
};
use skymux_core::{CarrierPool, DeviceEvent};
use skymux_net::{build_client_tls_config, EgressPolicy};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::runtime::{Handle, Runtime};
use tokio::task::JoinHandle;

#[derive(Clone)]
enum RunningBackend {
    Relay(Arc<CarrierPool>),
    Direct(Arc<DirectAccelerator>),
}

#[derive(Clone, Copy)]
pub(crate) enum BackendSnapshot {
    Status,
    Diagnostics,
}

impl RunningBackend {
    fn serialize_snapshot(
        &self,
        handle: &Handle,
        snapshot: BackendSnapshot,
    ) -> serde_json::Result<String> {
        match self {
            Self::Relay(pool) => match snapshot {
                BackendSnapshot::Status => serde_json::to_string(&handle.block_on(pool.metrics())),
                BackendSnapshot::Diagnostics => {
                    serde_json::to_string_pretty(&handle.block_on(pool.diagnostic_bundle()))
                }
            },
            Self::Direct(accel) => match snapshot {
                BackendSnapshot::Status => serde_json::to_string(&accel.metrics()),
                BackendSnapshot::Diagnostics => {
                    serde_json::to_string_pretty(&accel.diagnostic_bundle())
                }
            },
        }
    }
}

struct RunningInstance {
    rt: Runtime,
    backend: RunningBackend,
    listener_handle: JoinHandle<()>,
    socks_listen: String,
    accel_listen: Option<String>,
    saved_pages: Option<SavedPages>,
}

static STATE: Mutex<Option<RunningInstance>> = Mutex::new(None);

/// Serializes `start` and `stop` so status calls never wait on an engine that is starting.
static LIFECYCLE: Mutex<()> = Mutex::new(());

fn state_lock() -> MutexGuard<'static, Option<RunningInstance>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn lifecycle_lock() -> MutexGuard<'static, ()> {
    LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner())
}

fn build_runtime() -> anyhow::Result<Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("skymux")
        .enable_all()
        .build()?)
}

/// Fail `start` when a listener port is taken. The listeners bind on a background task, so
/// without this check the caller would be told the engine is running with no proxy behind it.
fn ensure_ports_available<'a>(addrs: impl IntoIterator<Item = &'a str>) -> anyhow::Result<()> {
    for addr in addrs {
        TcpListener::bind(addr).map_err(|e| anyhow::anyhow!("cannot listen on {addr}: {e}"))?;
    }
    Ok(())
}

fn running_backend() -> Option<(Handle, RunningBackend)> {
    let guard = state_lock();
    let inst = guard.as_ref()?;
    Some((inst.rt.handle().clone(), inst.backend.clone()))
}

/// Start the engine, replacing any running one. An invalid config leaves the running engine
/// untouched; a valid one stops it first, because both use the same listener ports.
pub(crate) fn start(cfg_str: &str) -> anyhow::Result<()> {
    let plan = parse_start_plan(cfg_str)?;
    let _lifecycle = lifecycle_lock();

    let instance = match plan {
        StartPlan::Direct {
            socks_listen,
            http_listen,
            saved_pages,
        } => {
            stop_running_instance();
            ensure_ports_available([socks_listen.as_str(), http_listen.as_str()])?;
            let rt = build_runtime()?;
            let s_listen = socks_listen.clone();
            let saved = saved_pages.clone();
            let (accel, listener_handle) = rt.block_on(async move {
                let accel = Arc::new(DirectAccelerator::new());
                let a_listen = accel.clone();
                let handle = tokio::spawn(async move {
                    if let Err(e) =
                        run_direct_listeners(a_listen, s_listen, http_listen, saved).await
                    {
                        set_last_error(format!("direct listeners stopped: {e}"));
                    }
                });
                Ok::<_, anyhow::Error>((accel, handle))
            })?;
            RunningInstance {
                rt,
                backend: RunningBackend::Direct(accel),
                listener_handle,
                socks_listen,
                accel_listen: None,
                saved_pages,
            }
        }
        StartPlan::Relay(relay_plan) => {
            let RelayStartPlan {
                pool_cfg,
                transport,
                listen_cfg,
                socks_listen,
                accel_listen,
            } = *relay_plan;
            let tls_cfg = match transport {
                RelayTransport::WebSocket => None,
                RelayTransport::Mtls {
                    ca_cert_path,
                    cert_path,
                    key_path,
                } => Some(build_client_tls_config(
                    &ca_cert_path,
                    &cert_path,
                    &key_path,
                )?),
            };
            let saved_pages = listen_cfg.saved_pages.clone();
            stop_running_instance();
            ensure_ports_available(
                [socks_listen.as_str(), listen_cfg.http_listen.as_str()]
                    .into_iter()
                    .chain(accel_listen.as_deref())
                    .chain(listen_cfg.control_listen.as_deref()),
            )?;
            let rt = build_runtime()?;
            let (pool, listener_handle) = rt.block_on(async move {
                let pool = match tls_cfg {
                    Some(tls) => CarrierPool::start(pool_cfg, tls)?,
                    None => CarrierPool::start_ws(pool_cfg)?,
                };
                let p_listen = pool.clone();
                let handle = tokio::spawn(async move {
                    if let Err(e) = run_client_listeners(p_listen, listen_cfg).await {
                        set_last_error(format!("relay listeners stopped: {e}"));
                    }
                });
                Ok::<_, anyhow::Error>((pool, handle))
            })?;
            RunningInstance {
                rt,
                backend: RunningBackend::Relay(pool),
                listener_handle,
                socks_listen,
                accel_listen,
                saved_pages,
            }
        }
    };

    *state_lock() = Some(instance);
    Ok(())
}

pub(crate) fn serialize_backend_snapshot(snapshot: BackendSnapshot) -> Option<String> {
    let (handle, backend) = running_backend()?;
    backend.serialize_snapshot(&handle, snapshot).ok()
}

pub(crate) fn run_ab_probe_json(url: &str, rounds: usize) -> anyhow::Result<String> {
    let (handle, backend, socks_listen, accel_listen) = {
        let guard = state_lock();
        let Some(inst) = guard.as_ref() else {
            return Err(anyhow::anyhow!("SkyMux daemon is not running"));
        };
        (
            inst.rt.handle().clone(),
            inst.backend.clone(),
            inst.socks_listen.clone(),
            inst.accel_listen.clone(),
        )
    };

    let run = handle.block_on(async {
        match &backend {
            RunningBackend::Relay(pool) => {
                run_ab_probe(pool, &socks_listen, accel_listen.as_deref(), url, rounds).await
            }
            RunningBackend::Direct(_) => Ok(compare_with_direct(
                &socks_listen,
                None,
                url,
                rounds,
                &EgressPolicy::default(),
                Instant::now() + DEFAULT_PROBE_TIMEOUT,
                None,
            )
            .await?),
        }
    })?;

    serde_json::to_string_pretty(&run)
        .map_err(|e| anyhow::anyhow!("failed to serialize probe result: {e}"))
}

/// Save a page on this device. `Err(None)` when the engine has no relay to load it through, or was
/// started without a folder for saved pages.
pub(crate) fn save_page(
    url: &str,
    user_agent: &str,
    accept_language: &str,
) -> Result<(), Option<SaveError>> {
    let (handle, pool, saved) = match &*state_lock() {
        Some(RunningInstance {
            rt,
            backend: RunningBackend::Relay(pool),
            saved_pages: Some(saved),
            ..
        }) => (rt.handle().clone(), pool.clone(), saved.clone()),
        _ => return Err(None),
    };
    // The lock is free again here, so status calls don't wait for the page.
    let saving = skymux_client::save_page(&pool, &saved, url, user_agent, accept_language);
    handle.block_on(saving).map_err(Some)
}

pub(crate) fn stop() {
    let _lifecycle = lifecycle_lock();
    stop_running_instance();
}

fn stop_running_instance() {
    let prev = state_lock().take();
    if let Some(inst) = prev {
        inst.listener_handle.abort();
        inst.rt.shutdown_timeout(Duration::from_millis(300));
    }
}

/// Hand a device change to the running engine without waiting for it to be processed.
pub(crate) fn device_event(event: DeviceEvent) {
    match running_backend() {
        Some((handle, RunningBackend::Relay(pool))) => {
            handle.spawn(async move { pool.handle_device_event(event).await });
        }
        // Waking or losing the network invalidates nothing that Direct Mode remembers.
        Some((_, RunningBackend::Direct(accel))) if event == DeviceEvent::NetworkChanged => {
            accel.network_changed();
        }
        _ => {}
    }
}
