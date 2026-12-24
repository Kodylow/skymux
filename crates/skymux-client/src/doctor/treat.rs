//! Turns on the fix that fits the verdict, on this device's own ports, and measures pages with it.

use super::{compare, Advise, Cause, Exam, Fix, Trial, Verdict};
use crate::config::ClientListenConfig;
use crate::direct::DirectAccelerator;
use crate::engine::Engine;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use skymux_core::CarrierPool;
use skymux_proto::checkup::Checkup;
use std::sync::Arc;
use std::time::Duration;

/// How long a server may take to connect before Boost counts as unavailable.
const CONNECT_WAIT: Duration = Duration::from_secs(15);

/// Which fix was tried, and how pages opened without and with it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Treatment {
    /// `None` if SkyMux has no fix for what was found, or it couldn't start.
    pub tried: Option<Fix>,
    pub page: Trial,
}

impl Treatment {
    /// What people who agreed to share tell their relay. `None` if the check couldn't tell.
    pub fn to_share(&self, verdict: &Verdict) -> Option<Checkup> {
        let slowest = verdict.findings.first().map(|f| f.cause);
        let fixed = self.tried.zip(self.page.with);
        verdict
            .is_complete()
            .then(|| Checkup::new(slowest, fixed, self.page.without))
    }
}

/// Try what fits `verdict`. `boost` connects to the person's server and is only called if Boost may
/// help. Nothing stays on afterwards.
pub async fn treat(
    exam: &Exam,
    verdict: &Verdict,
    boost: Option<impl FnOnce() -> Result<Arc<CarrierPool>>>,
) -> Treatment {
    let running = match choose(verdict, boost.is_some()) {
        Some(fix) => match start(fix, exam, boost).await {
            Ok(engine) => Some((fix, engine)),
            Err(e) => {
                tracing::warn!(?fix, error = %format!("{e:#}"), "couldn't try a fix");
                None
            }
        },
        None => None,
    };
    let proxy = running.as_ref().map(|(_, engine)| engine.proxies().http);
    Treatment {
        page: compare(exam, proxy).await,
        tried: running.map(|(fix, _)| fix),
    }
}

/// Boost also looks names up elsewhere and picks IPv4 or IPv6 itself, so it covers the other fixes.
fn choose(verdict: &Verdict, has_boost: bool) -> Option<Fix> {
    let causes = || verdict.findings.iter().map(|f| f.cause);
    let can_boost = has_boost && causes().all(|c| c != Cause::BoostServer);
    let wanted: Vec<Fix> = causes().filter_map(|c| c.advice().fix).collect();
    if can_boost && wanted.contains(&Fix::TurnOnBoost) {
        return Some(Fix::TurnOnBoost);
    }
    // Pages without any fix show what turning Boost off does.
    let is_local = |fix: &Fix| matches!(fix, Fix::FastNames | Fix::TurnOn);
    wanted.into_iter().find(is_local)
}

async fn start(
    fix: Fix,
    exam: &Exam,
    boost: Option<impl FnOnce() -> Result<Arc<CarrierPool>>>,
) -> Result<Engine> {
    let listen = ClientListenConfig {
        socks_listen: "127.0.0.1:0".to_string(),
        http_listen: "127.0.0.1:0".to_string(),
        accel_listen: None,
        control_listen: None,
        ..ClientListenConfig::default()
    };
    if fix != Fix::TurnOnBoost {
        let accel = match fix {
            Fix::FastNames => DirectAccelerator::with_name_server(exam.public_names),
            _ => DirectAccelerator::new(),
        };
        return Engine::start(Arc::new(accel), listen).await;
    }
    let connect = boost.ok_or_else(|| anyhow!("there is no server"))?;
    let pool = connect()?;
    let connecting = async {
        while pool.metrics().await.healthy_carriers == 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(CONNECT_WAIT, connecting)
        .await
        .map_err(|_| anyhow!("the server doesn't answer"))?;
    Engine::start(pool, listen).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::Finding;

    #[test]
    fn the_fix_fits_what_was_found_and_what_there_is() {
        use Cause::*;
        let chosen = |causes: &[Cause], has_boost| {
            let findings = causes.iter().map(|&cause| Finding {
                cause,
                page_seconds: 1.0,
            });
            let verdict = Verdict {
                findings: findings.collect(),
                ..Verdict::default()
            };
            choose(&verdict, has_boost)
        };
        assert_eq!(chosen(&[], true), None);
        assert_eq!(chosen(&[SlowNames], true), Some(Fix::FastNames));
        assert_eq!(chosen(&[SlowNames, LineLoss], true), Some(Fix::TurnOnBoost));
        assert_eq!(chosen(&[LineLoss, SlowNames], false), Some(Fix::FastNames));
        assert_eq!(chosen(&[LineLoss], false), None);
        // Turning on the server that is itself to blame would make it worse.
        assert_eq!(chosen(&[BoostServer, LineLoss], true), None);
        assert_eq!(chosen(&[BrokenIpv6], false), Some(Fix::TurnOn));
    }
}
