use serde::Deserialize;
use skymux_client::direct::{run_direct_listeners, DirectAccelerator};
use skymux_client::{run_ab_probe, run_client_listeners, ClientListenConfig, DEFAULT_PROBE_URL};
use skymux_core::spki::parse_spki_pin_sha256;
use skymux_core::{CarrierPool, PoolConfig};
use skymux_proto::build_client_tls_config;
use std::ffi::{CStr, CString};
use std::net::SocketAddr;
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use zeroize::Zeroize;

#[derive(Debug, Deserialize)]
struct FfiConfig {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    relay: Option<String>,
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
    #[serde(default, alias = "spki_pin_sha256")]
    relay_spki_pin_sha256: Option<String>,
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

impl Drop for FfiConfig {
    fn drop(&mut self) {
        if let Some(ref mut token) = self.auth_token {
            token.zeroize();
        }
        if let Some(ref mut token) = self.control_auth_token {
            token.zeroize();
        }
    }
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

#[derive(Clone)]
enum RunningBackend {
    Relay(Arc<CarrierPool>),
    Direct(Arc<DirectAccelerator>),
}

struct RunningInstance {
    rt: Runtime,
    backend: RunningBackend,
    listener_handle: JoinHandle<()>,
    socks_listen: String,
    accel_listen: Option<String>,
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

/// Catch any Rust panic before crossing the C-FFI boundary (unwinding into C/JNI is UB).
fn ffi_guard<T>(fn_name: &str, on_panic: T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(val) => val,
        Err(_) => {
            set_last_error(format!("internal panic in {fn_name}"));
            on_panic
        }
    }
}

/// Enforce that every FFI listener binds strictly to a loopback IP (`127.0.0.0/8` or `::1`).
fn validate_loopback_listen(field: &str, addr: &str) -> anyhow::Result<()> {
    let parsed: SocketAddr = addr.parse().map_err(|e| {
        anyhow::anyhow!("invalid {field} bind address '{addr}': {e} (expected loopback ip:port)")
    })?;
    if !parsed.ip().is_loopback() {
        return Err(anyhow::anyhow!(
            "refusing non-loopback {field} bind address '{addr}'; FFI listeners must bind to loopback only"
        ));
    }
    Ok(())
}

fn start_inner(cfg_str: &str) -> anyhow::Result<()> {
    let mut cfg: FfiConfig = serde_json::from_str(cfg_str)?;

    validate_loopback_listen("socks_listen", &cfg.socks_listen)?;
    validate_loopback_listen("http_listen", &cfg.http_listen)?;
    if let Some(ref accel) = cfg.accel_listen {
        validate_loopback_listen("accel_listen", accel)?;
    }
    if let Some(ref ctrl) = cfg.control_listen {
        validate_loopback_listen("control_listen", ctrl)?;
    }

    let is_direct = cfg
        .mode
        .as_deref()
        .map(|m| m.eq_ignore_ascii_case("direct"))
        .unwrap_or(false)
        || cfg.relay.as_deref().map(str::trim).unwrap_or("").is_empty();

    if is_direct {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let socks_listen = cfg.socks_listen.clone();
        let http_listen = cfg.http_listen.clone();
        let (accel, listener_handle) = rt.block_on(async move {
            let accel = Arc::new(DirectAccelerator::new());
            let a_listen = accel.clone();
            let s_listen = socks_listen.clone();
            let h_listen = http_listen.clone();
            let handle = tokio::spawn(async move {
                let _ = run_direct_listeners(a_listen, s_listen, h_listen).await;
            });
            Ok::<_, anyhow::Error>((accel, handle))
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
            backend: RunningBackend::Direct(accel),
            listener_handle,
            socks_listen: cfg.socks_listen.clone(),
            accel_listen: None,
        });
        return Ok(());
    }

    let relay = cfg
        .relay
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("relay is required when mode is not 'direct'"))?
        .to_string();

    let relay_lower = relay.to_ascii_lowercase();
    let is_ws = relay_lower.starts_with("ws://") || relay_lower.starts_with("wss://");
    if let Some(ref pin) = cfg.relay_spki_pin_sha256 {
        parse_spki_pin_sha256(pin)?;
        if !relay_lower.starts_with("wss://") {
            return Err(anyhow::anyhow!(
                "relay_spki_pin_sha256 requires a wss:// relay URL"
            ));
        }
    }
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
        relay_addr: relay,
        server_name: cfg.server_name.clone(),
        num_carriers: cfg.carriers.clamp(2, 16),
        optimistic_open: true,
        priority_scheduling: true,
        blackhole_watchdog: true,
        mss: Some(1280),
        auth_token: cfg.auth_token.take(),
        allow_insecure_ws: cfg.allow_insecure_ws,
        relay_spki_pin_sha256: cfg.relay_spki_pin_sha256.take(),
    };

    let socks_listen = cfg.socks_listen.clone();
    let accel_listen = cfg.accel_listen.clone();

    let listen_cfg = ClientListenConfig {
        socks_listen: socks_listen.clone(),
        http_listen: cfg.http_listen.clone(),
        accel_listen: accel_listen.clone(),
        control_listen: cfg.control_listen.take(),
        control_auth_token: cfg
            .control_auth_token
            .take()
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
        backend: RunningBackend::Relay(pool),
        listener_handle,
        socks_listen,
        accel_listen,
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
    ffi_guard("skymux_start", -99, || {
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
    })
}

/// Return live PoolMetrics as a newly allocated UTF-8 JSON string (free with `skymux_free_string`).
#[no_mangle]
pub extern "C" fn skymux_status_json() -> *mut c_char {
    ffi_guard("skymux_status_json", std::ptr::null_mut(), || {
        let (handle, backend) = {
            let guard = match state_lock().lock() {
                Ok(g) => g,
                Err(_) => return std::ptr::null_mut(),
            };
            let Some(inst) = guard.as_ref() else {
                return std::ptr::null_mut();
            };
            (inst.rt.handle().clone(), inst.backend.clone())
        };
        let serialized = match backend {
            RunningBackend::Relay(pool) => {
                let metrics = handle.block_on(pool.metrics());
                serde_json::to_string(&metrics)
            }
            RunningBackend::Direct(accel) => {
                let metrics = accel.metrics();
                serde_json::to_string(&metrics)
            }
        };
        match serialized {
            Ok(s) => CString::new(s)
                .map(|c| c.into_raw())
                .unwrap_or(std::ptr::null_mut()),
            Err(_) => std::ptr::null_mut(),
        }
    })
}

/// Return the redacted Flight Recorder DiagnosticBundle (`skymux-diagnostics-v1`) as a newly
/// allocated UTF-8 JSON string containing live metrics, paired Baseline-vs-SkyMux A/B probe
/// history, and recent structured events (free with `skymux_free_string`).
#[no_mangle]
pub extern "C" fn skymux_diagnostics_json() -> *mut c_char {
    ffi_guard("skymux_diagnostics_json", std::ptr::null_mut(), || {
        let (handle, backend) = {
            let guard = match state_lock().lock() {
                Ok(g) => g,
                Err(_) => return std::ptr::null_mut(),
            };
            let Some(inst) = guard.as_ref() else {
                return std::ptr::null_mut();
            };
            (inst.rt.handle().clone(), inst.backend.clone())
        };
        let serialized = match backend {
            RunningBackend::Relay(pool) => {
                let bundle = handle.block_on(pool.diagnostic_bundle());
                serde_json::to_string_pretty(&bundle)
            }
            RunningBackend::Direct(accel) => {
                let bundle = accel.diagnostic_bundle();
                serde_json::to_string_pretty(&bundle)
            }
        };
        match serialized {
            Ok(s) => CString::new(s)
                .map(|c| c.into_raw())
                .unwrap_or(std::ptr::null_mut()),
            Err(_) => std::ptr::null_mut(),
        }
    })
}

/// Run an interleaved Direct vs SkyMux SOCKS5 vs optional 1-RTT Edge A/B probe directly
/// in-process without opening a local cleartext control HTTP server.
///
/// `target_url` may be NULL or empty to use `DEFAULT_PROBE_URL`.
/// `rounds` may be 0 to default to 3 interleaved rounds.
/// Returns a newly allocated UTF-8 JSON string (free with `skymux_free_string`), or NULL on error.
///
/// # Safety
/// `target_url` must be either NULL or a valid, NUL-terminated UTF-8 C string
/// readable for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_run_ab_probe(
    target_url: *const c_char,
    rounds: u32,
) -> *mut c_char {
    ffi_guard("skymux_run_ab_probe", std::ptr::null_mut(), || {
        let url = if target_url.is_null() {
            DEFAULT_PROBE_URL.to_string()
        } else {
            match CStr::from_ptr(target_url).to_str() {
                Ok(s) if s.trim().is_empty() => DEFAULT_PROBE_URL.to_string(),
                Ok(s) => s.trim().to_string(),
                Err(e) => {
                    set_last_error(format!("invalid UTF-8 target_url: {e}"));
                    return std::ptr::null_mut();
                }
            }
        };
        let rounds = if rounds == 0 { 3usize } else { rounds as usize };

        let (handle, backend, socks_listen, accel_listen) = {
            let guard = match state_lock().lock() {
                Ok(g) => g,
                Err(_) => {
                    set_last_error("state mutex poisoned");
                    return std::ptr::null_mut();
                }
            };
            let Some(inst) = guard.as_ref() else {
                set_last_error("SkyMux daemon is not running");
                return std::ptr::null_mut();
            };
            (
                inst.rt.handle().clone(),
                inst.backend.clone(),
                inst.socks_listen.clone(),
                inst.accel_listen.clone(),
            )
        };

        let RunningBackend::Relay(pool) = backend else {
            set_last_error("A/B relay probe requires Relay Mode (pair a relay first)");
            return std::ptr::null_mut();
        };

        let result = handle.block_on(run_ab_probe(
            &pool,
            &socks_listen,
            accel_listen.as_deref(),
            &url,
            rounds,
        ));
        match result {
            Ok(run) => match serde_json::to_string_pretty(&run) {
                Ok(s) => CString::new(s)
                    .map(|c| c.into_raw())
                    .unwrap_or(std::ptr::null_mut()),
                Err(e) => {
                    set_last_error(format!("failed to serialize probe result: {e}"));
                    std::ptr::null_mut()
                }
            },
            Err(e) => {
                set_last_error(e.to_string());
                std::ptr::null_mut()
            }
        }
    })
}

/// Return last error message (free with `skymux_free_string`).
#[no_mangle]
pub extern "C" fn skymux_last_error() -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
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
    })) {
        Ok(ptr) => ptr,
        Err(_) => std::ptr::null_mut(),
    }
}

/// Stop the embedded SkyMux daemon and close all carriers.
#[no_mangle]
pub extern "C" fn skymux_stop() {
    ffi_guard("skymux_stop", (), || {
        if let Ok(mut guard) = state_lock().lock() {
            if let Some(inst) = guard.take() {
                inst.listener_handle.abort();
                inst.rt
                    .shutdown_timeout(std::time::Duration::from_millis(300));
            }
        }
    });
}

/// Free a string returned by `skymux_status_json`, `skymux_diagnostics_json`,
/// `skymux_run_ab_probe`, or `skymux_last_error`.
///
/// # Safety
/// `ptr` must be NULL or a pointer previously returned by this library
/// that has not already been freed.
#[no_mangle]
pub unsafe extern "C" fn skymux_free_string(ptr: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !ptr.is_null() {
            let _ = CString::from_raw(ptr);
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn lock_ffi_tests() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn take_last_error() -> Option<String> {
        let ptr = skymux_last_error();
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe { skymux_free_string(ptr) };
        Some(s)
    }

    #[test]
    fn ffi_guard_catches_panics_and_records_last_error() {
        let _guard = lock_ffi_tests();
        let rc = ffi_guard("test_panic_fn", -99, || -> i32 {
            panic!("simulated internal panic");
        });
        assert_eq!(rc, -99);
        let err = take_last_error().expect("expected last error after panic");
        assert!(
            err.contains("internal panic in test_panic_fn"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn loopback_bind_validation_rejects_non_loopback_and_hostnames() {
        assert!(validate_loopback_listen("socks_listen", "127.0.0.1:1080").is_ok());
        assert!(validate_loopback_listen("http_listen", "[::1]:8080").is_ok());

        for bad in [
            "0.0.0.0:1080",
            "[::]:8080",
            "192.168.1.10:8080",
            "10.0.0.2:19840",
            "localhost:8080",
            "not-an-addr",
        ] {
            let err = validate_loopback_listen("socks_listen", bad).unwrap_err();
            assert!(
                err.to_string().contains("loopback"),
                "expected loopback error for {bad}, got: {err}"
            );
        }
    }

    #[test]
    fn skymux_start_rejects_non_loopback_listeners() {
        let _guard = lock_ffi_tests();
        let cases = [
            serde_json::json!({
                "relay": "wss://relay.example.com/ws",
                "socks_listen": "0.0.0.0:1080",
                "http_listen": "127.0.0.1:8080"
            }),
            serde_json::json!({
                "relay": "wss://relay.example.com/ws",
                "socks_listen": "127.0.0.1:1080",
                "http_listen": "0.0.0.0:8080"
            }),
            serde_json::json!({
                "relay": "wss://relay.example.com/ws",
                "socks_listen": "127.0.0.1:1080",
                "http_listen": "127.0.0.1:8080",
                "accel_listen": "0.0.0.0:8081"
            }),
            serde_json::json!({
                "relay": "wss://relay.example.com/ws",
                "socks_listen": "127.0.0.1:1080",
                "http_listen": "127.0.0.1:8080",
                "control_listen": "0.0.0.0:19840"
            }),
        ];

        for cfg in cases {
            let cstr = CString::new(cfg.to_string()).unwrap();
            let rc = unsafe { skymux_start(cstr.as_ptr()) };
            assert_ne!(rc, 0, "expected non-zero rc for config {cfg}");
            let err = take_last_error().unwrap_or_default();
            assert!(
                err.contains("loopback"),
                "expected loopback error for {cfg}, got: {err}"
            );
        }
    }

    #[test]
    fn skymux_start_validates_spki_pin_and_requires_wss() {
        let _guard = lock_ffi_tests();
        let bad_pin_cfg = serde_json::json!({
            "relay": "wss://relay.example.com/ws",
            "relay_spki_pin_sha256": "sha256/not-valid"
        });
        let cstr = CString::new(bad_pin_cfg.to_string()).unwrap();
        let rc = unsafe { skymux_start(cstr.as_ptr()) };
        assert_ne!(rc, 0);

        let ws_pin_cfg = serde_json::json!({
            "relay": "ws://relay.example.com/ws",
            "relay_spki_pin_sha256": "sha256/QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE="
        });
        let cstr = CString::new(ws_pin_cfg.to_string()).unwrap();
        let rc = unsafe { skymux_start(cstr.as_ptr()) };
        assert_ne!(rc, 0);
        let err = take_last_error().unwrap_or_default();
        assert!(
            err.contains("wss://"),
            "expected wss:// error for SPKI pin on ws://, got: {err}"
        );
    }

    #[test]
    fn null_inputs_and_probe_when_stopped_are_safe() {
        let _guard = lock_ffi_tests();
        skymux_stop();
        assert_eq!(unsafe { skymux_start(std::ptr::null()) }, -1);
        unsafe { skymux_free_string(std::ptr::null_mut()) };
        let probe_ptr = unsafe { skymux_run_ab_probe(std::ptr::null(), 3) };
        assert!(probe_ptr.is_null());
        let err = take_last_error().unwrap_or_default();
        assert!(
            err.contains("not running"),
            "expected not-running error, got: {err}"
        );
    }

    #[test]
    fn ffi_config_zeroizes_auth_tokens_on_drop() {
        let mut cfg: FfiConfig = serde_json::from_str(
            r#"{
                "relay": "wss://relay.example.com/ws",
                "auth_token": "super-secret-relay-token",
                "control_auth_token": "super-secret-control-token"
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.auth_token.as_deref(), Some("super-secret-relay-token"));
        if let Some(ref mut tok) = cfg.auth_token {
            tok.zeroize();
            assert!(tok.is_empty());
        }
        drop(cfg);
    }

    #[test]
    fn direct_mode_starts_without_relay_and_reports_status() {
        let cfg = CString::new(
            r#"{
                "mode": "direct",
                "socks_listen": "127.0.0.1:0",
                "http_listen": "127.0.0.1:0"
            }"#,
        )
        .unwrap();
        let rc = unsafe { skymux_start(cfg.as_ptr()) };
        assert_eq!(rc, 0, "direct mode start failed: {:?}", take_last_error());

        let ptr = skymux_status_json();
        assert!(!ptr.is_null(), "expected direct mode status JSON");
        let status_str = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
        unsafe { skymux_free_string(ptr) };
        let parsed: serde_json::Value = serde_json::from_str(&status_str).unwrap();
        assert_eq!(parsed.get("mode").and_then(|v| v.as_str()), Some("direct"));
        assert_eq!(
            parsed.get("healthy_carriers").and_then(|v| v.as_u64()),
            Some(1)
        );

        skymux_stop();
    }
}
