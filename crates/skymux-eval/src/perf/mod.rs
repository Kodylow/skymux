//! Repeatable performance baseline for the relay and client (`skymux-bench`).
//!
//! - `loopback`: throughput, CPU, allocations and connection setup with a free network.
//! - `satellite`: the same stack across a packet-level 600 ms link, next to a direct connection
//!   over that link. Linux and root only.

pub mod account;
#[cfg(target_os = "linux")]
pub mod link;
pub mod load;
mod loopback;
#[cfg(target_os = "linux")]
mod satellite;
pub mod stack;

use serde::Serialize;
use std::fmt::Write as _;

pub use loopback::run as run_loopback;
#[cfg(target_os = "linux")]
pub use satellite::run as run_satellite;

/// Every sample of one metric of one scenario.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub scenario: String,
    pub metric: String,
    pub samples: Vec<f64>,
}

impl Row {
    fn quantile(&self, q: f64) -> f64 {
        let mut s = self.samples.clone();
        s.sort_by(f64::total_cmp);
        s[((s.len() - 1) as f64 * q).round() as usize]
    }
}

/// Host settings that change the results; compare only reports where these match.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Environment {
    pub cpus: usize,
    /// `net.core.rmem_max` caps the socket buffers SkyMux asks for, and with them the speed of a
    /// carrier. Stock Linux has 212992.
    pub rmem_max: Option<String>,
    pub wmem_max: Option<String>,
    pub congestion_control: Option<String>,
}

impl Environment {
    pub fn detect() -> Self {
        let read = |path: &str| {
            let text = std::fs::read_to_string(format!("/proc/sys/net/{path}")).ok()?;
            Some(text.trim().to_string())
        };
        Self {
            cpus: std::thread::available_parallelism().map_or(0, usize::from),
            rmem_max: read("core/rmem_max"),
            wmem_max: read("core/wmem_max"),
            congestion_control: read("ipv4/tcp_congestion_control"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub environment: Environment,
    pub rows: Vec<Row>,
}

impl Report {
    pub fn add(&mut self, scenario: &str, metric: &str, value: f64) {
        self.extend(scenario, metric, &[value]);
    }

    fn extend(&mut self, scenario: &str, metric: &str, samples: &[f64]) {
        if samples.is_empty() {
            return;
        }
        match self
            .rows
            .iter_mut()
            .find(|r| r.scenario == scenario && r.metric == metric)
        {
            Some(row) => row.samples.extend_from_slice(samples),
            None => self.rows.push(Row {
                scenario: scenario.to_string(),
                metric: metric.to_string(),
                samples: samples.to_vec(),
            }),
        }
    }

    pub fn merge(&mut self, other: Report) {
        for r in other.rows {
            self.extend(&r.scenario, &r.metric, &r.samples);
        }
    }

    pub fn to_markdown(&self) -> String {
        let mut out = String::from(
            "| Scenario | Metric | Median | p95 | Min | Max | Samples |\n|---|---|---:|---:|---:|---:|---:|\n",
        );
        for r in &self.rows {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} |",
                r.scenario,
                r.metric,
                short(r.quantile(0.5)),
                short(r.quantile(0.95)),
                short(r.quantile(0.0)),
                short(r.quantile(1.0)),
                r.samples.len()
            );
        }
        out
    }
}

fn short(v: f64) -> String {
    match v.abs() {
        a if a >= 100.0 || v.fract() == 0.0 => format!("{v:.0}"),
        a if a >= 1.0 => format!("{v:.1}"),
        _ => format!("{v:.3}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_merges_samples_of_the_same_metric_and_prints_the_median() {
        let mut a = Report::default();
        a.add("download", "MB/s", 10.0);
        let mut b = Report::default();
        b.add("download", "MB/s", 30.0);
        b.add("download", "MB/s", 20.5);
        b.add("upload", "MB/s", 0.25);
        a.merge(b);
        let md = a.to_markdown();
        assert!(
            md.contains("| download | MB/s | 20.5 | 30 | 10 | 30 | 3 |"),
            "{md}"
        );
        assert!(
            md.contains("| upload | MB/s | 0.250 | 0.250 | 0.250 | 0.250 | 1 |"),
            "{md}"
        );
    }
}
