//! Runs the Wi-Fi recorder over a link whose delay, speed and loss are known, and prints both.
//!
//! Linux only, needs root:
//! `recorder_accuracy --loss PCT --mbps N [--delay ONE_WAY_MS] [--seed N] [--no-udp]`

#[cfg(target_os = "linux")]
#[path = "lossy_link/link.rs"]
#[allow(dead_code)]
mod link;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("recorder_accuracy needs Linux network namespaces and TUN devices");
}

#[cfg(target_os = "linux")]
mod linux {
    use super::link::{Link, LinkProfile, Namespace, CLIENT_IP, RELAY_IP};
    use anyhow::{anyhow, bail, Result};
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    use rustls::{ClientConfig, RootCertStore, ServerConfig};
    use skymux_client::recorder::{record, PacketTarget, Plan, PortTarget, Targets};
    use skymux_eval::wifi_fixture::{serve_portal, serve_speed, serve_udp};
    use skymux_net::{build_https_server_tls_config, generate_mtls_pki, install_crypto_provider};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;
    use tokio::net::{TcpListener, UdpSocket};

    pub fn main() -> Result<()> {
        let (mut loss, mut mbps, mut delay, mut seed, mut udp) = (0.0, 6.0, 300u64, 1u64, true);
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or_else(|| anyhow!("{arg} needs a value"));
            match arg.as_str() {
                "--loss" => loss = value()?.parse()?,
                "--mbps" => mbps = value()?.parse()?,
                "--delay" => delay = value()?.parse()?,
                "--seed" => seed = value()?.parse()?,
                "--no-udp" => udp = false,
                _ => bail!("unknown option {arg}"),
            }
        }

        install_crypto_provider();
        let dir = std::env::temp_dir().join(format!("skymux-accuracy-{}", std::process::id()));
        generate_mtls_pki(&dir, &[RELAY_IP.to_string()])?;
        let server = build_https_server_tls_config(&dir.join("relay.crt"), &dir.join("relay.key"))?;
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_file(dir.join("ca.crt"))?)?;
        std::fs::remove_dir_all(&dir)?;

        let (tun_tx, tun_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = (|| {
                let ns = Namespace::enter(RELAY_IP, "bbr")?;
                tun_tx.send(ns.tun)?;
                ns.runtime.block_on(serve(server, udp))
            })();
            eprintln!("the servers stopped: {result:?}");
            std::process::exit(1);
        });
        let ground = tun_rx.recv()?;
        let ns = Namespace::enter(CLIENT_IP, "bbr")?;
        // New namespaces allow nobody to ping; Android and most Linux systems allow everybody.
        std::fs::write("/proc/sys/net/ipv4/ping_group_range", "0 2147483647")?;
        let profile = LinkProfile {
            one_way: Duration::from_millis(delay),
            down_mbps: mbps,
            up_mbps: (mbps / 4.0).max(0.25),
            loss: loss / 100.0,
            seed,
        };
        Link::start(ns.tun, ground, profile.clone());

        let r = ns.runtime.block_on(async {
            // Let the servers start.
            tokio::time::sleep(Duration::from_millis(300)).await;
            record(
                &targets(roots),
                &Plan::default(),
                serde_json::Value::Null,
                |_| {},
            )
            .await
        })?;
        let kept = 1.0 - profile.loss;
        println!(
            "{}",
            serde_json::json!({
                "real": {
                    "delay_ms": delay * 2,
                    "loss_there_and_back_percent": (1.0 - kept * kept) * 100.0,
                    "down_mbps": mbps,
                    "up_mbps": profile.up_mbps,
                },
                "seed": seed,
                "seconds": r.seconds,
                "summary": r.summary,
                "record": r,
            })
        );
        Ok(())
    }

    fn targets(roots: RootCertStore) -> Targets {
        let host = RELAY_IP.to_string();
        let stun = |port| PacketTarget::Stun {
            host: RELAY_IP.to_string(),
            port,
        };
        Targets {
            portal_host: host.clone(),
            portal_port: 80,
            speed_host: host.clone(),
            speed_port: 443,
            held_ports: vec![443],
            ports: vec![PortTarget {
                host: host.clone(),
                port: 443,
                ssh: false,
            }],
            quic: vec![(host.clone(), 443)],
            packets: vec![stun(3478), stun(19302), PacketTarget::Ping { host }],
            tls: Arc::new(
                ClientConfig::builder()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            ),
        }
    }

    async fn serve(tls: Arc<ServerConfig>, udp: bool) -> Result<()> {
        let portal = TcpListener::bind((RELAY_IP, 80)).await?;
        tokio::spawn(serve_portal(portal, 204));
        for port in [443, 3478, 19302] {
            let socket = UdpSocket::bind((RELAY_IP, port)).await?;
            tokio::spawn(serve_udp(socket, move |_| !udp));
        }
        serve_speed(TcpListener::bind((RELAY_IP, 443)).await?, tls).await
    }
}
