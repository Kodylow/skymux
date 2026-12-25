//! The part of SkyMux that runs on your device. Start it with [`Engine::start`].

pub mod app_stream;
pub mod app_traffic;
mod asking;
pub mod auth;
pub mod cache;
pub mod config;
pub mod control;
mod device_watch;
pub mod direct;
pub mod direct_sites;
pub mod doctor;
pub mod engine;
pub mod lan_share;
mod learning;
pub mod mode;
mod names;
mod nearer;
pub mod pac;
mod pack_list;
mod packages;
mod packing;
mod ping;
pub mod probe;
mod proxy;
mod questions;
mod race;
pub mod recorder;
pub mod saved;
pub mod wifi_hop;

pub use app_stream::AppStream;
pub use app_traffic::{AppTraffic, Call};
pub use auth::ProxyAuth;
pub use config::{
    ClientListenConfig, ExpressLoader, DEFAULT_CONTROL_HEADER_TIMEOUT,
    DEFAULT_CONTROL_MAX_CONCURRENT_CONNS, DEFAULT_CONTROL_RATE_LIMIT_MAX_REQUESTS,
    DEFAULT_CONTROL_RATE_LIMIT_WINDOW, DEFAULT_MAX_CONCURRENT_PROBES, DEFAULT_PROBE_TIMEOUT,
    DEFAULT_PROBE_URL, MAX_PROBE_REDIRECTS, MAX_PROBE_RESPONSE_BYTES, MAX_PROBE_ROUNDS,
};
pub use direct_sites::{site_of, DirectSites};
pub use engine::Engine;
pub use lan_share::detect_lan_ipv4_candidates;
pub use learning::{forget_checkups, share_checkup, LearningConfig, Pace};
pub use mode::{Diagnostics, Mode, Proxies, Status};
pub use pack_list::{
    pack_status, remove_page, ArrivedPage, LaterPage, PackChange, PackChoices, PackStatus,
};
pub use packages::{Installed, PipRequest, Prepared, Registries, RUN_HEADER};
pub use packing::{change_pack_list, pack_once, wants_packing, PackReport};
pub use probe::{
    build_pinned_edge_url, compare_with_direct, parse_probe_url, probe_http_via_edge_pinned,
    probe_http_via_socks_with_policy, resolve_and_validate_probe_target,
    resolve_and_validate_probe_target_with_deadline, run_ab_probe, run_ab_probe_with_policy,
    run_ab_probe_with_policy_and_deadline, validate_egress_addrs, ParsedProbeUrl, ProbeError,
};
pub use proxy::express::{is_page_saved, receive_pages, send_pages, ReceivedPages, SaveError};
pub use saved::{PageCopy, PageKind, SavedPage, SavedPages};
pub use skymux_core::CallFlow;
pub use skymux_proto::calls::is_call_server_port;
