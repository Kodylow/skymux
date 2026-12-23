//! Recording the Wi-Fi from an app. Independent of the engine: it works while SkyMux is off.

use serde_json::{json, Value};
use skymux_client::recorder::{record, store, Plan, RecordError, Targets};
use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Mutex;
use tokio::sync::oneshot;

/// The step in progress, or 0 when nothing is being recorded.
static STEP: AtomicI32 = AtomicI32::new(0);

/// Stops the recording in progress. `Some` exactly while there is one.
static STOP: Mutex<Option<oneshot::Sender<()>>> = Mutex::new(None);

fn stop_slot() -> std::sync::MutexGuard<'static, Option<oneshot::Sender<()>>> {
    STOP.lock().unwrap_or_else(|e| e.into_inner())
}

/// Clears both statics when a recording ends, however it ends.
struct Running;

impl Drop for Running {
    fn drop(&mut self) {
        STEP.store(0, Ordering::Relaxed);
        *stop_slot() = None;
    }
}

pub(crate) fn step() -> i32 {
    STEP.load(Ordering::Relaxed)
}

pub(crate) fn stop() {
    // The slot is cleared by the recording itself, so that a new one can't start before it ended.
    if let Some(sender) = stop_slot().as_mut() {
        let (used, _) = oneshot::channel();
        let _ = std::mem::replace(sender, used).send(());
    }
}

/// `{"record": …}` once it is saved in `dir`, or `{"error": "<code>"}`.
pub(crate) fn run(dir: &Path, context: Value) -> Value {
    match run_and_save(dir, context, &Targets::default()) {
        Ok(record) => json!({ "record": record }),
        Err(code) => json!({ "error": code }),
    }
}

fn run_and_save(dir: &Path, context: Value, targets: &Targets) -> Result<Value, &'static str> {
    let (sender, mut stopped) = oneshot::channel();
    {
        let mut slot = stop_slot();
        if slot.is_some() {
            return Err("busy");
        }
        *slot = Some(sender);
    }
    let _running = Running;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "failed")?;
    let plan = Plan::default();
    let result = runtime.block_on(async {
        let recording = record(targets, &plan, context, |step| {
            STEP.store(step as i32, Ordering::Relaxed);
        });
        tokio::select! {
            result = recording => Some(result),
            _ = &mut stopped => None,
        }
    });
    // A lookup that hangs would otherwise keep this call from returning.
    runtime.shutdown_background();
    let record = match result {
        None => return Err("stopped"),
        Some(Err(RecordError::SignInNeeded)) => return Err("sign_in"),
        Some(Err(RecordError::Offline)) => return Err("offline"),
        Some(Ok(record)) => record,
    };
    store::save(dir, &record).map_err(|_| "storage")?;
    serde_json::to_value(&record).map_err(|_| "failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn one_recording_at_a_time_and_it_can_be_stopped() {
        // Accepts connections and never answers, so the recording can only end by being stopped.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let targets = Targets {
            portal_host: "127.0.0.1".to_string(),
            portal_port: port,
            speed_host: "127.0.0.1".to_string(),
            speed_port: port,
            held_ports: Vec::new(),
            ..Targets::default()
        };
        let dir = std::env::temp_dir().join("skymux-ffi-never-written");
        let started = Instant::now();
        let running = std::thread::spawn({
            let (dir, targets) = (dir.clone(), targets.clone());
            move || run_and_save(&dir, Value::Null, &targets)
        });
        while step() == 0 {
            assert!(started.elapsed() < Duration::from_secs(5), "never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(run_and_save(&dir, Value::Null, &targets), Err("busy"));
        stop();
        stop();
        assert_eq!(running.join().unwrap(), Err("stopped"));
        assert!(started.elapsed() < Duration::from_secs(6));
        assert_eq!(step(), 0);
        assert!(!dir.exists());
    }
}
