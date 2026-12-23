use crate::marshal::{
    c_str_to_str, ffi_guard, free_c_string, into_raw_c_string, last_error_c_string, set_last_error,
};
use crate::record;
use crate::runtime::{self, BackendSnapshot};
use skymux_client::DEFAULT_PROBE_URL;
use skymux_core::DeviceEvent;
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

/// Measure the Wi-Fi this device is on and save the record in the folder `dir`. Blocks for about a
/// minute, needs no running engine, and uses up to 35 MB. `context_json` is kept with the record
/// and may be NULL.
///
/// Returns a newly allocated UTF-8 JSON string (free with `skymux_free_string`): either
/// `{"record": {…}}`, or `{"error": "<code>"}` with `sign_in`, `offline`, `stopped`, `busy`,
/// `storage` or `failed`. NULL only for invalid arguments.
///
/// # Safety
/// `dir` must be NULL or a valid, NUL-terminated UTF-8 C string readable for the duration of this
/// call, and so must `context_json`.
#[no_mangle]
pub unsafe extern "C" fn skymux_record_wifi(
    dir: *const c_char,
    context_json: *const c_char,
) -> *mut c_char {
    ffi_guard("skymux_record_wifi", std::ptr::null_mut(), || {
        if dir.is_null() {
            set_last_error("dir pointer was NULL");
            return std::ptr::null_mut();
        }
        let context = if context_json.is_null() {
            Ok("null")
        } else {
            c_str_to_str(context_json)
        };
        let (Ok(dir), Ok(context)) = (c_str_to_str(dir), context) else {
            set_last_error("invalid UTF-8 argument");
            return std::ptr::null_mut();
        };
        match serde_json::from_str(context) {
            Ok(context) => into_raw_c_string(record::run(dir.as_ref(), context).to_string()),
            Err(e) => {
                set_last_error(format!("invalid context_json: {e}"));
                std::ptr::null_mut()
            }
        }
    })
}

/// Which step of 1 to 6 a recording is at, or 0 when there is none.
#[no_mangle]
pub extern "C" fn skymux_record_step() -> i32 {
    record::step()
}

/// Stop the recording in progress. Nothing is saved.
#[no_mangle]
pub extern "C" fn skymux_record_stop() {
    ffi_guard("skymux_record_stop", (), record::stop);
}

/// Stop the embedded SkyMux daemon and close all carriers.
#[no_mangle]
pub extern "C" fn skymux_stop() {
    ffi_guard("skymux_stop", (), runtime::stop);
}

/// Free a string returned by `skymux_status_json`, `skymux_diagnostics_json`,
/// `skymux_run_ab_probe`, `skymux_record_wifi`, or `skymux_last_error`.
///
/// # Safety
/// `ptr` must be NULL or a pointer previously returned by this library
/// that has not already been freed.
#[no_mangle]
pub unsafe extern "C" fn skymux_free_string(ptr: *mut c_char) {
    free_c_string(ptr);
}
