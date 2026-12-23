//! One complete relay + client + origin deployment, each side on its own Tokio runtime.

use super::account::{tag_thread, Side};
#[cfg(target_os = "linux")]
use super::link::{Namespace, PacketLink, PacketProfile, RELAY_IP};
use super::load::{serve_origin, Route};
use crate::origin_fixtures::generate_test_pki;
use crate::{free_port, TempDir};
use anyhow::{anyhow, ensure, Context, Result};
use rustls::client::Resumption;
use rustls::ClientConfig;
use skymux_client::direct::{run_direct_listeners, DirectAccelerator};
use skymux_client::{run_client_listeners, ClientListenConfig};
use skymux_core::{CarrierPool, PoolConfig, PoolMetrics};
use skymux_net::{
    build_client_tls_config, build_https_client_tls_config, build_https_server_tls_config,
    build_server_tls_config, EgressPolicy,
};
use skymux_relay::{run_relay, run_ws_relay, RelayConfig};
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio_rustls::TlsAcceptor;

/// Same pool size as the mobile apps and `eval-geo`.
pub const CARRIERS: usize = 8;
/// HTTPS origins on different ports, so that a visit can be the first one to its site.
pub const SITES: usize = 20;
const WS_TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Native carriers: mutual TLS 1.3 over TCP.
    Mtls,
    /// WebSocket carriers without TLS, as a relay behind an HTTPS front end sees them.
    PlainWs,
}

#[cfg(target_os = "linux")]
type ThreadNs = Option<Namespace>;
#[cfg(not(target_os = "linux"))]
type ThreadNs = Option<std::convert::Infallible>;

pub struct Stack {
    // Field order matters: runtimes stop before the link they send packets over.
    load: Runtime,
    client: Runtime,
    _relay: Runtime,
    _origin: Runtime,
    pool: Arc<CarrierPool>,
    socks: SocketAddr,
    direct_mode_socks: SocketAddr,
    origin_plain: SocketAddr,
    sites: Vec<SocketAddr>,
    direct_ip: Ipv4Addr,
    tls: Arc<ClientConfig>,
    #[cfg(target_os = "linux")]
    pub link: Option<PacketLink>,
    _dir: TempDir,
}

impl Stack {
    /// Everything on loopback: measures what SkyMux costs when the network costs nothing.
    pub fn loopback(transport: Transport) -> Result<Self> {
        Self::start(transport, free_port()?, Ipv4Addr::LOCALHOST, None, None)
    }

    /// Client and relay on either side of a simulated satellite link.
    #[cfg(target_os = "linux")]
    pub fn satellite(profile: PacketProfile) -> Result<Self> {
        let port = free_port()?;
        let link = PacketLink::start(profile, port)?;
        let (client_ns, relay_ns) = (link.client_ns.clone(), link.relay_ns.clone());
        let mut stack = Self::start(
            Transport::Mtls,
            port,
            RELAY_IP,
            Some(client_ns),
            Some(relay_ns),
        )?;
        stack.link = Some(link);
        Ok(stack)
    }

    fn start(
        transport: Transport,
        relay_port: u16,
        relay_ip: Ipv4Addr,
        client_ns: ThreadNs,
        relay_ns: ThreadNs,
    ) -> Result<Self> {
        let dir = TempDir::new("skymux-bench-", None)?;
        let pki = generate_test_pki(&dir.path().join("pki"))?;
        let client_crt = pki.ca_crt.with_file_name("client.crt");
        let client_key = pki.ca_crt.with_file_name("client.key");

        let origin = runtime(Side::Origin, relay_ns.clone())?;
        let acceptor =
            TlsAcceptor::from(build_https_server_tls_config(&pki.srv_crt, &pki.srv_key)?);
        let (origin_plain, sites) = run_on(&origin, async move {
            let plain = TcpListener::bind("0.0.0.0:0").await?;
            let port = plain.local_addr()?.port();
            tokio::spawn(serve_origin(plain, None));
            let mut sites = Vec::new();
            for _ in 0..SITES {
                let site = TcpListener::bind("0.0.0.0:0").await?;
                sites.push(SocketAddr::from((
                    Ipv4Addr::LOCALHOST,
                    site.local_addr()?.port(),
                )));
                tokio::spawn(serve_origin(site, Some(acceptor.clone())));
            }
            Ok((port, sites))
        })?;

        let relay = runtime(Side::Relay, relay_ns)?;
        let relay_config = RelayConfig {
            listen_addr: format!("{relay_ip}:{relay_port}"),
            egress_policy: EgressPolicy {
                allow_loopback: true,
                ..EgressPolicy::default()
            },
            ..RelayConfig::default()
        };
        let relay_tls = build_server_tls_config(&pki.ca_crt, &pki.srv_crt, &pki.srv_key)?;
        relay.spawn(async move {
            let res = match transport {
                Transport::Mtls => run_relay(relay_config, relay_tls).await,
                Transport::PlainWs => run_ws_relay(relay_config, WS_TOKEN.to_string()).await,
            };
            if let Err(e) = res {
                eprintln!("benchmark relay stopped: {e:#}");
            }
        });

        // The options `skymux connect` uses by default, apart from the pool size.
        let mut pool_config = PoolConfig::default();
        pool_config.server_name = "localhost".to_string();
        pool_config.num_carriers = CARRIERS;
        pool_config.optimistic_open = true;
        pool_config.priority_scheduling = true;
        pool_config.blackhole_watchdog = true;
        pool_config.allow_insecure_ws = true;
        match transport {
            Transport::Mtls => pool_config.relay_addr = format!("{relay_ip}:{relay_port}"),
            Transport::PlainWs => {
                pool_config.relay_addr = format!("ws://{relay_ip}:{relay_port}/mux");
                pool_config.auth_token = Some(WS_TOKEN.to_string());
            }
        }
        let client = runtime(Side::Client, client_ns.clone())?;
        let client_tls = build_client_tls_config(&pki.ca_crt, &client_crt, &client_key)?;
        let (pool, socks, direct_mode_socks) = run_on(&client, async move {
            // Let the relay bind first, so that no carrier starts out in reconnect backoff.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let pool = match transport {
                Transport::Mtls => CarrierPool::start(pool_config, client_tls)?,
                Transport::PlainWs => CarrierPool::start_ws(pool_config)?,
            };
            let [socks, http, direct_socks, direct_http] = free_ports_here().await?;
            let listen = ClientListenConfig {
                socks_listen: socks.to_string(),
                http_listen: http.to_string(),
                accel_listen: None,
                control_listen: None,
                ..ClientListenConfig::default()
            };
            tokio::spawn(run_client_listeners(pool.clone(), listen));
            tokio::spawn(run_direct_listeners(
                Arc::new(DirectAccelerator::new()),
                direct_socks.to_string(),
                direct_http.to_string(),
                None,
            ));
            listening(socks).await?;
            listening(direct_socks).await?;
            Ok((pool, socks, direct_socks))
        })?;

        let mut tls = (*build_https_client_tls_config(&pki.ca_crt)?).clone();
        // Every TLS sample is a first visit.
        tls.resumption = Resumption::disabled();
        let stack = Self {
            load: runtime(Side::Load, client_ns)?,
            client,
            _relay: relay,
            _origin: origin,
            pool,
            socks,
            direct_mode_socks,
            origin_plain: (Ipv4Addr::LOCALHOST, origin_plain).into(),
            sites,
            direct_ip: relay_ip,
            tls: Arc::new(tls),
            #[cfg(target_os = "linux")]
            link: None,
            _dir: dir,
        };
        stack
            .wait_for(Duration::from_secs(20), |m| m.live_carriers == CARRIERS)
            .context("carriers did not come up")?;
        Ok(stack)
    }

    /// Run `fut` on the load generator's threads and wait for it.
    pub fn run<T, F>(&self, fut: F) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        run_on(&self.load, fut)
    }

    /// Start `fut` on the load generator's threads.
    pub fn spawn<T, F>(&self, fut: F) -> tokio::task::JoinHandle<T>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        self.load.spawn(fut)
    }

    pub fn via_skymux(&self, tls: bool) -> Route {
        Route {
            socks: Some(self.socks),
            origin: if tls {
                self.sites[0]
            } else {
                self.origin_plain
            },
            tls: tls.then(|| self.tls.clone()),
        }
    }

    /// `route`, aimed at another HTTPS site. `site` must be below [`SITES`].
    pub fn to_site(&self, mut route: Route, site: usize) -> Route {
        route.origin.set_port(self.sites[site].port());
        route
    }

    /// The same request without SkyMux, across the same link.
    pub fn direct(&self, tls: bool) -> Route {
        let mut route = self.via_skymux(tls);
        route.socks = None;
        route.origin.set_ip(self.direct_ip.into());
        route
    }

    /// Through Direct Mode, SkyMux's proxy that works without a relay.
    pub fn via_direct_mode(&self, tls: bool) -> Route {
        Route {
            socks: Some(self.direct_mode_socks),
            ..self.direct(tls)
        }
    }

    pub fn metrics(&self) -> PoolMetrics {
        self.client.block_on(self.pool.metrics())
    }

    /// Poll the client's own metrics until `done`; returns how long that took.
    pub fn wait_for(
        &self,
        timeout: Duration,
        done: impl Fn(&PoolMetrics) -> bool,
    ) -> Result<Duration> {
        let start = Instant::now();
        loop {
            let m = self.metrics();
            if done(&m) {
                return Ok(start.elapsed());
            }
            ensure!(
                start.elapsed() < timeout,
                "timed out with {} of {CARRIERS} carriers live",
                m.live_carriers
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Four different free ports in the calling thread's namespace.
async fn free_ports_here() -> Result<[SocketAddr; 4]> {
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(TcpListener::bind("127.0.0.1:0").await?);
    }
    Ok([
        held[0].local_addr()?,
        held[1].local_addr()?,
        held[2].local_addr()?,
        held[3].local_addr()?,
    ])
}

/// Wait until something accepts connections at `addr`.
async fn listening(addr: SocketAddr) -> Result<()> {
    for _ in 0..100 {
        if TcpStream::connect(addr).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(anyhow!("nothing listens on {addr}"))
}

fn runtime(side: Side, ns: ThreadNs) -> Result<Runtime> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .enable_all()
        .thread_name(side.thread_name())
        .on_thread_start(move || {
            tag_thread(side);
            #[cfg(target_os = "linux")]
            if let Some(ns) = &ns {
                ns.enter()
                    .expect("a thread of the benchmark must be able to join its own namespace");
            }
            #[cfg(not(target_os = "linux"))]
            let _ = &ns;
        });
    Ok(builder.build()?)
}

/// `Runtime::block_on` would poll `fut` on the calling thread, outside the side's namespace and
/// accounting, so hand it to a worker.
fn run_on<T, F>(rt: &Runtime, fut: F) -> Result<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    rt.block_on(rt.spawn(fut))
        .map_err(|e| anyhow!("benchmark task failed: {e}"))?
}
