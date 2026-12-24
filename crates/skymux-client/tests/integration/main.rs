//! Client integration tests, built as one program so they link once and run in parallel.

mod common;

mod connect_recovery;
mod control_security;
mod e2e_tunnel;
mod edge_cache;
mod edge_repeat_bench;
mod engine;
mod express_pages;
mod express_videos;
mod flow_control;
mod http_proxy_requests;
mod lan_proxy_auth;
mod probes_ssrf;
mod saved_pages;
mod sealed_express;
mod ws_relay;
