//! Replays a recording of a real connection between this machine and one program (`skymux-dev link`).
//!
//! `eval/recordings/README.md` describes the recordings and what a replay can't show.

mod recording;
#[cfg(target_os = "linux")]
mod replay;
#[cfg(target_os = "linux")]
mod schedule;
#[cfg(target_os = "linux")]
mod split;

pub use recording::Recording;
#[cfg(target_os = "linux")]
pub use replay::{run, Options};
