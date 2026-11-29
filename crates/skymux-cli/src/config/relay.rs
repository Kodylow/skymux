use crate::args::RelayLimitsArgs;
use skymux_proto::EgressPolicy;
use skymux_relay::RelayConfig;
use std::path::PathBuf;

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_relay_config(
    listen_addr: String,
    allow_loopback: bool,
    allow_private: bool,
    dns_cache_ttl: u64,
    priority_scheduling: bool,
    mss: u32,
    edge_ca_cert: Option<PathBuf>,
    allow_edge_tls: bool,
    zero_knowledge: bool,
    limits: RelayLimitsArgs,
) -> RelayConfig {
    let effective_zero_knowledge = zero_knowledge || !allow_edge_tls;
    RelayConfig {
        listen_addr,
        egress_policy: EgressPolicy {
            allow_loopback,
            allow_private,
            allowed_ports: if effective_zero_knowledge {
                Some(vec![443])
            } else {
                None
            },
        },
        mss: Some(mss),
        dns_cache_ttl_secs: if effective_zero_knowledge {
            0
        } else {
            dns_cache_ttl
        },
        dns_cache_max_entries: limits.dns_cache_max_entries,
        priority_scheduling,
        max_streams_per_carrier: 256,
        max_edge_requests_per_carrier: limits.max_edge_requests_per_carrier,
        max_edge_response_bytes: limits.max_edge_response_bytes,
        max_connections: limits.max_connections,
        edge_ca_cert: if effective_zero_knowledge {
            None
        } else {
            edge_ca_cert
        },
        zero_knowledge: effective_zero_knowledge,
        ..RelayConfig::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Cli, Cmd};
    use crate::config::{resolve_relay_ws_listen, DEFAULT_RELAY_WS_LISTEN};
    use crate::test_env::ENV_LOCK;
    use clap::Parser;
    use skymux_relay::{
        DEFAULT_DNS_CACHE_MAX_ENTRIES, DEFAULT_MAX_CONNECTIONS,
        DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER, DEFAULT_MAX_EDGE_RESPONSE_BYTES,
    };

    #[test]
    fn relay_and_relay_ws_cli_default_to_zero_knowledge_until_explicit_edge_opt_in() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cli = Cli::try_parse_from([
            "skymux",
            "relay",
            "--ca-cert",
            "ca.crt",
            "--cert",
            "relay.crt",
            "--key",
            "relay.key",
            "--edge-ca-cert",
            "edge.crt",
        ])
        .unwrap();
        match cli.cmd {
            Cmd::Relay {
                listen,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
                ..
            } => {
                assert!(!allow_edge_tls);
                let cfg = build_relay_config(
                    listen,
                    allow_loopback,
                    allow_private,
                    dns_cache_ttl,
                    priority_scheduling,
                    mss,
                    edge_ca_cert,
                    allow_edge_tls,
                    zero_knowledge,
                    limits,
                );
                assert!(cfg.zero_knowledge);
                assert_eq!(cfg.dns_cache_ttl_secs, 0);
                assert_eq!(cfg.egress_policy.allowed_ports, Some(vec![443]));
                assert!(cfg.edge_ca_cert.is_none());
                assert_eq!(cfg.max_connections, DEFAULT_MAX_CONNECTIONS);
                assert_eq!(
                    cfg.max_edge_requests_per_carrier,
                    DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER
                );
                assert_eq!(cfg.max_edge_response_bytes, DEFAULT_MAX_EDGE_RESPONSE_BYTES);
                assert_eq!(cfg.dns_cache_max_entries, DEFAULT_DNS_CACHE_MAX_ENTRIES);
            }
            _ => panic!("unexpected command"),
        }

        let cli_opt_in = Cli::try_parse_from([
            "skymux",
            "relay",
            "--ca-cert",
            "ca.crt",
            "--cert",
            "relay.crt",
            "--key",
            "relay.key",
            "--edge-ca-cert",
            "edge.crt",
            "--allow-edge-tls",
        ])
        .unwrap();
        match cli_opt_in.cmd {
            Cmd::Relay {
                listen,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
                ..
            } => {
                assert!(allow_edge_tls);
                let cfg = build_relay_config(
                    listen,
                    allow_loopback,
                    allow_private,
                    dns_cache_ttl,
                    priority_scheduling,
                    mss,
                    edge_ca_cert,
                    allow_edge_tls,
                    zero_knowledge,
                    limits,
                );
                assert!(!cfg.zero_knowledge);
                assert_eq!(cfg.dns_cache_ttl_secs, 60);
                assert_eq!(cfg.egress_policy.allowed_ports, None);
                assert_eq!(cfg.edge_ca_cert, Some(PathBuf::from("edge.crt")));
            }
            _ => panic!("unexpected command"),
        }

        let cli_ws = Cli::try_parse_from([
            "skymux",
            "relay-ws",
            "--auth-token",
            "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e",
        ])
        .unwrap();
        match cli_ws.cmd {
            Cmd::RelayWs {
                listen,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
                ..
            } => {
                let listen_addr =
                    resolve_relay_ws_listen(listen, Err(std::env::VarError::NotPresent)).unwrap();
                assert_eq!(listen_addr, DEFAULT_RELAY_WS_LISTEN);
                let cfg = build_relay_config(
                    listen_addr,
                    allow_loopback,
                    allow_private,
                    dns_cache_ttl,
                    priority_scheduling,
                    mss,
                    edge_ca_cert,
                    allow_edge_tls,
                    zero_knowledge,
                    limits,
                );
                assert!(cfg.zero_knowledge);
                assert_eq!(cfg.dns_cache_ttl_secs, 0);
                assert_eq!(cfg.egress_policy.allowed_ports, Some(vec![443]));
                assert_eq!(cfg.max_connections, DEFAULT_MAX_CONNECTIONS);
                assert_eq!(
                    cfg.max_edge_requests_per_carrier,
                    DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER
                );
                assert_eq!(cfg.max_edge_response_bytes, DEFAULT_MAX_EDGE_RESPONSE_BYTES);
                assert_eq!(cfg.dns_cache_max_entries, DEFAULT_DNS_CACHE_MAX_ENTRIES);
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn relay_and_relay_ws_accept_custom_limit_flags() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cli = Cli::try_parse_from([
            "skymux",
            "relay",
            "--ca-cert",
            "ca.crt",
            "--cert",
            "relay.crt",
            "--key",
            "relay.key",
            "--max-connections",
            "512",
            "--max-edge-requests-per-carrier",
            "32",
            "--max-edge-response-bytes",
            "1048576",
            "--dns-cache-max-entries",
            "2048",
        ])
        .unwrap();
        match cli.cmd {
            Cmd::Relay {
                listen,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
                ..
            } => {
                let cfg = build_relay_config(
                    listen,
                    allow_loopback,
                    allow_private,
                    dns_cache_ttl,
                    priority_scheduling,
                    mss,
                    edge_ca_cert,
                    allow_edge_tls,
                    zero_knowledge,
                    limits,
                );
                assert_eq!(cfg.max_connections, 512);
                assert_eq!(cfg.max_edge_requests_per_carrier, 32);
                assert_eq!(cfg.max_edge_response_bytes, 1_048_576);
                assert_eq!(cfg.dns_cache_max_entries, 2048);
            }
            _ => panic!("unexpected command"),
        }

        let cli_ws = Cli::try_parse_from([
            "skymux",
            "relay-ws",
            "--auth-token",
            "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e",
            "--max-connections",
            "128",
            "--max-edge-requests-per-carrier",
            "16",
            "--max-edge-response-bytes",
            "524288",
            "--dns-cache-max-entries",
            "512",
        ])
        .unwrap();
        match cli_ws.cmd {
            Cmd::RelayWs {
                listen,
                allow_loopback,
                allow_private,
                dns_cache_ttl,
                priority_scheduling,
                mss,
                edge_ca_cert,
                allow_edge_tls,
                zero_knowledge,
                limits,
                ..
            } => {
                let listen_addr =
                    resolve_relay_ws_listen(listen, Err(std::env::VarError::NotPresent)).unwrap();
                let cfg = build_relay_config(
                    listen_addr,
                    allow_loopback,
                    allow_private,
                    dns_cache_ttl,
                    priority_scheduling,
                    mss,
                    edge_ca_cert,
                    allow_edge_tls,
                    zero_knowledge,
                    limits,
                );
                assert_eq!(cfg.max_connections, 128);
                assert_eq!(cfg.max_edge_requests_per_carrier, 16);
                assert_eq!(cfg.max_edge_response_bytes, 524_288);
                assert_eq!(cfg.dns_cache_max_entries, 512);
            }
            _ => panic!("unexpected command"),
        }
    }
}
