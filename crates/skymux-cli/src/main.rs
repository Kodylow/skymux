use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use skymux_client::{run_client_listeners, ClientListenConfig};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_proto::{
    build_client_tls_config, build_server_tls_config, generate_mtls_pki, parse_server_name,
    tune_tcp_stream, EgressPolicy, PROTO_MAGIC,
};
use skymux_relay::{run_relay, RelayConfig};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "skymux",
    version,
    about = "Rust-native flight Wi-Fi mTLS multiplexer & accelerator"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Generate a private mTLS PKI (CA, relay cert/key, client cert/key)
    Keygen {
        #[arg(long, default_value = "./pki")]
        out_dir: PathBuf,
        #[arg(long = "san")]
        sans: Vec<String>,
    },

    /// Run the ground Linux mTLS relay server
    Relay {
        #[arg(long, default_value = "0.0.0.0:8444")]
        listen: String,
        #[arg(long)]
        ca_cert: PathBuf,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long, default_value_t = false)]
        allow_loopback: bool,
        #[arg(long, default_value_t = false)]
        allow_private: bool,
        #[arg(long, default_value_t = 60)]
        dns_cache_ttl: u64,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        priority_scheduling: bool,
        #[arg(long, default_value_t = 1280)]
        mss: u32,
        #[arg(long)]
        edge_ca_cert: Option<PathBuf>,
    },

    /// Run the local client (SOCKS5 + HTTP CONNECT + 1-RTT Edge Gateway + Flight Deck UI)
    Client {
        #[arg(long)]
        relay: String,
        #[arg(long, default_value = "localhost")]
        server_name: String,
        #[arg(long)]
        ca_cert: PathBuf,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long, default_value_t = 12)]
        carriers: usize,
        #[arg(long, default_value = "127.0.0.1:1080")]
        socks_listen: String,
        #[arg(long, default_value = "127.0.0.1:8080")]
        http_listen: String,
        #[arg(long)]
        accel_listen: Option<String>,
        #[arg(long)]
        control_listen: Option<String>,
        /// Cabin Hub mode: bind SOCKS5/HTTP/Flight Deck on 0.0.0.0 so Android & iOS phones on the same Wi-Fi/hotspot can pair via /proxy.pac
        #[arg(long, default_value_t = false)]
        lan_share: bool,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        optimistic_open: bool,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        priority_scheduling: bool,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        blackhole_watchdog: bool,
    },

    /// Verify relay reachability, mTLS authentication, RTT, and kernel congestion control
    Doctor {
        #[arg(long)]
        relay: String,
        #[arg(long, default_value = "localhost")]
        server_name: String,
        #[arg(long)]
        ca_cert: PathBuf,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
    },

    /// Transactional macOS Wi-Fi proxy snapshot & restore (never wipes pre-existing proxies)
    MacosProxy {
        #[command(subcommand)]
        action: MacosProxyAction,
    },
}

#[derive(Subcommand)]
enum MacosProxyAction {
    /// Snapshot existing macOS proxy settings and enable SkyMux
    On {
        #[arg(long, default_value = "Wi-Fi")]
        service: String,
        #[arg(long, default_value_t = 1080)]
        socks_port: u16,
        #[arg(long, default_value_t = 8080)]
        http_port: u16,
        #[arg(long)]
        relay_host: Option<String>,
        #[arg(long)]
        snapshot_file: Option<PathBuf>,
    },
    /// Restore exact pre-SkyMux macOS proxy snapshot
    Off {
        #[arg(long, default_value = "Wi-Fi")]
        service: String,
        #[arg(long)]
        snapshot_file: Option<PathBuf>,
    },
    /// Inspect current snapshot and macOS proxy state
    Status {
        #[arg(long, default_value = "Wi-Fi")]
        service: String,
        #[arg(long)]
        snapshot_file: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyEndpointState {
    pub enabled: bool,
    pub server: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MacosProxySnapshot {
    pub service: String,
    pub socks: ProxyEndpointState,
    pub web: ProxyEndpointState,
    pub secure_web: ProxyEndpointState,
    pub bypass_domains: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Keygen { out_dir, sans } => {
            generate_mtls_pki(&out_dir, &sans)?;
            println!("Generated mTLS PKI in {}", out_dir.display());
            println!("  CA cert:     {}/ca.crt", out_dir.display());
            println!(
                "  Relay pair:  {}/relay.crt + relay.key (0600)",
                out_dir.display()
            );
            println!(
                "  Client pair: {}/client.crt + client.key (0600)",
                out_dir.display()
            );
        }
        Cmd::Relay {
            listen,
            ca_cert,
            cert,
            key,
            allow_loopback,
            allow_private,
            dns_cache_ttl,
            priority_scheduling,
            mss,
            edge_ca_cert,
        } => {
            let tls_cfg = build_server_tls_config(&ca_cert, &cert, &key)?;
            let relay_cfg = RelayConfig {
                listen_addr: listen,
                egress_policy: EgressPolicy {
                    allow_loopback,
                    allow_private,
                    allowed_ports: None,
                },
                mss: Some(mss),
                dns_cache_ttl_secs: dns_cache_ttl,
                priority_scheduling,
                max_streams_per_carrier: 256,
                edge_ca_cert,
            };
            run_relay(relay_cfg, tls_cfg).await?;
        }
        Cmd::Client {
            relay,
            server_name,
            ca_cert,
            cert,
            key,
            carriers,
            socks_listen,
            http_listen,
            accel_listen,
            control_listen,
            lan_share,
            optimistic_open,
            priority_scheduling,
            blackhole_watchdog,
        } => {
            let tls_cfg = build_client_tls_config(&ca_cert, &cert, &key)?;
            let pool_cfg = PoolConfig {
                relay_addr: relay,
                server_name,
                num_carriers: carriers,
                optimistic_open,
                priority_scheduling,
                blackhole_watchdog,
                mss: Some(1280),
            };
            let pool = CarrierPool::start(pool_cfg, tls_cfg)?;
            let rewrite_lan = |addr: String| -> String {
                if lan_share {
                    addr.replacen("127.0.0.1:", "0.0.0.0:", 1)
                } else {
                    addr
                }
            };
            let ctrl = match control_listen {
                Some(c) => Some(rewrite_lan(c)),
                None if lan_share => Some("0.0.0.0:19840".to_string()),
                None => None,
            };
            let listen_cfg = ClientListenConfig {
                socks_listen: rewrite_lan(socks_listen),
                http_listen: rewrite_lan(http_listen),
                accel_listen: accel_listen.map(rewrite_lan),
                control_listen: ctrl,
            };
            run_client_listeners(pool, listen_cfg).await?;
        }
        Cmd::Doctor {
            relay,
            server_name,
            ca_cert,
            cert,
            key,
        } => {
            run_doctor(&relay, &server_name, &ca_cert, &cert, &key).await?;
        }
        Cmd::MacosProxy { action } => {
            handle_macos_proxy(action)?;
        }
    }
    Ok(())
}

async fn run_doctor(
    relay: &str,
    server_name: &str,
    ca_cert: &Path,
    cert: &Path,
    key: &Path,
) -> Result<()> {
    let tls_cfg = build_client_tls_config(ca_cert, cert, key)?;
    let sname = parse_server_name(server_name)?;
    let t0 = Instant::now();
    let tcp = tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(relay)).await??;
    let tcp_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let tune = tune_tcp_stream(&tcp, Some(1280));

    let t1 = Instant::now();
    let connector = TlsConnector::from(tls_cfg);
    let mut tls =
        tokio::time::timeout(Duration::from_secs(8), connector.connect(sname, tcp)).await??;
    let tls_ms = t1.elapsed().as_secs_f64() * 1000.0;

    tls.write_all(PROTO_MAGIC).await?;
    let ping = skymux_proto::Frame::ping(1, 12345);
    let t2 = Instant::now();
    skymux_proto::write_frame(&mut tls, &ping).await?;
    tls.flush().await?;
    let pong =
        tokio::time::timeout(Duration::from_secs(8), skymux_proto::read_frame(&mut tls)).await??;
    let ping_ms = t2.elapsed().as_secs_f64() * 1000.0;

    let report = serde_json::json!({
        "ok": pong.frame_type == skymux_proto::FrameType::Pong,
        "relay": relay,
        "server_name": server_name,
        "tcp_connect_ms": (tcp_ms * 10.0).round() / 10.0,
        "mtls_handshake_ms": (tls_ms * 10.0).round() / 10.0,
        "frame_ping_rtt_ms": (ping_ms * 10.0).round() / 10.0,
        "socket_tuning": tune,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn default_snapshot_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join(".config/skymux/proxy-snapshot.json")
}

fn parse_networksetup_proxy(output: &str) -> ProxyEndpointState {
    let mut enabled = false;
    let mut server = String::new();
    let mut port = 0u16;
    for line in output.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            match k.trim() {
                "Enabled" => enabled = v.eq_ignore_ascii_case("yes"),
                "Server" => server = v.to_string(),
                "Port" => port = v.parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    ProxyEndpointState {
        enabled,
        server,
        port,
    }
}

fn run_networksetup(args: &[&str]) -> Result<String> {
    let out = Command::new("networksetup").args(args).output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "networksetup {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn handle_macos_proxy(action: MacosProxyAction) -> Result<()> {
    if !cfg!(target_os = "macos") {
        return Err(anyhow!(
            "macos-proxy requires macOS (networksetup); snapshot parser is unit-tested on all platforms"
        ));
    }
    match action {
        MacosProxyAction::On {
            service,
            socks_port,
            http_port,
            relay_host,
            snapshot_file,
        } => {
            let snap_path = snapshot_file.unwrap_or_else(default_snapshot_path);
            if !snap_path.exists() {
                let socks = parse_networksetup_proxy(&run_networksetup(&[
                    "-getsocksfirewallproxy",
                    &service,
                ])?);
                let web = parse_networksetup_proxy(&run_networksetup(&["-getwebproxy", &service])?);
                let secure_web =
                    parse_networksetup_proxy(&run_networksetup(&["-getsecurewebproxy", &service])?);
                let bypass_raw = run_networksetup(&["-getproxybypassdomains", &service])?;
                let bypass_domains: Vec<String> = bypass_raw
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty() && !l.starts_with("There aren't any"))
                    .collect();
                let snap = MacosProxySnapshot {
                    service: service.clone(),
                    socks,
                    web,
                    secure_web,
                    bypass_domains,
                };
                if let Some(parent) = snap_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let tmp = snap_path.with_extension("json.tmp");
                fs::write(&tmp, serde_json::to_string_pretty(&snap)?)?;
                fs::rename(&tmp, &snap_path)?;
            }

            let mut bypass = vec![
                "127.0.0.1".to_string(),
                "localhost".to_string(),
                "*.local".to_string(),
                "169.254/16".to_string(),
            ];
            if let Some(rh) = relay_host {
                bypass.push(rh);
            }
            let mut bypass_args: Vec<&str> = vec!["-setproxybypassdomains", &service];
            for b in &bypass {
                bypass_args.push(b.as_str());
            }
            run_networksetup(&bypass_args)?;
            let sp = socks_port.to_string();
            let hp = http_port.to_string();
            run_networksetup(&["-setsocksfirewallproxy", &service, "127.0.0.1", &sp])?;
            run_networksetup(&["-setsocksfirewallproxystate", &service, "on"])?;
            run_networksetup(&["-setwebproxy", &service, "127.0.0.1", &hp])?;
            run_networksetup(&["-setwebproxystate", &service, "on"])?;
            run_networksetup(&["-setsecurewebproxy", &service, "127.0.0.1", &hp])?;
            run_networksetup(&["-setsecurewebproxystate", &service, "on"])?;
            println!(
                "SkyMux proxy enabled on {service} (pre-existing settings snapshotted to {})",
                snap_path.display()
            );
        }
        MacosProxyAction::Off {
            service,
            snapshot_file,
        } => {
            let snap_path = snapshot_file.unwrap_or_else(default_snapshot_path);
            if !snap_path.exists() {
                return Err(anyhow!(
                    "no snapshot found at {}; refusing to wipe unknown proxy settings",
                    snap_path.display()
                ));
            }
            let snap: MacosProxySnapshot = serde_json::from_str(&fs::read_to_string(&snap_path)?)?;
            let svc = &snap.service;
            if snap.socks.enabled {
                let p = snap.socks.port.to_string();
                run_networksetup(&["-setsocksfirewallproxy", svc, &snap.socks.server, &p])?;
                run_networksetup(&["-setsocksfirewallproxystate", svc, "on"])?;
            } else {
                run_networksetup(&["-setsocksfirewallproxystate", svc, "off"])?;
            }
            if snap.web.enabled {
                let p = snap.web.port.to_string();
                run_networksetup(&["-setwebproxy", svc, &snap.web.server, &p])?;
                run_networksetup(&["-setwebproxystate", svc, "on"])?;
            } else {
                run_networksetup(&["-setwebproxystate", svc, "off"])?;
            }
            if snap.secure_web.enabled {
                let p = snap.secure_web.port.to_string();
                run_networksetup(&["-setsecurewebproxy", svc, &snap.secure_web.server, &p])?;
                run_networksetup(&["-setsecurewebproxystate", svc, "on"])?;
            } else {
                run_networksetup(&["-setsecurewebproxystate", svc, "off"])?;
            }
            let mut bypass_args: Vec<&str> = vec!["-setproxybypassdomains", svc];
            if snap.bypass_domains.is_empty() {
                bypass_args.push("Empty");
            } else {
                for b in &snap.bypass_domains {
                    bypass_args.push(b.as_str());
                }
            }
            run_networksetup(&bypass_args)?;
            fs::remove_file(&snap_path)?;
            println!("Restored exact pre-SkyMux proxy snapshot on {service}");
        }
        MacosProxyAction::Status {
            service,
            snapshot_file,
        } => {
            let snap_path = snapshot_file.unwrap_or_else(default_snapshot_path);
            println!(
                "Snapshot present: {} ({})",
                snap_path.exists(),
                snap_path.display()
            );
            println!(
                "SOCKS:\n{}",
                run_networksetup(&["-getsocksfirewallproxy", &service])?
            );
            println!(
                "HTTPS:\n{}",
                run_networksetup(&["-getsecurewebproxy", &service])?
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_networksetup_output_accurately() {
        let sample = "Enabled: Yes\nServer: proxy.corp.internal\nPort: 8888\nAuthenticated Proxy Enabled: 0\n";
        let st = parse_networksetup_proxy(sample);
        assert_eq!(
            st,
            ProxyEndpointState {
                enabled: true,
                server: "proxy.corp.internal".to_string(),
                port: 8888,
            }
        );
    }
}
