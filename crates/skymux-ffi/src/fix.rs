//! `skymux fix` for the apps. Independent of the engine: it works while SkyMux is off.

use crate::config::{parse_start_plan, Route};
use crate::job::Job;
use anyhow::{anyhow, Context};
use serde::Deserialize;
use serde_json::{json, Value};
use skymux_client::doctor::{
    examine, judge, treat, Counters, Device, Exam, Finding, Fix, Stage, Treatment, Verdict,
};
use skymux_core::CarrierPool;
use std::net::{IpAddr, Ipv4Addr};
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
    let pool = match options.config {
        Some(config) => Some(parse_start_plan(&config.to_string())?.route),
        None => None,
    };
    let mut exam = Exam::new(Device {
        router: options.router,
        name_servers: options.name_servers,
        counters: Arc::new(|| *TRAFFIC.lock().unwrap_or_else(PoisonError::into_inner)),
    });
    exam.site = options.website;
    exam.relay = match &pool {
        Some(Route::WebSocket(pool) | Route::Mtls(pool, _)) => host_and_port(&pool.relay_addr),
        _ => None,
    };
    Ok(check(exam, pool).unwrap_or_else(|code| json!({ "error": code })))
}

fn check(exam: Exam, route: Option<Route>) -> Result<Value, &'static str> {
    *TRAFFIC.lock().unwrap_or_else(PoisonError::into_inner) = None;
    JOB.run(async {
        let verdict = judge(&examine(&exam, |stage| JOB.at(stage as i32)).await);
        if verdict.is_blocked() {
            return answer(&verdict, None);
        }
        JOB.at(TRYING);
        let boost = match route {
            None | Some(Route::Direct(_)) => None,
            Some(route) => Some(move || connect(route)),
        };
        let treatment = treat(&exam, &verdict, boost).await;
        answer(&verdict, Some(treatment))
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

fn answer(verdict: &Verdict, treatment: Option<Treatment>) -> Value {
    let finding = |f: &Finding| {
        let advice = f.cause.advice();
        json!({
            "cause": f.cause,
            "page_seconds": f.page_seconds,
            "title": advice.title,
            "explanation": advice.explanation,
            "you": advice.you,
        })
    };
    json!({
        "findings": verdict.findings.iter().map(finding).collect::<Vec<_>>(),
        "is_complete": verdict.is_complete(),
        "download_mbps": verdict.download_mbps,
        "upload_mbps": verdict.upload_mbps,
        "wifi_ms": verdict.wifi_ms,
        "internet_ms": verdict.internet_ms,
        "busy_ms": verdict.busy_ms,
        "tried": treatment.and_then(|t| t.tried),
        "boost_may_help": verdict.wants_boost() && treatment.is_some_and(|t| t.tried != Some(Fix::TurnOnBoost)),
        "page_without": treatment.map(|t| t.page.without),
        "page_with": treatment.and_then(|t| t.page.with),
        "is_better": treatment.is_some_and(|t| t.page.is_better()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use skymux_client::doctor::{Cause, Trial};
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
        let answer = answer(&verdict, Some(treatment));
        assert_eq!(answer["findings"][0]["cause"], "slow_names");
        assert_eq!(answer["findings"][0]["title"], "Looking up websites");
        assert_eq!(answer["tried"], "fast_names");
        assert_eq!(answer["page_with"], 1.0);
        assert_eq!(answer["is_better"], true);
        assert_eq!(answer["download_mbps"], Value::Null);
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
        assert_eq!(running.join().unwrap(), Err("stopped"));
        assert_eq!(step(), 0);
    }
}
