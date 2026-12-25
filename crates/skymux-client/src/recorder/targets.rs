//! Where the recorder sends its traffic, and how much of it.

use rustls::{ClientConfig, RootCertStore};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

/// Trusts the public certificate authorities, like a browser. Each connection makes a full
/// handshake: a resumed one would let whichever side runs second start ahead.
pub(crate) static PUBLIC_TLS: LazyLock<Arc<ClientConfig>> = LazyLock::new(|| {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Arc::new(full_handshake_config(roots))
});

pub(crate) fn full_handshake_config(roots: RootCertStore) -> ClientConfig {
    let mut cfg =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
    cfg.resumption = rustls::client::Resumption::disabled();
    cfg
}

/// A service that is really there, so that an answer proves the port works from end to end.
#[derive(Debug, Clone)]
pub struct PortTarget {
    pub host: String,
    pub port: u16,
    /// SSH servers speak first; everything else here speaks TLS.
    pub ssh: bool,
}

/// Something that answers small packets.
#[derive(Debug, Clone)]
pub enum PacketTarget {
    /// A STUN server, over UDP.
    Stun {
        host: String,
        port: u16,
    },
    Ping {
        host: String,
    },
}

#[derive(Clone)]
pub struct Targets {
    /// Answers `GET /generate_204` with 204 over plain HTTP, unless the network steps in.
    pub portal_host: String,
    pub portal_port: u16,
    /// Serves `/__down?bytes=N` and accepts `/__up`.
    pub speed_host: String,
    pub speed_port: u16,
    /// Ports of the speed server on which to hold a connection open.
    pub held_ports: Vec<u16>,
    pub ports: Vec<PortTarget>,
    pub quic: Vec<(String, u16)>,
    pub packets: Vec<PacketTarget>,
    pub tls: Arc<ClientConfig>,
}

impl Default for Targets {
    fn default() -> Self {
        let tls = |host: &str, port| PortTarget {
            host: host.to_string(),
            port,
            ssh: false,
        };
        let speed_host = "speed.cloudflare.com";
        Self {
            portal_host: "connectivitycheck.gstatic.com".to_string(),
            portal_port: 80,
            speed_host: speed_host.to_string(),
            speed_port: 443,
            held_ports: vec![443, 8443],
            ports: vec![
                tls(speed_host, 443),
                tls(speed_host, 8443),
                tls(speed_host, 2053),
                tls("one.one.one.one", 853),
                tls("imap.gmail.com", 993),
                tls("smtp.gmail.com", 465),
                tls("mtalk.google.com", 5228),
                PortTarget {
                    host: "github.com".to_string(),
                    port: 22,
                    ssh: true,
                },
            ],
            quic: vec![
                (speed_host.to_string(), 443),
                ("www.google.com".to_string(), 443),
            ],
            packets: vec![
                PacketTarget::Stun {
                    host: "stun.cloudflare.com".to_string(),
                    port: 3478,
                },
                PacketTarget::Stun {
                    host: "stun.l.google.com".to_string(),
                    port: 19302,
                },
                PacketTarget::Ping {
                    host: "1.1.1.1".to_string(),
                },
            ],
            tls: PUBLIC_TLS.clone(),
        }
    }
}

/// How long and how much to measure. Change [`super::MAX_DATA_MB`] with the byte limits.
#[derive(Debug, Clone)]
pub struct Plan {
    /// Packets sent to each target while the link is quiet.
    pub quiet_packets: u32,
    pub packet_interval: Duration,
    /// How long to wait for the last packets to come back.
    pub packet_wait: Duration,
    pub replies: u32,
    pub transfer_time: Duration,
    pub download_bytes: u64,
    /// For the eight connections together.
    pub download_many_bytes: u64,
    pub upload_bytes: u64,
    /// For one connection, handshake or reply.
    pub timeout: Duration,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            quiet_packets: 200,
            packet_interval: Duration::from_millis(100),
            packet_wait: Duration::from_secs(3),
            replies: 10,
            transfer_time: Duration::from_secs(10),
            download_bytes: 10_000_000,
            download_many_bytes: 20_000_000,
            upload_bytes: 4_000_000,
            timeout: Duration::from_secs(8),
        }
    }
}
