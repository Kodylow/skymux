//! The result of one check with its words, as the apps and `skymux fix --json` get it.

use super::advice::Advise;
use super::judge::Verdict;
use super::treat::Treatment;
use serde::Serialize;
use skymux_proto::checkup::{Cause, Fix};

#[derive(Debug, Serialize)]
pub struct Report {
    /// Worst first. Empty if nothing slows the connection down.
    pub findings: Vec<Part>,
    /// False if the network blocked part of the check.
    pub is_complete: bool,
    pub download_mbps: Option<f64>,
    pub upload_mbps: Option<f64>,
    pub wifi_ms: Option<f64>,
    pub internet_ms: Option<f64>,
    pub busy_ms: Option<f64>,
    pub tried: Option<Fix>,
    /// Boost fits what was found, but wasn't tried, as when there is no server yet.
    pub boost_may_help: bool,
    /// Seconds to open the test page.
    pub page_without: Option<f64>,
    pub page_with: Option<f64>,
    pub is_better: bool,
    /// Plain-language identification of this Wi-Fi and network environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_summary: Option<String>,
}

/// A part of the connection that is to blame.
#[derive(Debug, Serialize)]
pub struct Part {
    pub cause: Cause,
    pub page_seconds: f64,
    pub title: &'static str,
    pub explanation: &'static str,
    /// What only the person can do.
    pub you: String,
}

impl Report {
    pub fn new(verdict: &Verdict, treatment: Option<Treatment>) -> Self {
        let findings = verdict.findings.iter().map(|finding| {
            let advice = finding.cause.advice();
            Part {
                cause: finding.cause,
                page_seconds: finding.page_seconds,
                title: advice.title,
                explanation: advice.explanation,
                you: finding.cause.personalized_you(&verdict.radio),
            }
        });
        Self {
            findings: findings.collect(),
            is_complete: verdict.is_complete(),
            download_mbps: verdict.download_mbps,
            upload_mbps: verdict.upload_mbps,
            wifi_ms: verdict.wifi_ms,
            internet_ms: verdict.internet_ms,
            busy_ms: verdict.busy_ms,
            tried: treatment.and_then(|t| t.tried),
            boost_may_help: verdict.wants_boost()
                && treatment.is_some_and(|t| t.tried != Some(Fix::TurnOnBoost)),
            page_without: treatment.map(|t| t.page.without),
            page_with: treatment.and_then(|t| t.page.with),
            is_better: treatment.is_some_and(|t| t.page.is_better()),
            network_summary: verdict.network_summary.clone(),
        }
    }
}
