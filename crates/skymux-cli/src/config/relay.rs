use crate::args::RelayArgs;
use crate::relay_http::RelayUrl;
use anyhow::Result;
use skymux_net::EgressPolicy;
use skymux_relay::RelayConfig;

/// Builds the relay's settings. It stays blind to traffic unless edge TLS is explicitly allowed.
pub(crate) fn build_relay_config(args: &RelayArgs, listen_addr: String) -> Result<RelayConfig> {
    let blind = !args.allow_edge_tls;
    let sisters = args.sisters.iter().map(|address| {
        let url = RelayUrl::parse(address)?;
        url.require_private()?;
        Ok(url.ws_url())
    });
    Ok(RelayConfig {
        listen_addr,
        also_listen: args.ports.also_listen.clone(),
        public_ports: args.ports.public_ports.clone(),
        egress_policy: EgressPolicy {
            allow_loopback: args.allow_loopback,
            allow_private: args.allow_private,
            allowed_ports: blind.then(|| vec![443]),
        },
        dns_cache_ttl_secs: if blind { 0 } else { args.dns_cache_ttl },
        dns_cache_max_entries: args.limits.dns_cache_max_entries,
        priority_scheduling: true,
        max_streams_per_carrier: 256,
        max_edge_requests_per_carrier: args.limits.max_edge_requests_per_carrier,
        max_edge_response_bytes: args.limits.max_edge_response_bytes,
        max_connections: args.limits.max_connections,
        edge_ca_cert: args.edge_ca_cert.clone().filter(|_| !blind),
        zero_knowledge: blind,
        express_pages: args.express_pages,
        visitor_pages_per_day: args.visitor_pages_per_day,
        express_browser: args.express_browser.clone(),
        express_video_encoder: args.express_video_encoder.clone(),
        sealed_express: args.sealed_express.clone(),
        sisters: sisters.collect::<Result<_>>()?,
        calls_listen: args.calls_listen.clone(),
        public_address: args.public_address.clone(),
        ..RelayConfig::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Cli, Cmd};
    use crate::test_env::ENV_LOCK;
    use clap::Parser;
    use skymux_relay::{
        DEFAULT_DNS_CACHE_MAX_ENTRIES, DEFAULT_MAX_CONNECTIONS,
        DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER, DEFAULT_MAX_EDGE_RESPONSE_BYTES,
    };
    use std::path::PathBuf;

    fn config(flags: &[&str]) -> RelayConfig {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let line = ["skymux", "relay"].iter().chain(flags);
        match Cli::try_parse_from(line).unwrap().cmd {
            Cmd::Relay(args) => build_relay_config(&args, "127.0.0.1:0".to_string()).unwrap(),
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn relay_is_blind_until_edge_tls_is_allowed() {
        let blind = config(&["--edge-ca-cert", "edge.crt"]);
        assert!(blind.zero_knowledge);
        assert_eq!(blind.dns_cache_ttl_secs, 0);
        assert_eq!(blind.egress_policy.allowed_ports, Some(vec![443]));
        assert!(blind.edge_ca_cert.is_none());
        assert_eq!(blind.max_connections, DEFAULT_MAX_CONNECTIONS);
        assert_eq!(
            blind.max_edge_requests_per_carrier,
            DEFAULT_MAX_EDGE_REQUESTS_PER_CARRIER
        );
        assert_eq!(
            blind.max_edge_response_bytes,
            DEFAULT_MAX_EDGE_RESPONSE_BYTES
        );
        assert_eq!(blind.dns_cache_max_entries, DEFAULT_DNS_CACHE_MAX_ENTRIES);

        let express = config(&["--express-pages"]);
        assert!(!blind.express_pages && express.express_pages);
        assert!(express.zero_knowledge);
        let browser = config(&["--express-pages", "--express-browser", "/opt/shell"]);
        assert_eq!(browser.express_browser, Some("/opt/shell".into()));

        let open = config(&["--edge-ca-cert", "edge.crt", "--allow-edge-tls"]);
        assert!(!open.zero_knowledge);
        assert_eq!(open.dns_cache_ttl_secs, 60);
        assert_eq!(open.egress_policy.allowed_ports, None);
        assert_eq!(open.edge_ca_cert, Some(PathBuf::from("edge.crt")));
    }

    #[test]
    fn limit_flags_reach_the_relay() {
        let cfg = config(&[
            "--max-connections",
            "512",
            "--max-edge-requests-per-carrier",
            "32",
            "--max-edge-response-bytes",
            "1048576",
            "--dns-cache-max-entries",
            "2048",
        ]);
        assert_eq!(cfg.max_connections, 512);
        assert_eq!(cfg.max_edge_requests_per_carrier, 32);
        assert_eq!(cfg.max_edge_response_bytes, 1_048_576);
        assert_eq!(cfg.dns_cache_max_entries, 2048);
    }
}
