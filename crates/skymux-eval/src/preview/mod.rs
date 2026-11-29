//! Pure-Rust Replit runner and allowlisted Flight Deck Preview gateway.
//!
//! Modes (selected via `SKYMUX_MODE`):
//! - `geo-demo` (default): 600 ms GEO satellite simulator with 8 mTLS carriers,
//!   live E2E-TLS + 1-RTT Zstd Edge traffic, and periodic carrier blackholes so
//!   Flight Deck shows live satellite RTT, race wins, and automatic recovery.
//! - `demo`: fast local mTLS 1.3 relay + client (4 carriers, loopback-only proxy
//!   ports, Edge mode disabled).
//! - `relay-ws`: production WebSocket relay (`skymux relay-ws`) on `0.0.0.0:$PORT`
//!   using `SKYMUX_AUTH_TOKEN` (auto-selected when `REPLIT_DEPLOYMENT=1` and
//!   `SKYMUX_AUTH_TOKEN` is set).

mod demo;
mod gateway;
mod policy;
mod supervisor;

#[cfg(test)]
mod tests;

pub use gateway::{run_preview_gateway, run_preview_gateway_with_config};
pub use policy::{
    classify_preview_request, classify_preview_request_for, resolve_mode, PreviewExposure,
    PreviewGatewayConfig, RouteDecision, RunMode,
};
pub use supervisor::run_replit_supervisor;
