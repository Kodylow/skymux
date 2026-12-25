use super::*;
use crate::test_env::{EnvGuard, ENV_LOCK};
use clap::CommandFactory;

#[test]
fn full_help_lists_every_command_once() {
    let mut cmd = Cli::command();
    let help = cmd.render_long_help().to_string();
    for sub in cmd.get_subcommands().filter(|c| c.get_name() != "help") {
        let line = format!("\n  {} ", sub.get_name());
        assert_eq!(help.matches(&line).count(), 1, "{} in help", sub.get_name());
    }
    assert!(!cmd.render_help().to_string().contains("bench-load"));
}

#[test]
fn every_flag_is_explained() {
    for sub in Cli::command().get_subcommands() {
        // The proxy actions are documented one level down.
        for arg in sub
            .get_arguments()
            .filter(|_| !sub.get_name().starts_with("bench"))
        {
            assert!(
                arg.get_help().is_some(),
                "{} --{}",
                sub.get_name(),
                arg.get_id()
            );
        }
    }
}

#[test]
fn printed_and_scripted_command_lines_keep_parsing() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for line in [
        // checkout_success.html
        "skymux connect --relay wss://relay.example.com/mux --auth-token CODE",
        // The Mac app
        "skymux connect --direct --socks-listen 127.0.0.1:1080 --http-listen 127.0.0.1:8080 --control-listen 127.0.0.1:19840",
        "skymux connect --relay wss://r.example/mux --carriers 8 --control-listen 127.0.0.1:19840",
        "skymux connect --whole-mac",
        "skymux macos-proxy on",
        // docs/troubleshooting.md
        "skymux run npm install --save-dev vite",
        "skymux fix",
        "skymux fix example.com --json",
        "skymux connect --fast-names",
        // docs/self-hosting.md
        "skymux relay --listen 127.0.0.1:5000 --auth-token-file relay-token",
        "skymux relay --listen 0.0.0.0:443 --ca-cert ca.crt --cert relay.crt --key relay.key",
        "skymux pair --relay https://relay.example.com --auth-token-file relay-token",
        "skymux pair --relay http://127.0.0.1:8000 --address 203.0.113.7",
        "skymux pair --bundle --relay r.example:443 --server-name r.example --pki-dir pki --out pair.json",
        "skymux doctor --relay r.example:443 --server-name r.example --ca-cert a --cert b --key c",
    ] {
        let parsed = Cli::try_parse_from(line.split(' '));
        assert!(parsed.is_ok(), "{line}: {}", parsed.err().unwrap());
    }
}

#[test]
fn half_a_set_of_certificates_is_refused() {
    for cmd in ["connect", "relay", "doctor"] {
        let line = ["skymux", cmd, "--ca-cert", "ca.crt", "--cert", "x.crt"];
        assert!(Cli::try_parse_from(line).is_err(), "{cmd}");
    }
}

#[test]
fn relay_limits_reject_zero_and_out_of_range() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for (flag, max) in [
        ("--max-connections", MAX_ALLOWED_CONNECTIONS),
        (
            "--max-edge-requests-per-carrier",
            MAX_ALLOWED_EDGE_REQUESTS_PER_CARRIER,
        ),
        ("--max-edge-response-bytes", MAX_ALLOWED_EDGE_RESPONSE_BYTES),
        ("--dns-cache-max-entries", MAX_ALLOWED_DNS_CACHE_ENTRIES),
    ] {
        for bad in ["0", "-1", "abc", &(max + 1).to_string()] {
            let res = Cli::try_parse_from(["skymux", "relay", flag, bad]);
            assert!(res.is_err(), "relay should reject {flag}={bad}");
        }
        let res = Cli::try_parse_from(["skymux", "relay", flag, &max.to_string()]);
        assert!(res.is_ok(), "relay should accept {flag}={max}");
    }
}

#[test]
fn relay_limits_respect_env_vars_and_flag_override() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = EnvGuard::set(&[
        ("SKYMUX_MAX_CONNECTIONS", "400"),
        ("SKYMUX_MAX_EDGE_REQUESTS_PER_CARRIER", "24"),
        ("SKYMUX_MAX_EDGE_RESPONSE_BYTES", "262144"),
        ("SKYMUX_DNS_CACHE_MAX_ENTRIES", "256"),
    ]);
    let limits = |line: &[&str]| match Cli::try_parse_from(line).unwrap().cmd {
        Cmd::Relay(args) => args.limits,
        _ => panic!("unexpected command"),
    };

    let from_env = limits(&["skymux", "relay"]);
    assert_eq!(from_env.max_connections, 400);
    assert_eq!(from_env.max_edge_requests_per_carrier, 24);
    assert_eq!(from_env.max_edge_response_bytes, 262_144);
    assert_eq!(from_env.dns_cache_max_entries, 256);
    let flag = limits(&["skymux", "relay", "--max-connections", "500"]);
    assert_eq!(flag.max_connections, 500);

    std::env::set_var("SKYMUX_MAX_CONNECTIONS", "0");
    assert!(Cli::try_parse_from(["skymux", "relay"]).is_err());
}

#[test]
fn a_relay_answers_no_questions_without_a_key() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let config = |line: &[&str]| match Cli::try_parse_from(line).unwrap().cmd {
        Cmd::Relay(args) => crate::read_answers_config(&args),
        _ => panic!("unexpected command"),
    };
    let off = config(&["skymux", "relay", "--answers-model", "m"]);
    assert!(off.unwrap().is_none());
    let on = config(&["skymux", "relay", "--answers-key", "sk-test"]).unwrap();
    let on = on.unwrap();
    assert_eq!((&*on.model, on.per_day), ("claude-opus-5-6", 30));
}
