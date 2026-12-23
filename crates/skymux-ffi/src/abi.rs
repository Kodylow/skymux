use crate::marshal::{
    c_str_to_str, ffi_guard, free_c_string, into_raw_c_string, last_error_c_string, set_last_error,
};
use crate::runtime::{self, BackendSnapshot};
use skymux_client::DEFAULT_PROBE_URL;
use skymux_core::DeviceEvent;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::raw::c_char;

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
        let c_str = match c_str_to_str(config_json) {
            Ok(s) => s,
            Err(e) => {
                set_last_error(format!("invalid UTF-8 config_json: {e}"));
                return -2;
            }
        };
        match runtime::start(c_str) {
            Ok(()) => 0,
            Err(e) => {
                set_last_error(e.to_string());
                -3
            }
        }
    })
}

/// Carry the packets of a VPN interface through the running engine.
/// Returns 0 on success, non-zero on failure (call `skymux_last_error` for details).
///
/// # Safety
/// `fd` must be negative or an open file descriptor that nothing else will use or close: this
/// function takes ownership of it in every case. `options_json` must be either NULL or a valid,
/// NUL-terminated UTF-8 C string readable for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_attach_tun(fd: i32, options_json: *const c_char) -> i32 {
    ffi_guard("skymux_attach_tun", -99, || {
        if fd < 0 {
            set_last_error("invalid VPN file descriptor");
            return -1;
        }
        let fd = OwnedFd::from_raw_fd(fd);
        if options_json.is_null() {
            set_last_error("options_json pointer was NULL");
            return -1;
        }
        let options = match c_str_to_str(options_json) {
            Ok(s) => s,
            Err(e) => {
                set_last_error(format!("invalid UTF-8 options_json: {e}"));
                return -2;
            }
        };
        match runtime::attach_tun(fd, options) {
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
        runtime::serialize_backend_snapshot(BackendSnapshot::Status)
            .map(into_raw_c_string)
            .unwrap_or(std::ptr::null_mut())
    })
}

/// Return the redacted Flight Recorder DiagnosticBundle (`skymux-diagnostics-v1`) as a newly
/// allocated UTF-8 JSON string containing live metrics, paired Baseline-vs-SkyMux A/B probe
/// history, and recent structured events (free with `skymux_free_string`).
#[no_mangle]
pub extern "C" fn skymux_diagnostics_json() -> *mut c_char {
    ffi_guard("skymux_diagnostics_json", std::ptr::null_mut(), || {
        runtime::serialize_backend_snapshot(BackendSnapshot::Diagnostics)
            .map(into_raw_c_string)
            .unwrap_or(std::ptr::null_mut())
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
            match c_str_to_str(target_url) {
                Ok(s) if s.trim().is_empty() => DEFAULT_PROBE_URL.to_string(),
                Ok(s) => s.trim().to_string(),
                Err(e) => {
                    set_last_error(format!("invalid UTF-8 target_url: {e}"));
                    return std::ptr::null_mut();
                }
            }
        };
        let rounds = if rounds == 0 { 3usize } else { rounds as usize };

        match runtime::run_ab_probe_json(&url, rounds) {
            Ok(json) => into_raw_c_string(json),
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
    last_error_c_string()
}

/// Tell the running engine about a network or power change (`SKYMUX_NETWORK_*` and
/// `SKYMUX_DEVICE_WOKE` in `skymux.h`). Returns without blocking; unknown values are ignored.
#[no_mangle]
pub extern "C" fn skymux_network_event(event: i32) {
    ffi_guard("skymux_network_event", (), || {
        let event = match event {
            0 => DeviceEvent::NetworkLost,
            1 => DeviceEvent::NetworkChanged,
            2 => DeviceEvent::Woke,
            _ => return,
        };
        runtime::device_event(event);
    });
}

/// Stop the embedded SkyMux daemon and close all carriers.
#[no_mangle]
pub extern "C" fn skymux_stop() {
    ffi_guard("skymux_stop", (), runtime::stop);
}

/// Free a string returned by `skymux_status_json`, `skymux_diagnostics_json`,
/// `skymux_run_ab_probe`, or `skymux_last_error`.
///
/// # Safety
/// `ptr` must be NULL or a pointer previously returned by this library
/// that has not already been freed.
#[no_mangle]
pub unsafe extern "C" fn skymux_free_string(ptr: *mut c_char) {
    free_c_string(ptr);
}
