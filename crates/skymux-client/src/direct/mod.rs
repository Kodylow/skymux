//! Direct Mode: a local proxy that connects straight to each site, with no relay.

mod accelerator;
mod answers;
mod destination;
mod dial;
mod dns;
mod far;
mod listeners;
#[cfg(test)]
mod tests;

pub use accelerator::{DirectAccelerator, DirectCounters};
