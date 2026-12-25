//! SkyMux running on this device: the local proxies and the dashboard, in either [`Mode`].

use crate::app_traffic::AppTraffic;
use crate::asking::keep_asking;
use crate::auth::ProxyAuth;
use crate::cache::EdgeCache;
use crate::config::{is_loopback_ip, ClientListenConfig};
use crate::control::{run_control_server, ControlServerState};
use crate::device_watch::DeviceWatch;
use crate::direct::DirectAccelerator;
use crate::direct_sites::DirectSites;
use crate::learning::keep_improving;
use crate::mode::{Diagnostics, Mode, Proxies, Status};
use crate::pack_list::Browser;
use crate::packages::AskRelay;
use crate::packing::{keep_packed, Packer};
use crate::probe::ProbeError;
use crate::proxy::edge::handle_accel_edge;
use crate::proxy::express::{
    save_page, ExpressRoute, LocalPages, NextPages, RecentPages, SaveError,
};
use crate::proxy::http::handle_http;
use crate::proxy::socks5::handle_socks5;
use crate::proxy::{accept_loop, dialer, most_connections, Protocol, Route};
use crate::questions::Questions;
use crate::saved::{PageKind, SavedPages};
use anyhow::{anyhow, Context, Result};
use skymux_core::{AbProbeRun, DeviceEvent, ExtraNetwork};
use skymux_net::{EgressPolicy, PerIpRateLimiter};
use skymux_proto::packages::MAX_REPLY_BYTES;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{watch, Notify, Semaphore};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tracing::{info, warn};

/// How soon a running SkyMux notices that its owner started or stopped sharing.
const SHARING_CHECK: Duration = Duration::from_secs(2);

/// A running SkyMux. Dropping it closes every listener; connections already open carry on until
/// they end or the runtime stops.
pub struct Engine {
    mode: Mode,
    traffic: Arc<AppTraffic>,
    direct_sites: Arc<DirectSites>,
    proxies: Proxies,
    probe_policy: Arc<EgressPolicy>,
    probe_timeout: Duration,
    pages: LocalPages,
    is_metered: watch::Sender<Option<bool>>,
    shares_learning: watch::Sender<bool>,
    servers: JoinSet<()>,
}

impl Engine {
    /// Open every listener, then serve in the background. Fails without leaving anything open if
    /// an address is taken, or if it would let other devices in without a login.
    pub async fn start(mode: impl Into<Mode>, cfg: ClientListenConfig) -> Result<Self> {
        let mode = mode.into();
        check_limits(&cfg)?;
        if cfg.accel_listen.is_some() && matches!(mode, Mode::Direct(_)) {
            return Err(anyhow!("the edge proxy (accel_listen) needs a relay"));
        }
        let auth = cfg.proxy_auth.clone().map(Arc::new);
        let auth_token = cfg.control_auth_token.clone().map(Arc::new);

        let control = match &cfg.control_listen {
            Some(addr) => Some(bind_control(addr, &cfg).await?),
            None => None,
        };
        let has_login = auth.is_some();
        let (socks, socks_addr) = bind_proxy("SOCKS5", &cfg.socks_listen, has_login).await?;
        let (http, http_addr) = bind_proxy("HTTP CONNECT", &cfg.http_listen, has_login).await?;
        let accel = match &cfg.accel_listen {
            Some(addr) => Some(bind_proxy("1-RTT Edge", addr, has_login).await?),
            None => None,
        };
        let proxies = Proxies {
            socks: socks_addr,
            http: http_addr,
            accel: accel.as_ref().map(|(_, addr)| *addr),
            auth: auth.clone(),
        };

        info!(
            mode = mode.name(),
            socks = %proxies.socks,
            http = %proxies.http,
            accel = ?proxies.accel,
            control = ?control.as_ref().map(|(_, addr)| addr),
            proxy_auth = has_login,
            control_auth = auth_token.is_some(),
            control_tls = cfg.control_tls.is_some(),
            "skymux is listening"
        );

        let direct_sites = Arc::new(DirectSites::new(&cfg.direct_sites)?);
        let (relay, direct) = match &mode {
            Mode::Relay(pool) => (Some(pool.clone()), Arc::new(DirectAccelerator::new())),
            Mode::Direct(accel) => (None, accel.clone()),
        };
        let through = || {
            AppTraffic::new(relay.clone(), direct.clone())
                .with_direct_sites(direct_sites.clone())
                .always_relay(cfg.always_relay)
        };
        let traffic = Arc::new(through());
        let without_fallback = Arc::new(through().without_fallback());
        let probe_policy = Arc::new(cfg.probe_egress_policy);
        let mut servers = JoinSet::new();
        let express_route = match &mode {
            Mode::Relay(pool) => Some(ExpressRoute::start(&mut servers, pool, cfg.express_loader)?),
            Mode::Direct(_) => None,
        };
        let dial = match &mode {
            Mode::Relay(_) => dialer(without_fallback.clone()),
            Mode::Direct(accel) => dialer(accel.clone()),
        };
        let packages = cfg.packages.zip(express_route.clone());
        let packages = packages.map(|(registries, route)| {
            let ask: AskRelay = Arc::new(move |request| {
                let route = route.clone();
                Box::pin(async move { route.ask_relay(request, MAX_REPLY_BYTES).await })
            });
            registries.start(dial, ask)
        });
        // Only a phone keeps its list off the local page, and there the app has to say what data costs.
        let is_computer = cfg.saved_pages.as_ref().is_some_and(SavedPages::is_listed);
        let pages = LocalPages {
            packages: packages.transpose()?,
            route: express_route,
            questions: cfg.saved_pages.clone().map(|saved| {
                let relay = match &mode {
                    Mode::Relay(pool) => &*pool.config().relay_addr,
                    Mode::Direct(_) => "",
                };
                Questions::new(saved, relay)
            }),
            saved: cfg.saved_pages,
            recent: RecentPages::default(),
            next: NextPages::new(is_computer),
            pictures: Arc::default(),
            videos: Arc::default(),
            list_changed: Arc::new(Notify::new()),
        };
        let (is_metered, _) = watch::channel(is_computer.then_some(false));
        if let (Mode::Relay(pool), Some(packer)) = (&mode, packer(&pages, &is_metered)) {
            let changed = pages.list_changed.clone();
            servers.spawn(keep_packed(packer, pool.clone(), changed));
        }
        if let (Some(route), Some(questions)) = (&pages.route, &pages.questions) {
            servers.spawn(keep_asking(questions.clone(), route.clone()));
        }
        let (shares_learning, _) = watch::channel(cfg.learning.share);
        let is_direct = matches!(mode, Mode::Direct(_));
        let steps_aside = !cfg.always_relay || !cfg.direct_sites.is_empty();
        let slots = most_connections(cfg.open_files, is_direct, steps_aside);
        let slots = Arc::new(Semaphore::new(slots));
        match &mode {
            Mode::Relay(pool) => {
                let share = shares_learning.subscribe();
                servers.spawn(keep_improving(pool.clone(), cfg.learning, share));
                spawn_socks(&mut servers, &without_fallback, socks, &slots, &auth);
                if cfg.http_falls_back {
                    spawn_http(&mut servers, &traffic, http, &slots, &auth, &pages);
                } else {
                    spawn_http(&mut servers, &without_fallback, http, &slots, &auth, &pages);
                }
                if let Some((listener, _)) = accel {
                    let cache = Arc::new(EdgeCache::new(4096));
                    let handle =
                        move |app, pool, auth| handle_accel_edge(app, pool, cache.clone(), auth);
                    let http = Protocol::Http;
                    servers.spawn(accept_loop(
                        listener,
                        http,
                        slots,
                        pool.clone(),
                        auth,
                        handle,
                    ));
                }
            }
            Mode::Direct(accel) => {
                spawn_socks(&mut servers, accel, socks, &slots, &auth);
                spawn_http(&mut servers, accel, http, &slots, &auth, &pages);
            }
        }
        if let Some((listener, bound_addr)) = control {
            let lan_share_enabled =
                cfg.lan_share || proxies.ips().iter().any(|ip| !is_loopback_ip(*ip));
            let state = Arc::new(ControlServerState {
                mode: mode.clone(),
                proxies: proxies.clone(),
                bound_addr,
                lan_share_enabled,
                lan_share_ips_override: cfg.lan_share_ips_override,
                auth_token,
                probe_egress_policy: probe_policy.clone(),
                probe_semaphore: Arc::new(Semaphore::new(cfg.max_concurrent_probes)),
                probe_timeout: cfg.probe_timeout,
                rate_limiter: Arc::new(PerIpRateLimiter::with_default_cap(
                    cfg.control_rate_limit_max_requests,
                    cfg.control_rate_limit_window,
                )),
                header_timeout: cfg.control_header_timeout,
            });
            servers.spawn(run_control_server(
                listener,
                state,
                cfg.control_tls.map(TlsAcceptor::from),
                cfg.control_max_concurrent_connections,
            ));
        }

        Ok(Self {
            mode,
            traffic,
            direct_sites,
            proxies,
            probe_policy,
            probe_timeout: cfg.probe_timeout,
            pages,
            is_metered,
            shares_learning,
            servers,
        })
    }

    /// Where the proxies ended up, which matters when a port was given as 0.
    pub fn proxies(&self) -> &Proxies {
        &self.proxies
    }

    /// Carries connections that reach SkyMux as packets instead of through its proxies.
    pub fn app_traffic(&self) -> &Arc<AppTraffic> {
        &self.traffic
    }

    /// Replaces the sites that skip the relay. Their open connections end, so that apps connect
    /// again the new way.
    pub fn set_direct_sites(&self, sites: &[String]) -> Result<()> {
        self.direct_sites.set(sites)
    }

    pub async fn status(&self) -> Status {
        self.mode.status().await
    }

    pub async fn diagnostics(&self) -> Diagnostics {
        self.mode.diagnostics().await
    }

    /// Load `url` `rounds` times with and without SkyMux.
    pub async fn speed_test(&self, url: &str, rounds: usize) -> Result<AbProbeRun, ProbeError> {
        let deadline = Instant::now() + self.probe_timeout;
        self.mode
            .speed_test(&self.proxies, url, rounds, &self.probe_policy, deadline)
            .await
    }

    /// Save the page at `address` on this device, or load what changed in the saved copy. The relay
    /// can read the page.
    pub async fn save_page(
        &self,
        address: &str,
        user_agent: &str,
        accept_language: &str,
    ) -> Result<(), SaveError> {
        match (&self.pages.route, &self.pages.saved) {
            (Some(route), Some(saved)) => {
                let browser = Browser {
                    user_agent: user_agent.to_string(),
                    accept_language: accept_language.to_string(),
                };
                save_page(route, saved, address, PageKind::Picked, &browser).await
            }
            _ => Err(SaveError::NoRelay),
        }
    }

    /// Look at the packing list again, after another part of the app changed it.
    pub fn pack_list_changed(&self) {
        self.pages.list_changed.notify_one();
    }

    /// Say whether data costs money on the current network. A phone's engine packs pages by itself
    /// only after this, and stops when the answer changes to one that the reader's choices forbid.
    pub fn set_metered(&self, is_metered: bool) {
        self.is_metered.send_replace(Some(is_metered));
        self.pack_list_changed();
    }

    /// Start or stop loading the pages that an open Express page links to. For phones, where it is
    /// off until this is called. Computers read the choice themselves.
    pub fn load_next_pages(&self, on: bool) {
        self.pages.next.switch(on);
    }

    /// Start or stop looking names up at the public server that Direct Mode was given, if any.
    pub fn use_public_names(&self, on: bool) {
        if let Mode::Direct(accel) = &self.mode {
            accel.use_public_names(on);
        }
    }

    /// Start or stop trying settings and sharing how they did. Better settings are used either way.
    pub fn share_learning(&self, share: bool) {
        self.shares_learning
            .send_if_modified(|now| std::mem::replace(now, share) != share);
    }

    /// Ask `shares` every few seconds and do as it says. For computers, where the choice is made
    /// in another program while this one runs.
    pub fn follow_sharing(&mut self, shares: impl Fn() -> bool + Send + 'static) {
        let shares_learning = self.shares_learning.clone();
        self.servers.spawn(async move {
            loop {
                tokio::time::sleep(SHARING_CHECK).await;
                let share = shares();
                shares_learning.send_if_modified(|now| std::mem::replace(now, share) != share);
            }
        });
    }

    pub async fn device_event(&self, event: DeviceEvent) {
        tell_device_event(&self.traffic, &self.mode, event).await;
    }

    /// Notice by itself when this device changes network or wakes up. For computers, where nobody
    /// calls [`device_event`](Self::device_event).
    pub fn watch_device(&mut self) {
        let (traffic, mode) = (self.traffic.clone(), self.mode.clone());
        self.servers.spawn(async move {
            let mut device = DeviceWatch::new();
            loop {
                tell_device_event(&traffic, &mode, device.next().await).await;
            }
        });
    }

    /// Use a second network of this device beside the main one, or stop with `None`.
    pub async fn set_extra_network(&self, extra: Option<ExtraNetwork>) -> Result<()> {
        match &self.mode {
            Mode::Relay(pool) => pool.set_extra_network(extra).await,
            // Without a relay nobody puts the two halves together.
            Mode::Direct(_) if extra.is_some() => {
                return Err(anyhow!("using two networks at once needs a relay"));
            }
            Mode::Direct(_) => {}
        }
        Ok(())
    }

    /// Wait for a server to stop. They run until the engine is dropped, so this returns only if
    /// one of them crashed.
    pub async fn stopped(&mut self) -> anyhow::Error {
        match self.servers.join_next().await {
            Some(Err(e)) => anyhow!("SkyMux stopped: {e}"),
            _ => anyhow!("SkyMux stopped"),
        }
    }
}

async fn tell_device_event(traffic: &AppTraffic, mode: &Mode, event: DeviceEvent) {
    if event == DeviceEvent::NetworkChanged {
        traffic.network_changed();
    }
    mode.device_event(event).await;
}

fn packer(pages: &LocalPages, is_metered: &watch::Sender<Option<bool>>) -> Option<Packer> {
    Some(Packer {
        is_metered: is_metered.subscribe(),
        route: pages.route.clone()?,
        saved: pages.saved.clone()?,
    })
}

fn check_limits(cfg: &ClientListenConfig) -> Result<()> {
    let positive = [
        ("max_concurrent_probes", cfg.max_concurrent_probes > 0),
        ("probe_timeout", !cfg.probe_timeout.is_zero()),
        (
            "control_max_concurrent_connections",
            cfg.control_max_concurrent_connections > 0,
        ),
        (
            "control_rate_limit_max_requests",
            cfg.control_rate_limit_max_requests > 0,
        ),
        (
            "control_rate_limit_window",
            !cfg.control_rate_limit_window.is_zero(),
        ),
        (
            "control_header_timeout",
            !cfg.control_header_timeout.is_zero(),
        ),
    ];
    if let Some((name, _)) = positive.iter().find(|(_, ok)| !ok) {
        return Err(anyhow!("{name} must be greater than zero"));
    }
    if let Some(auth) = &cfg.proxy_auth {
        auth.validate()?;
    }
    if cfg
        .control_auth_token
        .as_ref()
        .is_some_and(|t| t.trim().is_empty())
    {
        return Err(anyhow!("control_auth_token must not be empty"));
    }
    Ok(())
}

async fn bind(addr: &str) -> Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot listen on {addr}"))?;
    let bound = listener.local_addr()?;
    Ok((listener, bound))
}

async fn bind_proxy(what: &str, addr: &str, has_login: bool) -> Result<(TcpListener, SocketAddr)> {
    let (listener, bound) = bind(addr).await?;
    if !is_loopback_ip(bound.ip()) && !has_login {
        return Err(anyhow!(
            "refusing to bind {what} proxy on non-loopback address {bound} without proxy_auth"
        ));
    }
    Ok((listener, bound))
}

async fn bind_control(addr: &str, cfg: &ClientListenConfig) -> Result<(TcpListener, SocketAddr)> {
    let (listener, bound) = bind(addr).await?;
    if is_loopback_ip(bound.ip()) {
        return Ok((listener, bound));
    }
    if cfg.control_auth_token.is_none() {
        return Err(anyhow!(
            "refusing to bind control server on non-loopback address {bound} without control_auth_token"
        ));
    }
    if cfg.control_tls.is_none() {
        if !cfg.allow_insecure_control_http {
            return Err(anyhow!(
                "refusing to bind plaintext HTTP control server on non-loopback address {bound} without control_tls (configure --control-tls-cert/--control-tls-key, or pass --allow-insecure-control-http when behind a TLS reverse proxy)"
            ));
        }
        warn!(
            control = %bound,
            "binding plaintext HTTP control server on non-loopback address with allow_insecure_control_http=true; ensure a TLS reverse proxy protects Bearer tokens in transit"
        );
    }
    Ok((listener, bound))
}

fn spawn_socks<R: Route>(
    servers: &mut JoinSet<()>,
    route: &Arc<R>,
    listener: TcpListener,
    slots: &Arc<Semaphore>,
    auth: &Option<Arc<ProxyAuth>>,
) {
    let (slots, route, auth) = (slots.clone(), route.clone(), auth.clone());
    let socks = Protocol::Socks5;
    servers.spawn(accept_loop(
        listener,
        socks,
        slots,
        route,
        auth,
        handle_socks5,
    ));
}

fn spawn_http<R: Route>(
    servers: &mut JoinSet<()>,
    route: &Arc<R>,
    listener: TcpListener,
    slots: &Arc<Semaphore>,
    auth: &Option<Arc<ProxyAuth>>,
    pages: &LocalPages,
) {
    let (slots, route, auth) = (slots.clone(), route.clone(), auth.clone());
    let pages = pages.clone();
    let handle = move |app, route, auth| handle_http(app, route, auth, pages.clone());
    let http = Protocol::Http;
    servers.spawn(accept_loop(listener, http, slots, route, auth, handle));
}
