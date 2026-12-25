//! LAB ONLY, never merged: writes what happens to each stream, with times, to the file in SKTRACE.
use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static OUT: OnceLock<Option<Mutex<BufWriter<File>>>> = OnceLock::new();

pub fn note(what: std::fmt::Arguments<'_>) {
    let out = OUT.get_or_init(|| {
        let path = std::env::var_os("SKTRACE")?;
        Some(Mutex::new(BufWriter::with_capacity(
            1 << 16,
            File::create(path).ok()?,
        )))
    });
    if let Some(out) = out {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros() as f64
            / 1000.0;
        let mut out = out.lock().unwrap();
        let _ = writeln!(out, "{ms:.1} {what}");
        static LAST: Mutex<f64> = Mutex::new(0.0);
        let mut last = LAST.lock().unwrap();
        if ms - *last > 100.0 {
            *last = ms;
            let _ = out.flush();
        }
    }
}

/// Which experiment runs: SKV as a set of letters.
pub fn on(letter: char) -> bool {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| std::env::var("SKV").unwrap_or_default())
        .contains(letter)
}
