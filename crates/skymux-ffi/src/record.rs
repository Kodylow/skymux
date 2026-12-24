//! Recording the Wi-Fi from an app. Independent of the engine: it works while SkyMux is off.

use crate::job::Job;
use serde_json::{json, Value};
use skymux_client::recorder::{record, store, Plan, RecordError, Targets};
use std::path::Path;

static JOB: Job = Job::new();

pub(crate) fn step() -> i32 {
    JOB.step()
}

pub(crate) fn stop() {
    JOB.stop();
}

/// `{"record": …}` once it is saved in `dir`, or `{"error": "<code>"}`.
pub(crate) fn run(dir: &Path, context: Value) -> Value {
    match run_and_save(dir, context, &Targets::default()) {
        Ok(record) => json!({ "record": record }),
        Err(code) => json!({ "error": code }),
    }
}

fn run_and_save(dir: &Path, context: Value, targets: &Targets) -> Result<Value, &'static str> {
    let plan = Plan::default();
    let result = JOB.run(record(targets, &plan, context, |step| JOB.at(step as i32)))?;
    let record = match result {
        Err(RecordError::SignInNeeded) => return Err("sign_in"),
        Err(RecordError::Offline) => return Err("offline"),
        Ok(record) => record,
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
