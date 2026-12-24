//! Everything on the internet side of the lab: websites, name servers and a speed test server.

use crate::cases::Servers;
use crate::home::ROUTER;
use crate::link::Rng;
use anyhow::Result;
use rustls::ServerConfig;
use skymux_eval::wifi_fixture::{serve_portal, serve_speed, serve_udp};
use skymux_relay::{run_relay, RelayConfig};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio_rustls::TlsAcceptor;

/// Websites that only exist here.
pub fn site_names() -> Vec<String> {
    (1..=16).map(|i| format!("site{i}.lab.test")).collect()
}

/// Next to the range for examples, because SkyMux refuses to connect to that one. Nothing in here
/// leaves the namespaces.
const fn public(last: u8) -> Ipv4Addr {
    Ipv4Addr::new(203, 0, 112, last)
}

pub const ANCHORS: [Ipv4Addr; 3] = [public(1), public(2), public(3)];
pub const SPEED: Ipv4Addr = public(10);
pub const PORTAL: Ipv4Addr = public(11);
pub const PUBLIC_NAMES: Ipv4Addr = public(53);
pub const SITE: Ipv4Addr = public(80);
pub const APP: Ipv4Addr = public(90);
pub const BOOST: Ipv4Addr = public(99);

pub const ALL: [Ipv4Addr; 10] = [
    ROUTER,
    ANCHORS[0],
    ANCHORS[1],
    ANCHORS[2],
    SPEED,
    PORTAL,
    PUBLIC_NAMES,
    SITE,
    APP,
    BOOST,
];

fn address_of(name: &str) -> Ipv4Addr {
    match name {
        "speed.lab.test" => SPEED,
        "portal.lab.test" => PORTAL,
        "boost.lab.test" => BOOST,
        "stun.lab.test" => ANCHORS[2],
        _ => SITE,
    }
}

pub async fn serve(
    cfg: Servers,
    seed: u64,
    tls: Arc<ServerConfig>,
    boost_tls: Arc<ServerConfig>,
) -> Result<()> {
    let portal = TcpListener::bind((PORTAL, 80)).await?;
    let status = if cfg.sign_in { 200 } else { 204 };
    tokio::spawn(serve_portal(portal, status));
    tokio::spawn(serve_udp(
        UdpSocket::bind((ANCHORS[2], 3478)).await?,
        |_| false,
    ));
    tokio::spawn(serve_names(
        UdpSocket::bind((PUBLIC_NAMES, 53)).await?,
        (2.0, 0.0),
        seed,
    ));
    tokio::spawn(serve_names(
        UdpSocket::bind((ROUTER, 53)).await?,
        (cfg.names_ms, cfg.names_lost),
        seed + 1,
    ));
    let site = TcpListener::bind((SITE, 443)).await?;
    tokio::spawn(serve_site(
        site,
        tls.clone(),
        Duration::from_secs_f64(cfg.site_ms / 1000.0),
    ));
    if !cfg.boost_down {
        let config = RelayConfig {
            listen_addr: format!("{BOOST}:443"),
            ..RelayConfig::default()
        };
        tokio::spawn(run_relay(config, boost_tls));
    }
    tokio::spawn(serve_app(TcpListener::bind((APP, 9)).await?));
    serve_speed(TcpListener::bind((SPEED, 443)).await?, tls).await
}

/// Answers questions after `slow.0` milliseconds, and loses the share `slow.1` of them.
async fn serve_names(socket: UdpSocket, slow: (f64, f64), seed: u64) -> Result<()> {
    let socket = Arc::new(socket);
    let mut rng = Rng::new(seed);
    let mut buf = [0u8; 1500];
    loop {
        let (n, from) = socket.recv_from(&mut buf).await?;
        let wait = Duration::from_secs_f64(slow.0 * (0.7 + 0.6 * rng.next_f64()) / 1000.0);
        if rng.next_f64() < slow.1 {
            continue;
        }
        let Some(reply) = answer(&buf[..n]) else {
            continue;
        };
        let socket = socket.clone();
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            let _ = socket.send_to(&reply, from).await;
        });
    }
}

fn answer(question: &[u8]) -> Option<Vec<u8>> {
    let mut labels = Vec::new();
    let mut at = 12;
    while let Some(len @ 1..) = question.get(at).map(|b| usize::from(*b)) {
        labels.push(String::from_utf8_lossy(question.get(at + 1..at + 1 + len)?).into_owned());
        at += 1 + len;
    }
    let kind = *question.get(at + 2)?;
    let name = labels.join(".");
    let data = match kind {
        1 => address_of(&name).octets().to_vec(),
        _ => Vec::new(),
    };
    let mut reply = question.get(..at + 5)?.to_vec();
    reply[2] = 0x81;
    reply[3] = 0x80;
    reply[6..12].fill(0);
    if !data.is_empty() {
        reply[7] = 1;
        reply.extend([0xc0, 12, 0, kind, 0, 1, 0, 0, 0, 60, 0, data.len() as u8]);
        reply.extend(data);
    }
    Some(reply)
}

async fn serve_site(listener: TcpListener, tls: Arc<ServerConfig>, wait: Duration) -> Result<()> {
    let tls = TlsAcceptor::from(tls);
    loop {
        let (tcp, _) = listener.accept().await?;
        let tls = tls.clone();
        tokio::spawn(async move {
            let mut stream = tls.accept(tcp).await?;
            stream.read_u8().await?;
            tokio::time::sleep(wait).await;
            let body = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
            stream.write_all(body.as_bytes()).await?;
            stream.flush().await?;
            // Closing with part of the request unread would cut the answer off.
            tokio::io::copy(&mut stream, &mut tokio::io::sink()).await
        });
    }
}

/// `d` as the first byte asks for data without end. Everything else is thrown away.
async fn serve_app(listener: TcpListener) -> Result<()> {
    loop {
        let (mut tcp, _) = listener.accept().await?;
        tokio::spawn(async move {
            if tcp.read_u8().await? == b'd' {
                let chunk = [0u8; 16 * 1024];
                loop {
                    tcp.write_all(&chunk).await?;
                }
            }
            tokio::io::copy(&mut tcp, &mut tokio::io::sink()).await
        });
    }
}
