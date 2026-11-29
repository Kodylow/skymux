use serde::Deserialize;
use skymux_client::{run_client_listeners, ClientListenConfig};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_proto::build_client_tls_config;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

#[derive(Debug, Deserialize)]
struct FfiConfig {
    relay: String,
    #[serde(default = "default_server_name")]
    server_name: String,
    #[serde(default)]
    ca_cert_path: Option<String>,
    #[serde(default)]
    cert_path: Option<String>,
    #[serde(default)]
    key_path: Option<String>,
    #[serde(default)]
    auth_token: Option<String>,
    #[serde(default)]
    allow_insecure_ws: bool,
    #[serde(default = "default_carriers")]
    carriers: usize,
    #[serde(default = "default_socks")]
    socks_listen: String,
    #[serde(default = "default_http")]
    http_listen: String,
    #[serde(default)]
    accel_listen: Option<String>,
    #[serde(default)]
    control_listen: Option<String>,
    #[serde(default)]
    control_auth_token: Option<String>,
}

fn default_server_name() -> String {
    "localhost".to_string()
}
fn default_carriers() -> usize {
    8
}
fn default_socks() -> String {
    "127.0.0.1:1080".to_string()
}
fn default_http() -> String {
    "127.0.0.1:8080".to_string()
}

struct RunningInstance {
    rt: Runtime,
    pool: Arc<CarrierPool>,
    listener_handle: JoinHandle<()>,
}

static STATE: OnceLock<Mutex<Option<RunningInstance>>> = OnceLock::new();
static LAST_ERR: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn state_lock() -> &'static Mutex<Option<RunningInstance>> {
    STATE.get_or_init(|| Mutex::new(None))
}

fn set_last_error(msg: impl Into<String>) {
    let lock = LAST_ERR.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = lock.lock() {
        *g = Some(msg.into());
    }
}

fn start_inner(cfg_str: &str) -> anyhow::Result<()> {
    let cfg: FfiConfig = serde_json::from_str(cfg_str)?;
    let is_ws = cfg.relay.starts_with("ws://") || cfg.relay.starts_with("wss://");
    let tls_cfg = if is_ws {
        None
    } else {
        let ca = cfg
            .ca_cert_path
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("ca_cert_path required for mTLS relay"))?;
        let cert = cfg
            .cert_path
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("cert_path required for mTLS relay"))?;
        let key = cfg
            .key_path
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("key_path required for mTLS relay"))?;
        Some(build_client_tls_config(
            &PathBuf::from(ca),
            &PathBuf::from(cert),
            &PathBuf::from(key),
        )?)
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    let pool_cfg = PoolConfig {
        relay_addr: cfg.relay,
        server_name: cfg.server_name,
        num_carriers: cfg.carriers.clamp(2, 16),
        optimistic_open: true,
        priority_scheduling: true,
        blackhole_watchdog: true,
        mss: Some(1280),
        auth_token: cfg.auth_token,
        allow_insecure_ws: cfg.allow_insecure_ws,
    };

    let listen_cfg = ClientListenConfig {
        socks_listen: cfg.socks_listen,
        http_listen: cfg.http_listen,
        accel_listen: cfg.accel_listen,
        control_listen: cfg.control_listen,
        control_auth_token: cfg
            .control_auth_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty()),
        ..ClientListenConfig::default()
    };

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

    let mut guard = state_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("state mutex poisoned"))?;
    if let Some(prev) = guard.take() {
        prev.listener_handle.abort();
        drop(prev.rt);
    }
    *guard = Some(RunningInstance {
        rt,
        pool,
        listener_handle,
    });
    Ok(())
}

/// Start the embedded SkyMux client daemon from a JSON config string.
/// Returns 0 on success, non-zero on failure (call `skymux_last_error` for details).
///
/// # Safety
/// `config_json` must be either NULL or a valid, NUL-terminated UTF-8 C string
/// readable for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_start(config_json: *const c_char) -> i32 {
    if config_json.is_null() {
        set_last_error("config_json pointer was NULL");
        return -1;
    }
    let c_str = match CStr::from_ptr(config_json).to_str() {
        Ok(s) => s,
        Err(e) => {
            set_last_error(format!("invalid UTF-8 config_json: {e}"));
            return -2;
        }
    };
    match start_inner(c_str) {
        Ok(()) => 0,
        Err(e) => {
            set_last_error(e.to_string());
            -3
        }
    }
}

/// Return live PoolMetrics as a newly allocated UTF-8 JSON string (free with `skymux_free_string`).
#[no_mangle]
pub extern "C" fn skymux_status_json() -> *mut c_char {
    let guard = match state_lock().lock() {
        Ok(g) => g,
        Err(_) => return std::ptr::null_mut(),
    };
    let Some(inst) = guard.as_ref() else {
        return std::ptr::null_mut();
    };
    let metrics = inst.rt.block_on(inst.pool.metrics());
    match serde_json::to_string(&metrics) {
        Ok(s) => CString::new(s)
            .map(|c| c.into_raw())
            .unwrap_or(std::ptr::null_mut()),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Return the redacted Flight Recorder DiagnosticBundle (`skymux-diagnostics-v1`) as a newly
/// allocated UTF-8 JSON string containing live metrics, paired Baseline-vs-SkyMux A/B probe
/// history, and recent structured events (free with `skymux_free_string`).
#[no_mangle]
pub extern "C" fn skymux_diagnostics_json() -> *mut c_char {
    let guard = match state_lock().lock() {
        Ok(g) => g,
        Err(_) => return std::ptr::null_mut(),
    };
    let Some(inst) = guard.as_ref() else {
        return std::ptr::null_mut();
    };
    let bundle = inst.rt.block_on(inst.pool.diagnostic_bundle());
    match serde_json::to_string_pretty(&bundle) {
        Ok(s) => CString::new(s)
            .map(|c| c.into_raw())
            .unwrap_or(std::ptr::null_mut()),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Return last error message (free with `skymux_free_string`).
#[no_mangle]
pub extern "C" fn skymux_last_error() -> *mut c_char {
    let lock = LAST_ERR.get_or_init(|| Mutex::new(None));
    let guard = match lock.lock() {
        Ok(g) => g,
        Err(_) => return std::ptr::null_mut(),
    };
    match guard.as_deref() {
        Some(s) => CString::new(s)
            .map(|c| c.into_raw())
            .unwrap_or(std::ptr::null_mut()),
        None => std::ptr::null_mut(),
    }
}

/// Stop the embedded SkyMux daemon and close all carriers.
#[no_mangle]
pub extern "C" fn skymux_stop() {
    if let Ok(mut guard) = state_lock().lock() {
        if let Some(inst) = guard.take() {
            inst.listener_handle.abort();
            inst.rt
                .shutdown_timeout(std::time::Duration::from_millis(300));
        }
    }
}

/// Free a string returned by `skymux_status_json` or `skymux_last_error`.
///
/// # Safety
/// `ptr` must be NULL or a pointer previously returned by `skymux_status_json`
/// or `skymux_last_error` that has not already been freed.
#[no_mangle]
pub unsafe extern "C" fn skymux_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        let _ = CString::from_raw(ptr);
    }
}
