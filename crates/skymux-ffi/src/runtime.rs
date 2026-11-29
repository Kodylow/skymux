use crate::config::{parse_start_plan, RelayStartPlan, RelayTransport, StartPlan};
use skymux_client::direct::{run_direct_listeners, DirectAccelerator};
use skymux_client::{run_ab_probe, run_client_listeners};
use skymux_core::CarrierPool;
use skymux_proto::build_client_tls_config;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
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
}

static STATE: OnceLock<Mutex<Option<RunningInstance>>> = OnceLock::new();

fn state_lock() -> &'static Mutex<Option<RunningInstance>> {
    STATE.get_or_init(|| Mutex::new(None))
}

fn build_runtime() -> anyhow::Result<Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}

fn replace_instance(next: RunningInstance) -> anyhow::Result<()> {
    let mut guard = state_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("state mutex poisoned"))?;
    if let Some(prev) = guard.take() {
        prev.listener_handle.abort();
        drop(prev.rt);
    }
    *guard = Some(next);
    Ok(())
}

fn running_backend() -> Option<(Handle, RunningBackend)> {
    let guard = state_lock().lock().ok()?;
    let inst = guard.as_ref()?;
    Some((inst.rt.handle().clone(), inst.backend.clone()))
}

pub(crate) fn start(cfg_str: &str) -> anyhow::Result<()> {
    let plan = parse_start_plan(cfg_str)?;

    let instance = match plan {
        StartPlan::Direct {
            socks_listen,
            http_listen,
        } => {
            let rt = build_runtime()?;
            let s_listen = socks_listen.clone();
            let (accel, listener_handle) = rt.block_on(async move {
                let accel = Arc::new(DirectAccelerator::new());
                let a_listen = accel.clone();
                let handle = tokio::spawn(async move {
                    let _ = run_direct_listeners(a_listen, s_listen, http_listen).await;
                });
                Ok::<_, anyhow::Error>((accel, handle))
            })?;
            RunningInstance {
                rt,
                backend: RunningBackend::Direct(accel),
                listener_handle,
                socks_listen,
                accel_listen: None,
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
            let rt = build_runtime()?;
            let (pool, listener_handle) = rt.block_on(async move {
                let pool = match tls_cfg {
                    Some(tls) => CarrierPool::start(pool_cfg, tls)?,
                    None => CarrierPool::start_ws(pool_cfg)?,
                };
                let p_listen = pool.clone();
                let handle = tokio::spawn(async move {
                    let _ = run_client_listeners(p_listen, listen_cfg).await;
                });
                Ok::<_, anyhow::Error>((pool, handle))
            })?;
            RunningInstance {
                rt,
                backend: RunningBackend::Relay(pool),
                listener_handle,
                socks_listen,
                accel_listen,
            }
        }
    };

    replace_instance(instance)
}

pub(crate) fn serialize_backend_snapshot(snapshot: BackendSnapshot) -> Option<String> {
    let (handle, backend) = running_backend()?;
    backend.serialize_snapshot(&handle, snapshot).ok()
}

pub(crate) fn run_ab_probe_json(url: &str, rounds: usize) -> anyhow::Result<String> {
    let (handle, backend, socks_listen, accel_listen) = {
        let guard = state_lock()
            .lock()
            .map_err(|_| anyhow::anyhow!("state mutex poisoned"))?;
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

    let RunningBackend::Relay(pool) = backend else {
        return Err(anyhow::anyhow!(
            "A/B relay probe requires Relay Mode (pair a relay first)"
        ));
    };

    let run = handle.block_on(run_ab_probe(
        &pool,
        &socks_listen,
        accel_listen.as_deref(),
        url,
        rounds,
    ))?;

    serde_json::to_string_pretty(&run)
        .map_err(|e| anyhow::anyhow!("failed to serialize probe result: {e}"))
}

pub(crate) fn stop() {
    if let Ok(mut guard) = state_lock().lock() {
        if let Some(inst) = guard.take() {
            inst.listener_handle.abort();
            inst.rt.shutdown_timeout(Duration::from_millis(300));
        }
    }
}
