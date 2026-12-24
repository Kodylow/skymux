//! Runs the check behind `skymux fix` in simulated homes whose fault is known, and counts how often
//! it names the right cause.
//!
//! Linux only, needs root, and lets every program on this computer use Cubic and BBR:
//! `doctor_lab run --from SEED --count N [--jobs N] > runs.jsonl` takes about 15 seconds a home.
//! `doctor_lab score runs.jsonl [--wrong]` judges saved runs again, in a moment.
//! `doctor_lab case --seed SEED` runs one. With `--fix`, `run` and `case` also try the fix that fits and
//! compare pages with and without it, which takes up to a minute more.

#[cfg(target_os = "linux")]
#[path = "doctor_lab/cases.rs"]
mod cases;
#[cfg(target_os = "linux")]
#[path = "doctor_lab/home.rs"]
mod home;
#[cfg(target_os = "linux")]
#[path = "lossy_link/link.rs"]
#[allow(dead_code)]
mod link;
#[cfg(target_os = "linux")]
#[path = "doctor_lab/run.rs"]
mod run;
#[cfg(target_os = "linux")]
#[path = "doctor_lab/score.rs"]
mod score;
#[cfg(target_os = "linux")]
#[path = "doctor_lab/servers.rs"]
mod servers;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    run::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("doctor_lab needs Linux network namespaces and TUN devices");
}
