//! SkyMux running on this device: the local proxies and the dashboard, in either [`Mode`].

use crate::app_traffic::AppTraffic;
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
use crate::page_times::{self, PageTimes};
use crate::proxy::express::{
    save_page, ExpressRoute, LocalPages, NextPages, RecentPages, SaveError,
};
use crate::proxy::http::handle_http;
use crate::proxy::socks5::handle_socks5;
use crate::proxy::{accept_loop, dialer, most_connections, Protocol, Route};
use crate::recorder::targets::full_handshake_config;
use crate::saved::{PageKind, SavedPages};
use crate::trouble::{self, Lookout, Trouble};
use anyhow::{anyhow, Context, Result};
use skymux_core::{DeviceEvent, ExtraNetwork};
use skymux_net::PerIpRateLimiter;
use skymux_proto::packages::MAX_REPLY_BYTES;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{lookup_host, TcpListener};
use tokio::sync::{watch, Notify, Semaphore};
use tokio::task::JoinSet;
use tracing::info;

/// How soon a running SkyMux notices that its owner started or stopped sharing.
const SHARING_CHECK: Duration = Duration::from_secs(2);

/// A running SkyMux. Dropping it closes every listener; connections already open carry on until
/// they end or the runtime stops.
pub struct Engine {
    mode: Mode,
    traffic: Arc<AppTraffic>,
    direct_sites: Arc<DirectSites>,
    proxies: Proxies,
    pages: LocalPages,
    is_metered: watch::Sender<Option<bool>>,
    shares_learning: watch::Sender<bool>,
    lookout: Arc<Lookout>,
    servers: JoinSet<()>,
}

impl Engine {
    /// Open every listener, then serve in the background. Fails without leaving anything open if
    /// an address is taken, or if other devices could reach it.
    pub async fn start(mode: impl Into<Mode>, cfg: ClientListenConfig) -> Result<Self> {
        let mode = mode.into();
        check_limits(&cfg)?;

        let control = match &cfg.control_listen {
            Some(addr) => Some(bind(addr).await?),
            None => None,
        };
        let (socks, socks_addr) = bind(&cfg.socks_listen).await?;
        let (http, http_addr) = bind(&cfg.http_listen).await?;
        let optional = match &control {
            Some((_, control)) => bind_after(*control).await,
            None => None,
        };
        let proxies = Proxies {
            socks: socks_addr,
            http: http_addr,
            optional: match (&mode, &optional) {
                (Mode::Direct(_), Some((_, addr))) => *addr,
                _ => http_addr,
            },
        };

        info!(
            mode = mode.name(),
            socks = %proxies.socks,
            http = %proxies.http,
            control = ?control.as_ref().map(|(_, addr)| addr),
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
        let mut servers = JoinSet::new();
        let express_route = match &mode {
            Mode::Relay(pool) => Some(ExpressRoute(pool.clone())),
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
            saved: cfg.saved_pages,
            recent: RecentPages::default(),
            next: NextPages::new(is_computer),
            pictures: Arc::default(),
            list_changed: Arc::new(Notify::new()),
        };
        let (is_metered, _) = watch::channel(is_computer.then_some(false));
        if let (Mode::Relay(pool), Some(packer)) = (&mode, packer(&pages, &is_metered)) {
            let changed = pages.list_changed.clone();
            servers.spawn(keep_packed(packer, pool.clone(), changed));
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
                let when_down = Arc::new(through().only_when_down());
                let computer_route = if cfg.direct_when_down {
                    &when_down
                } else {
                    &without_fallback
                };
                spawn_socks(&mut servers, computer_route, socks, &slots);
                let http_route = if cfg.http_falls_back {
                    &traffic
                } else {
                    computer_route
                };
                spawn_http(&mut servers, http_route, http, &slots, &pages);
                // A browser may still go by the setup file from before a switch to the relay. If this
                // port refused it, it would go around the relay.
                if let Some((listener, _)) = optional {
                    spawn_http(&mut servers, http_route, listener, &slots, &pages);
                }
            }
            Mode::Direct(accel) => {
                spawn_socks(&mut servers, accel, socks, &slots);
                spawn_http(&mut servers, accel, http, &slots, &pages);
                if let Some((listener, at)) = optional {
                    let (route, slots, pages) = (accel.clone(), slots.clone(), pages.clone());
                    let serve = move |listener| serve_http(listener, &route, &slots, &pages);
                    servers.spawn(accel.clone().serve_while_near(listener, at, serve));
                }
            }
        }
        let mut targets = trouble::targets();
        if let Some(roots) = cfg.check_roots {
            targets.tls = Arc::new(full_handshake_config(roots));
        }
        let lookout = Lookout::new(mode.clone(), proxies.http, !cfg.always_relay, targets);
        if let Some((listener, _)) = control {
            let state = Arc::new(ControlServerState {
                lookout: lookout.clone(),
                mode: mode.clone(),
                proxies: proxies.clone(),
                rate_limiter: PerIpRateLimiter::with_default_cap(
                    cfg.control_rate_limit_max_requests,
                    cfg.control_rate_limit_window,
                ),
                header_timeout: cfg.control_header_timeout,
            });
            servers.spawn(run_control_server(
                listener,
                state,
                cfg.control_max_concurrent_connections,
            ));
        }

        Ok(Self {
            mode,
            traffic,
            direct_sites,
            proxies,
            pages,
            is_metered,
            shares_learning,
            lookout,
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

    /// Call `on_change` with whose fault it is when nothing loads, and with [`Trouble::None`] when that
    /// is over.
    pub fn follow_trouble(&mut self, on_change: impl Fn(Trouble) + Send + Sync + 'static) {
        self.servers.spawn(self.lookout.clone().follow(on_change));
    }

    pub async fn diagnostics(&self) -> Diagnostics {
        self.mode.diagnostics().await
    }

    /// Load a small page `rounds` times with and without SkyMux.
    pub async fn page_times(&self, rounds: u32) -> Result<PageTimes> {
        page_times::compare(self.proxies.socks, rounds).await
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
    Ok(())
}

async fn bind(addr: &str) -> Result<(TcpListener, SocketAddr)> {
    let cannot = || format!("cannot listen on {addr}");
    let addresses: Vec<_> = lookup_host(addr).await.with_context(cannot)?.collect();
    if addresses.iter().any(|a| !is_loopback_ip(a.ip())) {
        return Err(anyhow!(
            "{addr} is open to other devices. SkyMux listens only on this one, such as on 127.0.0.1"
        ));
    }
    let listener = TcpListener::bind(&addresses[..])
        .await
        .with_context(cannot)?;
    let bound = listener.local_addr()?;
    Ok((listener, bound))
}

/// Listens on the port after `address`. A browser keeps the setup file for hours, so it must find the
/// same port after a restart and in the other mode. If another program has it, the file names the
/// ordinary proxy.
async fn bind_after(address: SocketAddr) -> Option<(TcpListener, SocketAddr)> {
    let next = SocketAddr::new(address.ip(), address.port().checked_add(1)?);
    bind(&next.to_string()).await.ok()
}

fn spawn_socks<R: Route>(
    servers: &mut JoinSet<()>,
    route: &Arc<R>,
    listener: TcpListener,
    slots: &Arc<Semaphore>,
) {
    let (slots, route) = (slots.clone(), route.clone());
    let socks = Protocol::Socks5;
    servers.spawn(accept_loop(listener, socks, slots, route, handle_socks5));
}

fn spawn_http<R: Route>(
    servers: &mut JoinSet<()>,
    route: &Arc<R>,
    listener: TcpListener,
    slots: &Arc<Semaphore>,
    pages: &LocalPages,
) {
    servers.spawn(serve_http(listener, route, slots, pages));
}

fn serve_http<R: Route>(
    listener: TcpListener,
    route: &Arc<R>,
    slots: &Arc<Semaphore>,
    pages: &LocalPages,
) -> impl Future<Output = ()> + Send + use<R> {
    let (slots, route) = (slots.clone(), route.clone());
    let pages = pages.clone();
    let handle = move |app, route| handle_http(app, route, pages.clone());
    accept_loop(listener, Protocol::Http, slots, route, handle)
}
