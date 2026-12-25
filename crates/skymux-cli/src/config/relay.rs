use crate::args::RelayArgs;
use crate::relay_http::RelayUrl;
use anyhow::Result;
use skymux_net::EgressPolicy;
use skymux_relay::RelayConfig;

/// Builds the relay's settings. It keeps no addresses unless every port is allowed.
pub(crate) fn build_relay_config(args: &RelayArgs, listen_addr: String) -> Result<RelayConfig> {
    let quiet = !args.allow_all_ports;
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
            allowed_ports: quiet.then(|| vec![443]),
        },
        dns_cache_ttl_secs: if quiet { 0 } else { args.dns_cache_ttl },
        dns_cache_max_entries: args.limits.dns_cache_max_entries,
        priority_scheduling: true,
        max_streams_per_carrier: 256,
        max_connections: args.limits.max_connections,
        zero_knowledge: quiet,
        express_pages: args.express_pages,
        visitor_pages_per_day: args.visitor_pages_per_day,
        express_browser: args.express_browser.clone(),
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
    use skymux_relay::{DEFAULT_DNS_CACHE_MAX_ENTRIES, DEFAULT_MAX_CONNECTIONS};

    fn config(flags: &[&str]) -> RelayConfig {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let line = ["skymux", "relay"].iter().chain(flags);
        match Cli::try_parse_from(line).unwrap().cmd {
            Cmd::Relay(args) => build_relay_config(&args, "127.0.0.1:0".to_string()).unwrap(),
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn relay_keeps_to_port_443_and_logs_no_addresses_by_default() {
        let quiet = config(&[]);
        assert!(quiet.zero_knowledge);
        assert_eq!(quiet.dns_cache_ttl_secs, 0);
        assert_eq!(quiet.egress_policy.allowed_ports, Some(vec![443]));
        assert_eq!(quiet.max_connections, DEFAULT_MAX_CONNECTIONS);
        assert_eq!(quiet.dns_cache_max_entries, DEFAULT_DNS_CACHE_MAX_ENTRIES);

        let express = config(&["--express-pages"]);
        assert!(!quiet.express_pages && express.express_pages);
        assert!(express.zero_knowledge);
        let browser = config(&["--express-pages", "--express-browser", "/opt/shell"]);
        assert_eq!(browser.express_browser, Some("/opt/shell".into()));

        let open = config(&["--allow-all-ports"]);
        assert!(!open.zero_knowledge);
        assert_eq!(open.dns_cache_ttl_secs, 60);
        assert_eq!(open.egress_policy.allowed_ports, None);
    }

    #[test]
    fn limit_flags_reach_the_relay() {
        let cfg = config(&[
            "--max-connections",
            "512",
            "--dns-cache-max-entries",
            "2048",
        ]);
        assert_eq!(cfg.max_connections, 512);
        assert_eq!(cfg.dns_cache_max_entries, 2048);
    }
}
