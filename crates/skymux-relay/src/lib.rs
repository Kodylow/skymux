//! The ground end of a SkyMux tunnel. Payments, pages and reports plug in through [`App`].

mod app;
mod ask;
mod auth;
#[cfg(target_os = "linux")]
mod bridge;
mod calls;
mod carrier;
mod config;
mod cores;
mod detour;
mod device_token;
mod dns;
mod edge;
mod express;
mod http;
mod machine;
#[cfg(target_os = "linux")]
mod nitro;
mod origin;
mod owner;
mod packages;
mod pairing;
mod people;
mod places;
mod read_ahead;
mod room;
mod savings;
mod sealed;
mod session;
mod sisters;
mod stream;
mod traffic;
mod trusted_proxy;
mod visitors;
#[cfg(target_os = "linux")]
mod vsock;
mod ws_http;
mod ws_io;

#[cfg(test)]
mod carrier_tests;
#[cfg(test)]
mod flow_tests;

pub use app::{Admission, App, Guest, NoApp};
#[cfg(target_os = "linux")]
pub use bridge::{run_bridge, BridgeConfig};
pub use carrier::run_relay;
pub use config::{
    validate_auth_token, AnswersConfig, RelayConfig, SisterKey, DEFAULT_ANSWERS_MODEL,
    DEFAULT_ANSWERS_PER_DAY, DEFAULT_AUTH_BACKOFF_BASE_MS, DEFAULT_AUTH_BACKOFF_MAX_MS,
    DEFAULT_AUTH_FAILURE_THRESHOLD, DEFAULT_AUTH_RATE_LIMIT_MAX_ENTRIES,
    DEFAULT_AUTH_RATE_LIMIT_WINDOW_SECS, DEFAULT_CARRIER_IDLE_TIMEOUT_SECS,
    DEFAULT_DNS_CACHE_MAX_ENTRIES, DEFAULT_EDGE_REQUEST_TIMEOUT_SECS, DEFAULT_MAX_CONNECTIONS,
    DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER, DEFAULT_MAX_EDGE_RESPONSE_BYTES,
    DEFAULT_MAX_FRAMES_PER_SEC, DEFAULT_MAX_PINGS_PER_SEC, DEFAULT_STREAM_GRACE_SECS,
    MAX_ALLOWED_CONNECTIONS, MAX_ALLOWED_DNS_CACHE_ENTRIES, MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER,
    MAX_ALLOWED_EDGE_RESPONSE_BYTES, MIN_AUTH_TOKEN_LEN,
};
pub use express::prepare_express;
pub use http::{HttpRequest, HttpResponse};
#[cfg(target_os = "linux")]
pub use nitro::NitroEnclave;
pub use sealed::{run_sealed, Attester};
pub use trusted_proxy::TrustedProxies;
pub use ws_http::run_ws_relay;
