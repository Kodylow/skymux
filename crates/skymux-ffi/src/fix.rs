//! `skymux fix` for the apps. Independent of the engine: it works while SkyMux is off.

use crate::config::{parse_start_plan, Route};
use crate::job::Job;
use anyhow::{anyhow, Context};
use serde::Deserialize;
use serde_json::{json, Value};
use skymux_client::doctor::{
    examine, judge, treat, Counters, Device, Exam, Report, Stage, Treatment, Verdict,
};
use skymux_client::radio_info::RadioInfo;
use skymux_client::{share_checkup, LearningConfig};
use skymux_core::CarrierPool;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

static JOB: Job = Job::new();

/// What the app last said this device moved.
static TRAFFIC: Mutex<Option<Counters>> = Mutex::new(None);

/// The step after the check's own.
const TRYING: i32 = Stage::Uploading as i32 + 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    #[serde(default)]
    router: Option<Ipv4Addr>,
    #[serde(default)]
    name_servers: Vec<IpAddr>,
    #[serde(default)]
    wifi: RadioInfo,
    #[serde(default)]
    website: Option<String>,
    #[serde(default)]
    config: Option<Value>,
}

pub(crate) fn step() -> i32 {
    JOB.step()
}

pub(crate) fn stop() {
    JOB.stop();
}

pub(crate) fn traffic(received: u64, sent: u64) {
    *TRAFFIC.lock().unwrap_or_else(PoisonError::into_inner) = Some(Counters { received, sent });
}

pub(crate) fn run(options: &str) -> anyhow::Result<Value> {
    let options: Options = serde_json::from_str(options).context("invalid options_json")?;
    let (pool, lesson_file) = match options.config {
        Some(config) => {
            let plan = parse_start_plan(&config.to_string())?;
            (Some(plan.route), shares_at(plan.listen.learning))
        }
        None => (None, None),
    };
    let mut exam = Exam::new(Device {
        router: options.router,
        name_servers: options.name_servers,
        counters: Arc::new(|| *TRAFFIC.lock().unwrap_or_else(PoisonError::into_inner)),
        radio: options.wifi,
    });
    exam.site = options.website;
    exam.relay = match &pool {
        Some(Route::WebSocket(pool) | Route::Mtls(pool, _)) => host_and_port(&pool.relay_addr),
        _ => None,
    };
    match check(exam, pool) {
        Ok((verdict, treatment)) => {
            if let Some(file) = lesson_file {
                share(&file, &verdict, treatment.as_ref());
            }
            Ok(serde_json::to_value(Report::new(&verdict, treatment))?)
        }
        Err(code) => Ok(json!({ "error": code })),
    }
}

/// Where to keep the result for the relay, if the person agreed to share.
fn shares_at(learning: LearningConfig) -> Option<PathBuf> {
    learning.file.filter(|_| learning.share)
}

/// Keep the result for the relay. The person has agreed to share.
fn share(lesson_file: &Path, verdict: &Verdict, treatment: Option<&Treatment>) {
    let Some(found) = treatment.and_then(|t| t.to_share(verdict)) else {
        return;
    };
    // One result less for the relay is nothing the person has to know about.
    let _ = share_checkup(lesson_file, &found);
}

fn check(exam: Exam, route: Option<Route>) -> Result<(Verdict, Option<Treatment>), &'static str> {
    *TRAFFIC.lock().unwrap_or_else(PoisonError::into_inner) = None;
    JOB.run(async {
        let verdict = judge(&examine(&exam, |stage| JOB.at(stage as i32)).await);
        if verdict.is_blocked() {
            return (verdict, None);
        }
        JOB.at(TRYING);
        let boost = match route {
            None | Some(Route::Direct(_)) => None,
            Some(route) => Some(move || connect(route)),
        };
        let treatment = treat(&exam, &verdict, boost).await;
        (verdict, Some(treatment))
    })
}

fn connect(route: Route) -> anyhow::Result<Arc<CarrierPool>> {
    match route {
        Route::WebSocket(pool) => CarrierPool::start_ws(pool),
        Route::Mtls(pool, tls) => CarrierPool::start(pool, tls),
        Route::Direct(_) => Err(anyhow!("there is no server")),
    }
}

/// Of `wss://host/path`, `host:port` and the like.
fn host_and_port(relay: &str) -> Option<(String, u16)> {
    let (scheme, rest) = relay.split_once("://").unwrap_or(("", relay));
    let address = rest.split(['/', '?']).next()?;
    let usual = if scheme.eq_ignore_ascii_case("ws") {
        80
    } else {
        443
    };
    let (host, port) = match address.rsplit_once(':') {
        // An IPv6 address without a port ends in its own bracket.
        Some((host, port)) if !port.ends_with(']') => (host, port.parse().ok()?),
        _ => (address, usual),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (!host.is_empty()).then(|| (host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use skymux_client::doctor::{Cause, Finding, Fix, Trial};
    use skymux_client::recorder::Targets;

    #[test]
    fn the_relay_is_found_in_every_kind_of_address() {
        let found = |relay| host_and_port(relay).map(|(host, port)| format!("{host} {port}"));
        for (relay, expected) in [
            ("wss://r.example/ws", "r.example 443"),
            ("wss://r.example:8443/ws?a=b", "r.example 8443"),
            ("ws://127.0.0.1", "127.0.0.1 80"),
            ("r.example:443", "r.example 443"),
            ("wss://[2001:db8::1]/ws", "2001:db8::1 443"),
            ("wss://[2001:db8::1]:444/ws", "2001:db8::1 444"),
        ] {
            assert_eq!(found(relay).as_deref(), Some(expected), "{relay}");
        }
        assert_eq!(found("wss://"), None);
        assert_eq!(found("r.example:no"), None);
    }

    #[test]
    fn wrong_options_are_refused_before_anything_is_sent() {
        for wrong in ["", r#"{"site": "a.b"}"#, r#"{"config": {"rely": 1}}"#] {
            assert!(run(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_answer_has_words_for_each_cause_and_both_times() {
        let verdict = Verdict {
            findings: vec![Finding {
                cause: Cause::SlowNames,
                page_seconds: 2.5,
            }],
            internet_ms: Some(20.0),
            ..Verdict::default()
        };
        let treatment = Treatment {
            tried: Some(Fix::FastNames),
            page: Trial {
                without: 3.0,
                with: Some(1.0),
            },
        };
        let answer = serde_json::to_value(Report::new(&verdict, Some(treatment))).unwrap();
        assert_eq!(answer["findings"][0]["cause"], "slow_names");
        assert_eq!(answer["findings"][0]["title"], "Looking up websites");
        assert_eq!(answer["tried"], "fast_names");
        assert_eq!(answer["page_with"], 1.0);
        assert_eq!(answer["is_better"], true);
        assert_eq!(answer["download_mbps"], Value::Null);
    }

    #[test]
    fn a_result_is_kept_for_the_relay_only_by_choice() {
        let dir = std::env::temp_dir().join(format!("skymux-ffi-fix-{}", std::process::id()));
        let config = |share: bool| {
            let config = json!({
                "relay": "wss://r.example/mux", "server_name": "r.example", "auth_token": "t",
                "socks_listen": "127.0.0.1:0", "http_listen": "127.0.0.1:0",
                "lesson_file": dir.join("lesson"), "share_learning": share,
            });
            parse_start_plan(&config.to_string()).unwrap().listen
        };
        assert_eq!(shares_at(config(false).learning), None);
        let file = shares_at(config(true).learning).unwrap();

        let verdict = Verdict {
            internet_ms: Some(20.0),
            ..Verdict::default()
        };
        // Signed out or offline: nothing was tried, so there is nothing to tell.
        share(&file, &verdict, None);
        assert!(!dir.exists());
        let treatment = Treatment {
            tried: Some(Fix::TurnOnBoost),
            page: Trial {
                without: 3.1,
                with: Some(1.0),
            },
        };
        share(&file, &verdict, Some(&treatment));
        let kept = std::fs::read_to_string(dir.join("checkups")).unwrap();
        assert_eq!(
            kept,
            r#"{"checkup":{"slowest":null,"tried":"turn_on_boost","without":3.0,"with":1.0}}"#
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_check_can_be_stopped() {
        // Accepts connections and never answers, so the check waits here.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let mut exam = Exam::new(Device::default());
        exam.targets = Targets {
            portal_host: "127.0.0.1".to_string(),
            portal_port: port,
            speed_host: "127.0.0.1".to_string(),
            speed_port: port,
            packets: Vec::new(),
            ..Targets::default()
        };
        exam.public_names = ([127, 0, 0, 1], port).into();
        let running = std::thread::spawn(move || check(exam, None));
        while step() == 0 {
            std::thread::yield_now();
        }
        stop();
        assert_eq!(running.join().unwrap().err(), Some("stopped"));
        assert_eq!(step(), 0);
    }
}
