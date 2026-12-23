use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, OnceLock};

static LAST_ERR: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn last_error_lock() -> &'static Mutex<Option<String>> {
    LAST_ERR.get_or_init(|| Mutex::new(None))
}

pub(crate) fn set_last_error(msg: impl Into<String>) {
    if let Ok(mut guard) = last_error_lock().lock() {
        *guard = Some(msg.into());
    }
}

/// Catch any Rust panic before crossing the C-FFI boundary (unwinding into C/JNI is UB).
pub(crate) fn ffi_guard<T>(fn_name: &str, on_panic: T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(val) => val,
        Err(_) => {
            set_last_error(format!("internal panic in {fn_name}"));
            on_panic
        }
    }
}

/// Convert a Rust `String` into a heap-allocated NUL-terminated C string, or NULL if it contains
/// an interior NUL byte.
pub(crate) fn into_raw_c_string(s: String) -> *mut c_char {
    CString::new(s)
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

/// Write everything outside ASCII as escapes. Java reads C strings in its own form of UTF-8, which
/// has no room for emoji, and page titles are full of them.
pub(crate) fn ascii_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// Read the last recorded error as a newly allocated C string, or NULL if none.
pub(crate) fn last_error_c_string() -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        let guard = match last_error_lock().lock() {
            Ok(g) => g,
            Err(_) => return std::ptr::null_mut(),
        };
        match guard.as_deref() {
            Some(s) => into_raw_c_string(s.to_owned()),
            None => std::ptr::null_mut(),
        }
    })) {
        Ok(ptr) => ptr,
        Err(_) => std::ptr::null_mut(),
    }
}

/// Safely read a non-NULL UTF-8 C string pointer.
///
/// # Safety
/// `ptr` must be non-NULL and point to a valid, NUL-terminated C string readable for `'a`.
pub(crate) unsafe fn c_str_to_str<'a>(ptr: *const c_char) -> Result<&'a str, std::str::Utf8Error> {
    CStr::from_ptr(ptr).to_str()
}

/// Free a C string previously allocated by `into_raw_c_string`.
///
/// # Safety
/// `ptr` must be NULL or a pointer previously returned by `into_raw_c_string`
/// that has not already been freed.
pub(crate) unsafe fn free_c_string(ptr: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !ptr.is_null() {
            let _ = CString::from_raw(ptr);
        }
    }));
}
