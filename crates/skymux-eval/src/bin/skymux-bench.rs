//! Performance baseline for SkyMux. See `skymux_eval::perf`.
//!
//! ```text
//! cargo run --release -p skymux-eval --bin skymux-bench -- <loopback|satellite> [runs] [out.json]
//! ```

use anyhow::{bail, Context, Result};
use skymux_eval::perf::{account::CountingAllocator, run_loopback, Environment, Report};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const USAGE: &str = "usage: skymux-bench <loopback|satellite> [runs] [out.json]";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let suite: fn() -> Result<Report> = match args.next().as_deref() {
        Some("loopback") => run_loopback,
        #[cfg(target_os = "linux")]
        Some("satellite") => skymux_eval::perf::run_satellite,
        #[cfg(not(target_os = "linux"))]
        Some("satellite") => bail!("the satellite suite needs Linux network namespaces"),
        _ => bail!(USAGE),
    };
    let runs: usize = args.next().map_or(Ok(3), |v| v.parse()).context(USAGE)?;
    if runs == 0 {
        bail!(USAGE);
    }
    let mut report = Report {
        environment: Environment::detect(),
        ..Report::default()
    };
    eprintln!("{:?}", report.environment);
    for _ in 0..runs {
        report.merge(suite()?);
    }
    if let Some(path) = args.next() {
        std::fs::write(&path, serde_json::to_string_pretty(&report)?)
            .with_context(|| format!("write {path}"))?;
    }
    print!("{}", report.to_markdown());
    Ok(())
}
