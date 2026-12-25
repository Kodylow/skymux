use crate::fix;
use crate::marshal::{
    ascii_json, c_str_to_str, ffi_guard, free_c_string, into_raw_c_string, last_error_c_string,
    set_last_error,
};
use crate::pack;
use crate::record;
use crate::runtime;
use anyhow::Context;
use serde::Serialize;
use skymux_client::{
    change_pack_list, is_page_saved, pack_status, receive_pages, remove_page, send_pages,
    SaveError, SavedPages, DEFAULT_PROBE_URL,
};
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
                set_last_error(format!("{e:#}"));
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

/// Return the live status, with the same fields in both modes, as a newly allocated UTF-8 JSON string (free with `skymux_free_string`).
#[no_mangle]
pub extern "C" fn skymux_status_json() -> *mut c_char {
    ffi_guard("skymux_status_json", std::ptr::null_mut(), || {
        runtime::status_json()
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
        runtime::diagnostics_json()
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

        match runtime::speed_test_json(&url, rounds) {
            Ok(json) => into_raw_c_string(json),
            Err(e) => {
                set_last_error(e.to_string());
                std::ptr::null_mut()
            }
        }
    })
}

/// Read a string argument, noting an error when it is NULL or not UTF-8.
///
/// # Safety
/// `ptr` must be NULL or a valid, NUL-terminated C string readable for `'a`.
unsafe fn read_arg<'a>(name: &str, ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        set_last_error(format!("{name} was NULL"));
        return None;
    }
    c_str_to_str(ptr)
        .map_err(|e| set_last_error(format!("invalid UTF-8 {name}: {e}")))
        .ok()
}

/// Save the page at `url` on this device, or bring its saved copy up to date. Returns
/// `SKYMUX_SAVE_OK` or another `SKYMUX_SAVE_*` value; `skymux_last_error` then has a sentence.
///
/// # Safety
/// Every argument must be NULL or a valid, NUL-terminated C string readable for the duration of
/// this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_save_page(
    url: *const c_char,
    user_agent: *const c_char,
    accept_language: *const c_char,
) -> i32 {
    ffi_guard("skymux_save_page", -99, || {
        let (Some(url), Some(user_agent), Some(accept_language)) = (
            read_arg("url", url),
            read_arg("user_agent", user_agent),
            read_arg("accept_language", accept_language),
        ) else {
            return -1;
        };
        let Err(error) = runtime::save_page(url, user_agent, accept_language) else {
            return 0;
        };
        set_last_error(error.to_string());
        match error {
            SaveError::NoRelay => 1,
            SaveError::NotAnAddress => 2,
            SaveError::PrivateAddress => 3,
            SaveError::TurnedOff => 4,
            SaveError::NoSimpleVersion => 5,
            SaveError::NotLoaded(_) => 6,
            SaveError::Full => 7,
            SaveError::Storage(_) => 8,
        }
    })
}

/// Return the pages saved in the folder `dir` as a newly allocated JSON array, newest first (free
/// with `skymux_free_string`), or NULL on error. Works without a running engine.
///
/// # Safety
/// `dir` must be NULL or a valid, NUL-terminated C string readable for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_saved_pages_json(dir: *const c_char) -> *mut c_char {
    ffi_guard("skymux_saved_pages_json", std::ptr::null_mut(), || {
        let Some(dir) = read_arg("dir", dir) else {
            return std::ptr::null_mut();
        };
        json_answer("cannot read saved pages", SavedPages::new(dir).list())
    })
}

/// Return the page at `url` from the folder `dir` as a newly allocated JSON object with its `html`
/// (free with `skymux_free_string`), or NULL when it is not saved. Works without a running engine.
///
/// # Safety
/// Both arguments must be NULL or valid, NUL-terminated C strings readable for the duration of
/// this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_saved_page_json(
    dir: *const c_char,
    url: *const c_char,
) -> *mut c_char {
    ffi_guard("skymux_saved_page_json", std::ptr::null_mut(), || {
        let (Some(dir), Some(url)) = (read_arg("dir", dir), read_arg("url", url)) else {
            return std::ptr::null_mut();
        };
        let page = SavedPages::new(dir).copy(url);
        json_answer("cannot open the page", page.context("it is not saved"))
    })
}

/// `value` as JSON, or NULL with an error that starts with `failure`.
fn json_answer<T: Serialize, E: Into<anyhow::Error>>(
    failure: &str,
    value: Result<T, E>,
) -> *mut c_char {
    let json = value
        .map_err(Into::into)
        .and_then(|value| Ok(serde_json::to_string(&value)?));
    match json {
        Ok(json) => into_raw_c_string(ascii_json(&json)),
        Err(e) => {
            set_last_error(format!("{failure}: {e:#}"));
            std::ptr::null_mut()
        }
    }
}

/// Return what SkyMux packs in the folder `dir` by itself, and the pages that still have to load,
/// as a newly allocated JSON object (free with `skymux_free_string`), or NULL on error. Works
/// without a running engine.
///
/// # Safety
/// `dir` must be NULL or a valid, NUL-terminated C string readable for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_pack_json(dir: *const c_char) -> *mut c_char {
    ffi_guard("skymux_pack_json", std::ptr::null_mut(), || {
        let Some(dir) = read_arg("dir", dir) else {
            return std::ptr::null_mut();
        };
        json_answer(
            "cannot read the packing list",
            pack_status(&SavedPages::new(dir)),
        )
    })
}

/// Change what SkyMux packs in the folder `dir`. `change_json` is described in `skymux.h`. Returns
/// 0, or non-zero on error. Works without a running engine; a running one acts on it at once.
///
/// # Safety
/// Both arguments must be NULL or valid, NUL-terminated C strings readable for the duration of
/// this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_pack_change(dir: *const c_char, change_json: *const c_char) -> i32 {
    ffi_guard("skymux_pack_change", -99, || {
        let (Some(dir), Some(change)) =
            (read_arg("dir", dir), read_arg("change_json", change_json))
        else {
            return -1;
        };
        let change = serde_json::from_str(change).map_err(anyhow::Error::from);
        match change.and_then(|change| change_pack_list(&SavedPages::new(dir), change)) {
            Ok(()) => {
                runtime::pack_list_changed();
                0
            }
            Err(e) => {
                set_last_error(format!("cannot change the packing list: {e:#}"));
                -2
            }
        }
    })
}

/// Load the pages that are due, over connections of its own. Blocks until they are stored, which
/// can take minutes. Returns a newly allocated JSON object (free with `skymux_free_string`), or
/// NULL on error.
///
/// # Safety
/// Every pointer must be NULL or a valid, NUL-terminated C string readable for the duration of
/// this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_pack(
    config_json: *const c_char,
    user_agent: *const c_char,
    accept_language: *const c_char,
    is_metered: i32,
) -> *mut c_char {
    ffi_guard("skymux_pack", std::ptr::null_mut(), || {
        let (Some(config), Some(user_agent), Some(accept_language)) = (
            read_arg("config_json", config_json),
            read_arg("user_agent", user_agent),
            read_arg("accept_language", accept_language),
        ) else {
            return std::ptr::null_mut();
        };
        let report = pack::run(config, user_agent, accept_language, is_metered != 0);
        json_answer("cannot pack", report)
    })
}

/// End the packing in progress. Pages that have arrived stay.
#[no_mangle]
pub extern "C" fn skymux_pack_stop() {
    ffi_guard("skymux_pack_stop", (), pack::stop);
}

/// Return 1 when the page at `url` is saved in the folder `dir`, 0 when it is not, or a negative
/// number for a bad argument. Works without a running engine.
///
/// # Safety
/// Both arguments must be NULL or valid, NUL-terminated C strings readable for the duration of
/// this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_is_page_saved(dir: *const c_char, url: *const c_char) -> i32 {
    ffi_guard("skymux_is_page_saved", -99, || {
        let (Some(dir), Some(url)) = (read_arg("dir", dir), read_arg("url", url)) else {
            return -1;
        };
        i32::from(is_page_saved(&SavedPages::new(dir), url))
    })
}

/// Write the page at `url`, or every page that someone asked for if `url` is NULL, from the folder
/// `dir` to the file `path`. Returns 0, or non-zero on error. Works without a running engine.
///
/// # Safety
/// `url` may be NULL. Every other argument must be NULL or a valid, NUL-terminated C string readable
/// for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_send_pages(
    dir: *const c_char,
    url: *const c_char,
    path: *const c_char,
) -> i32 {
    ffi_guard("skymux_send_pages", -99, || {
        let (Some(dir), Some(path)) = (read_arg("dir", dir), read_arg("path", path)) else {
            return -1;
        };
        let url = if url.is_null() {
            None
        } else {
            let Some(url) = read_arg("url", url) else {
                return -1;
            };
            Some(url)
        };
        let file = std::fs::File::create(path).map(std::io::BufWriter::new);
        let sent = file.and_then(|mut file| send_pages(&SavedPages::new(dir), url, &mut file));
        match sent {
            Ok(()) => 0,
            Err(e) => {
                set_last_error(format!("cannot send saved pages: {e}"));
                -2
            }
        }
    })
}

/// Keep the pages in the file `path`, which another device sent, in the folder `dir`. Removes the
/// file, also when it holds no pages. Returns what
/// became of them as a newly allocated JSON object (free with `skymux_free_string`), or NULL on
/// error. Works without a running engine.
///
/// # Safety
/// Both arguments must be NULL or valid, NUL-terminated C strings readable for the duration of
/// this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_receive_pages(
    dir: *const c_char,
    path: *const c_char,
) -> *mut c_char {
    ffi_guard("skymux_receive_pages", std::ptr::null_mut(), || {
        let (Some(dir), Some(path)) = (read_arg("dir", dir), read_arg("path", path)) else {
            return std::ptr::null_mut();
        };
        let file = std::fs::File::open(path);
        // Before it is read: if a file ever ends the process, it must not be there the next time.
        let _ = std::fs::remove_file(path);
        let received = file
            .and_then(|file| receive_pages(&SavedPages::new(dir), std::io::BufReader::new(file)));
        json_answer("cannot add these pages", received)
    })
}

/// Remove a saved page from the folder `dir`. Returns 0, also when it was not there, or non-zero
/// on error. Works without a running engine.
///
/// # Safety
/// Both arguments must be NULL or valid, NUL-terminated C strings readable for the duration of
/// this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_remove_saved_page(dir: *const c_char, url: *const c_char) -> i32 {
    ffi_guard("skymux_remove_saved_page", -99, || {
        let (Some(dir), Some(url)) = (read_arg("dir", dir), read_arg("url", url)) else {
            return -1;
        };
        match remove_page(&SavedPages::new(dir), url) {
            Ok(_) => 0,
            Err(e) => {
                set_last_error(format!("cannot remove the saved page: {e}"));
                -2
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

/// Use a second network of the device beside the main one, or stop when `options_json` is NULL.
/// Returns 0 on success, non-zero on failure (call `skymux_last_error` for details).
///
/// # Safety
/// `options_json` must be NULL or a valid, NUL-terminated C string readable for the duration of
/// this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_use_extra_network(options_json: *const c_char) -> i32 {
    ffi_guard("skymux_use_extra_network", -99, || {
        let options = if options_json.is_null() {
            None
        } else {
            match read_arg("options_json", options_json) {
                Some(options) => Some(options),
                None => return -1,
            }
        };
        match runtime::use_extra_network(options) {
            Ok(()) => 0,
            Err(e) => {
                set_last_error(e.to_string());
                -3
            }
        }
    })
}

/// Replace the sites that the running engine opens without the relay. Returns 0 on success, non-zero
/// on failure (call `skymux_last_error` for details), and then the old list stays.
///
/// # Safety
/// `sites_json` must be a valid, NUL-terminated C string readable for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_set_direct_sites(sites_json: *const c_char) -> i32 {
    ffi_guard("skymux_set_direct_sites", -99, || {
        let Some(sites) = read_arg("sites_json", sites_json) else {
            return -1;
        };
        match runtime::set_direct_sites(sites) {
            Ok(()) => 0,
            Err(e) => {
                set_last_error(e.to_string());
                -3
            }
        }
    })
}

/// Tell the running engine whether data costs money on the current network. It packs pages by itself
/// only after it was told so. Returns without blocking, and does nothing when the engine is stopped.
#[no_mangle]
pub extern "C" fn skymux_set_metered(is_metered: i32) {
    ffi_guard("skymux_set_metered", (), || {
        runtime::set_metered(is_metered != 0);
    });
}

/// Start or stop loading the pages that an open Express page links to. Off after every start.
/// Returns without blocking, and does nothing when the engine is stopped.
#[no_mangle]
pub extern "C" fn skymux_load_next_pages(on: i32) {
    ffi_guard("skymux_load_next_pages", (), || {
        runtime::load_next_pages(on != 0);
    });
}

/// Tell the engine which DNS servers the network has now. Returns 0 on success, -1 for a missing or
/// unreadable argument and -3 for anything but a list of addresses.
///
/// # Safety
/// `servers_json` must be null or point to a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn skymux_use_dns_servers(servers_json: *const c_char) -> i32 {
    ffi_guard("skymux_use_dns_servers", -99, || {
        let Some(servers) = read_arg("servers_json", servers_json) else {
            return -1;
        };
        match runtime::use_dns_servers(servers) {
            Ok(()) => 0,
            Err(e) => {
                set_last_error(e.to_string());
                -3
            }
        }
    })
}

/// Start or stop looking websites up at Cloudflare while there is no relay. Off after every start.
/// Returns without blocking, and does nothing when the engine is stopped.
#[no_mangle]
pub extern "C" fn skymux_use_fast_names(on: i32) {
    ffi_guard("skymux_use_fast_names", (), || {
        runtime::use_fast_names(on != 0);
    });
}

/// Start or stop trying settings and telling the relay how they did, in the running engine. Call it
/// only with what the person chose. Returns without blocking, and does nothing when the engine is
/// stopped.
#[no_mangle]
pub extern "C" fn skymux_share_learning(share: i32) {
    ffi_guard("skymux_share_learning", (), || {
        runtime::share_learning(share != 0);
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

/// Find out why the internet is slow here, and try the fix that fits. Blocks for up to a minute,
/// needs no running engine, and uses up to 60 MB. The keys of `options_json` and of the answer are
/// described in skymux.h.
///
/// Returns a newly allocated UTF-8 JSON string (free with `skymux_free_string`), or NULL for
/// invalid arguments.
///
/// # Safety
/// `options_json` must be NULL or a valid, NUL-terminated UTF-8 C string readable for the duration
/// of this call.
#[no_mangle]
pub unsafe extern "C" fn skymux_fix(options_json: *const c_char) -> *mut c_char {
    ffi_guard("skymux_fix", std::ptr::null_mut(), || {
        if options_json.is_null() {
            set_last_error("options_json pointer was NULL");
            return std::ptr::null_mut();
        }
        let answer = c_str_to_str(options_json)
            .map_err(anyhow::Error::from)
            .and_then(fix::run);
        match answer {
            Ok(answer) => into_raw_c_string(ascii_json(&answer.to_string())),
            Err(e) => {
                set_last_error(format!("{e:#}"));
                std::ptr::null_mut()
            }
        }
    })
}

/// Which step of 1 to 5 `skymux_fix` is at, or 0 when it isn't running.
#[no_mangle]
pub extern "C" fn skymux_fix_step() -> i32 {
    fix::step()
}

/// Stop `skymux_fix`.
#[no_mangle]
pub extern "C" fn skymux_fix_stop() {
    ffi_guard("skymux_fix_stop", (), fix::stop);
}

/// Tell `skymux_fix` how many bytes this device has received and sent in all, as the system counts
/// them. Call it several times a second while that runs, on systems that hide the counters from us.
#[no_mangle]
pub extern "C" fn skymux_fix_traffic(received: u64, sent: u64) {
    ffi_guard("skymux_fix_traffic", (), || fix::traffic(received, sent));
}

/// Stop the embedded SkyMux daemon and close all carriers.
#[no_mangle]
pub extern "C" fn skymux_stop() {
    ffi_guard("skymux_stop", (), runtime::stop);
}

/// Free a string returned by `skymux_status_json`, `skymux_diagnostics_json`,
/// `skymux_run_ab_probe`, `skymux_saved_pages_json`, `skymux_saved_page_json`, `skymux_receive_pages`, `skymux_pack_json`, `skymux_pack`, `skymux_record_wifi`, `skymux_fix`, or `skymux_last_error`.
///
/// # Safety
/// `ptr` must be NULL or a pointer previously returned by this library
/// that has not already been freed.
#[no_mangle]
pub unsafe extern "C" fn skymux_free_string(ptr: *mut c_char) {
    free_c_string(ptr);
}
