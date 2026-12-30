//! Finds out why the internet is slow on this device: which part is to blame, how sure that is, and
//! what would help. [`examine`] measures, and [`judge`] decides from the measurements alone.

mod advice;
mod device;
mod evidence;
mod judge;
mod load;
mod names;
mod report;
mod sampler;
mod treat;
mod trial;

pub use advice::{Advice, Advise};
pub use device::Device;
pub use evidence::*;
pub use judge::{judge, Finding, Verdict};
pub use report::{Part, Report};
pub use skymux_proto::checkup::{Cause, Fix};
pub use treat::{treat, Treatment};
pub use trial::{compare, Trial, TRIAL_MB};

use crate::ping;
use crate::recorder::measure::{in_order, millis};
use crate::recorder::packets::{random, resolve};
use crate::recorder::{ports, Direction, PacketTarget, Targets};
use sampler::{Sampler, Target};
use skymux_net::parse_server_name;
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio_rustls::TlsConnector;

/// The most data one check uses, for telling people beforehand.
pub const MAX_DATA_MB: u64 = (ONE_DOWNLOAD_BYTES + DOWNLOAD_BYTES + UPLOAD_BYTES) / 1_000_000;

const ONE_DOWNLOAD_BYTES: u64 = 8_000_000;
const DOWNLOAD_BYTES: u64 = 30_000_000;
const UPLOAD_BYTES: u64 = 16_000_000;
const TIMEOUT: Duration = Duration::from_secs(6);
const QUIET: Duration = Duration::from_millis(3000);
const ONE_DOWNLOAD: Duration = Duration::from_millis(1800);
const DOWNLOAD: Duration = Duration::from_millis(3000);
const UPLOAD: Duration = Duration::from_millis(3000);
const DOWNLOAD_CONNECTIONS: usize = 8;
/// Many, because a few connections take ten seconds or more to fill a long queue.
const UPLOAD_CONNECTIONS: usize = 16;

/// Cloudflare's, which answers quickly almost everywhere.
pub const PUBLIC_NAME_SERVER: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53);

/// Names that every name server knows already, so the time is the server's and the way to it.
const NAMES: [&str; 16] = [
    "www.google.com",
    "www.youtube.com",
    "www.wikipedia.org",
    "www.apple.com",
    "www.amazon.com",
    "www.microsoft.com",
    "www.instagram.com",
    "www.netflix.com",
    "www.reddit.com",
    "www.bing.com",
    "github.com",
    "www.cloudflare.com",
    "www.linkedin.com",
    "www.nytimes.com",
    "www.bbc.co.uk",
    "www.spotify.com",
];

/// What to check, and against which servers.
#[derive(Clone)]
pub struct Exam {
    pub targets: Targets,
    /// Well-known websites, at least 16.
    pub names: Vec<String>,
    /// A fast name server to compare the network's own with.
    pub public_names: SocketAddr,
    /// The port of the network's own name server.
    pub names_port: u16,
    pub device: Device,
    /// A website the person finds slow, as a host name.
    pub site: Option<String>,
    /// The host and port of the Boost server in use.
    pub relay: Option<(String, u16)>,
}

impl Exam {
    pub fn new(device: Device) -> Self {
        let targets = Targets {
            packets: vec![
                PacketTarget::Ping {
                    host: "1.1.1.1".to_string(),
                },
                PacketTarget::Ping {
                    host: "8.8.8.8".to_string(),
                },
                PacketTarget::Stun {
                    host: "stun.cloudflare.com".to_string(),
                    port: 3478,
                },
            ],
            ..Targets::default()
        };
        Self {
            targets,
            names: NAMES.map(String::from).to_vec(),
            public_names: PUBLIC_NAME_SERVER,
            names_port: 53,
            device,
            site: None,
            relay: None,
        }
    }
}

/// What the check is doing, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(i32)]
pub enum Stage {
    Looking = 1,
    Listening = 2,
    Downloading = 3,
    Uploading = 4,
}

/// Measure this device's connection. Takes about 12 seconds, and up to 22 on a slow or distant
/// connection. Dropping the future stops everything it started.
pub async fn examine(exam: &Exam, on_stage: impl Fn(Stage)) -> Evidence {
    let epoch = Instant::now();
    let now = || millis(epoch.elapsed());
    let targets = &exam.targets;
    let mut found = Evidence {
        has_router: exam.device.router.is_some(),
        radio: exam.device.radio.clone(),
        ..Evidence::default()
    };

    on_stage(Stage::Looking);
    let (signed_in, aims, speed_server) = tokio::join!(
        ports::check_portal(targets, TIMEOUT),
        aims(exam),
        names::find(&targets.speed_host, targets.speed_port, exam.public_names),
    );
    found.signed_in = signed_in;
    if signed_in == Some(false) {
        found.seconds = now() / 1000.0;
        return found;
    }
    let pings: Vec<Ipv4Addr> = aims
        .iter()
        .filter_map(|aim| match aim {
            Target::Ping(Point::Internet, ip) => Some(*ip),
            _ => None,
        })
        .collect();
    // Big packets fill a slow line for half a second, so they go before the quiet part.
    let ((down, failed), (up, _), (one, _), big_packets) = tokio::join!(
        load::connect(targets, speed_server, DOWNLOAD_CONNECTIONS, TIMEOUT),
        load::connect(targets, speed_server, UPLOAD_CONNECTIONS, TIMEOUT),
        load::connect(targets, speed_server, 1, TIMEOUT),
        count_big_packets(&pings),
    );
    found.big_packets = big_packets;
    let sampler = Sampler::start(aims, epoch);
    let round_trip = match speed_server {
        Some(addr) => connect_time(addr).await.unwrap_or(0.0),
        None => 0.0,
    };
    // Connections need several round trips to reach full speed.
    let extra = Duration::from_secs_f64((round_trip * 5.0 / 1000.0).min(4.0));

    on_stage(Stage::Listening);
    let before = (exam.device.counters)();
    let from = now();
    let names = &exam.names;
    let own_server = exam.device.name_servers.first().copied();
    tokio::join!(
        tokio::time::sleep(QUIET),
        async {
            if let Some(server) = own_server {
                let answers = names::time_answers(server, exam.names_port, names).await;
                found.own_names = Some(answers);
            }
        },
        async {
            let server = exam.public_names;
            found.public_names =
                names::time_answers(server.ip(), server.port(), &names[..names.len().min(8)]).await;
        },
        async { found.ipv6 = check_ipv6(&targets.speed_host, targets.speed_port).await },
        async {
            if let Some(host) = &exam.site {
                found.site = Some(check_site(exam, host).await);
            }
        },
        async {
            if let Some((host, port)) = &exam.relay {
                let connect_ms = match names::find(host, *port, exam.public_names).await {
                    Some(addr) => connect_times(addr).await,
                    None => Vec::new(),
                };
                found.relay = Some(Relay { connect_ms });
            }
        },
    );
    found.quiet = Span { from, to: now() };
    if let (Some(before), Some(after)) = (before, (exam.device.counters)()) {
        found.quiet_traffic = Some(Counters {
            received: after.received.saturating_sub(before.received),
            sent: after.sent.saturating_sub(before.sent),
        });
    }

    on_stage(Stage::Downloading);
    found.one_download = load::run(
        one,
        Direction::Down,
        ONE_DOWNLOAD_BYTES,
        ONE_DOWNLOAD,
        epoch,
    )
    .await;
    found.download = load::run(down, Direction::Down, DOWNLOAD_BYTES, DOWNLOAD, epoch).await;
    found.download.failed_connections += failed;

    on_stage(Stage::Uploading);
    found.upload = load::run(up, Direction::Up, UPLOAD_BYTES, UPLOAD + extra, epoch).await;
    if let Ok(sampler) = sampler {
        found.tracks = sampler.finish().await;
    }
    found.seconds = now() / 1000.0;
    found
}

/// Where to send small packets. Services that can't be found are left out.
async fn aims(exam: &Exam) -> Vec<Target> {
    let finding = exam
        .targets
        .packets
        .iter()
        .cloned()
        .map(|target| async move {
            match target {
                PacketTarget::Ping { host } => match resolve(&host, 0, TIMEOUT).await.ok()?.ip() {
                    IpAddr::V4(ip) => Some(Target::Ping(Point::Internet, ip)),
                    IpAddr::V6(_) => None,
                },
                PacketTarget::Stun { host, port } => {
                    Some(Target::Stun(resolve(&host, port, TIMEOUT).await.ok()?))
                }
            }
        });
    let mut aims: Vec<_> = in_order(finding).await.into_iter().flatten().collect();
    if let Some(router) = exam.device.router {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(Target::Ping(_, far)) = aims.first().copied() {
            aims.push(Target::FirstRouterTo(far));
        }
        aims.push(Target::Ping(Point::Router, router));
        aims.push(Target::Knock(Point::Router, router));
    }
    aims
}

/// Sends full-size and small packets that may not be split. Some networks lose the big ones without
/// saying so, and then pages hang half way.
async fn count_big_packets(hosts: &[Ipv4Addr]) -> (u32, u32) {
    /// With the headers, 1500 and 1200 bytes.
    const BIG: usize = 1472;
    const SMALL: usize = 1172;
    const TRIES: usize = 3;
    let trying = |size: usize| {
        let tries = hosts.iter().flat_map(|host| [*host; TRIES]);
        in_order(tries.map(move |host| async move {
            let answer = ping_once(host, size);
            matches!(
                tokio::time::timeout(Duration::from_millis(2500), answer).await,
                Ok(Ok(()))
            )
        }))
    };
    let (big, small) = tokio::join!(trying(BIG), trying(SMALL));
    let count = |answers: Vec<bool>| answers.into_iter().filter(|a| *a).count() as u32;
    (count(big), count(small))
}

async fn ping_once(host: Ipv4Addr, size: usize) -> io::Result<()> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4))?;
    socket.set_nonblocking(true)?;
    socket.connect(&SocketAddr::from((host, 0)).into())?;
    let socket = UdpSocket::from_std(socket.into())?;
    let run_id = random::<8>();
    // Zeroes don't change the checksum.
    let mut packet = ping::request(run_id, 0);
    packet.resize(size + 8, 0);
    socket.send(&packet).await?;
    let mut buf = [0u8; 2048];
    loop {
        let n = socket.recv(&mut buf).await?;
        if ping::reply(run_id, &buf[..n]).is_some() {
            return Ok(());
        }
    }
}

async fn check_ipv6(host: &str, port: u16) -> Ipv6 {
    let found = tokio::time::timeout(TIMEOUT, tokio::net::lookup_host((host, port))).await;
    let Some(addr) = found
        .ok()
        .and_then(Result::ok)
        .and_then(|mut all| all.find(SocketAddr::is_ipv6))
    else {
        return Ipv6::default();
    };
    // Choosing a route sends nothing. Without one, apps skip IPv6 at once.
    let offered = match UdpSocket::bind("[::]:0").await {
        Ok(socket) => socket.connect(addr).await.is_ok(),
        Err(_) => false,
    };
    let connect_ms = if offered {
        connect_time(addr).await
    } else {
        None
    };
    Ipv6 {
        offered,
        connect_ms,
    }
}

async fn connect_time(addr: SocketAddr) -> Option<f64> {
    let started = Instant::now();
    let connecting = TcpStream::connect(addr);
    let stream = tokio::time::timeout(Duration::from_millis(2800), connecting).await;
    stream.ok()?.ok()?;
    Some(millis(started.elapsed()))
}

/// Five connections, a moment apart.
async fn connect_times(addr: SocketAddr) -> Vec<Option<f64>> {
    in_order((0..5).map(|i| async move {
        tokio::time::sleep(Duration::from_millis(400) * i).await;
        connect_time(addr).await
    }))
    .await
}

async fn check_site(exam: &Exam, host: &str) -> Site {
    let mut site = Site {
        host: host.to_string(),
        ..Site::default()
    };
    if let Some(addr) = names::find(host, 443, exam.public_names).await {
        (site.connect_ms, site.first_byte_ms) =
            tokio::join!(connect_times(addr), first_byte(&exam.targets, host, addr));
    }
    site
}

/// Time from asking `host` for its front page to the first byte of the answer.
async fn first_byte(targets: &Targets, host: &str, addr: SocketAddr) -> Option<f64> {
    let asking = async {
        let tcp = TcpStream::connect(addr).await?;
        tcp.set_nodelay(true)?;
        let name = parse_server_name(host).map_err(io::Error::other)?;
        let tls = TlsConnector::from(targets.tls.clone());
        let mut stream = tls.connect(name, tcp).await?;
        let request = format!(
            "GET / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: SkyMux/{}\r\nConnection: close\r\n\r\n",
            env!("CARGO_PKG_VERSION")
        );
        let started = Instant::now();
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        stream.read_u8().await?;
        io::Result::Ok(millis(started.elapsed()))
    };
    tokio::time::timeout(Duration::from_secs(8), asking)
        .await
        .ok()?
        .ok()
}
