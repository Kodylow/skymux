//! Where the relay is: what the name lookup says, and where it was last reached.
//!
//! On Wi-Fi with a sign-in page the lookup can lie. Every name then leads to that page, which
//! accepts connections but cannot prove that it is the relay. So an address counts as the relay's
//! only once the relay has proven itself there, and one that failed to do so is avoided for a while,
//! because the system may repeat the lie from its cache.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use skymux_proto::Network;
use tokio::time::Instant;
use tracing::debug;

use super::ports::{port_of, Ports};
use crate::config::is_plaintext_ws_url;

/// How long an address where something else answered is avoided.
const AVOID_FOR: Duration = Duration::from_secs(60);

/// One relay, and what is known about reaching it.
#[derive(Clone)]
pub(super) struct Relay {
    /// As configured, or as the configured relay named it.
    pub(super) name: Arc<str>,
    /// One for each network.
    addrs: [Arc<RelayAddrs>; 2],
    pub(super) ports: Arc<Ports>,
    /// Keeps where the relay was last reached, and its ports, for the next start.
    file: Option<Arc<Path>>,
}

impl Relay {
    pub(super) fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            addrs: Default::default(),
            ports: Arc::new(Ports::new(port_of(name))),
            file: None,
        }
    }

    /// Starts from what an earlier run kept in `file`, if that was the same relay.
    pub(super) fn saved_in(file: &Path, name: &str) -> Self {
        let mut relay = Self::new(name);
        let saved = std::fs::read_to_string(file).unwrap_or_default();
        let mut saved = saved.split_whitespace();
        if saved.next() == Some(name) {
            let last_good = saved.next().and_then(|addr| addr.parse().ok());
            relay.addrs[Network::Main as usize] = RelayAddrs::starting_from(last_good).into();
            relay.learn(saved.filter_map(|port| port.parse().ok()));
        }
        relay.file = Some(file.into());
        relay
    }

    /// The relay proved itself at `addr`.
    pub(super) fn reached(&self, network: Network, addr: SocketAddr) {
        if self.addrs(network).reached(addr) && network == Network::Main {
            self.save();
        }
    }

    /// The relay says that it can be reached on these ports too. Returns whether that is news.
    pub(super) fn learn_ports(&self, ports: impl IntoIterator<Item = u16>) -> bool {
        let is_news = self.learn(ports);
        if is_news {
            self.save();
        }
        is_news
    }

    /// Without TLS nothing proves who answers on another port. At the near end of a tunnel that
    /// would be some other program on this device, and it would get the token.
    fn learn(&self, ports: impl IntoIterator<Item = u16>) -> bool {
        !is_plaintext_ws_url(&self.name) && self.ports.learn(ports)
    }

    fn save(&self) {
        let (Some(file), Some(addr)) = (&self.file, self.addrs(Network::Main).last_good()) else {
            return;
        };
        let mut line = format!("{} {addr}", self.name);
        for port in self.ports.all() {
            line += &format!(" {port}");
        }
        let folder = file.parent().map_or(Ok(()), std::fs::create_dir_all);
        if let Err(error) = folder.and_then(|()| std::fs::write(file, line + "\n")) {
            debug!(%error, "could not save where the relay is");
        }
    }

    pub(super) fn addrs(&self, network: Network) -> &RelayAddrs {
        &self.addrs[network as usize]
    }
}

/// The relay's addresses on one network, remembered between dials.
#[derive(Default)]
pub(super) struct RelayAddrs {
    state: Mutex<State>,
    /// Held during a name lookup, so that carriers that start together share one.
    pub(super) lookup: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct State {
    /// Best first. Empty until looked up on this network.
    current: Vec<SocketAddr>,
    /// The relay proved itself at `current[0]`.
    proven: bool,
    /// Where the relay last proved itself, on any network.
    last_good: Option<SocketAddr>,
    avoid: Vec<(SocketAddr, Instant)>,
}

/// What to dial next.
pub(super) enum Candidates {
    /// These, best first. `proven` says that the relay was reached at the first one from here.
    Known {
        addrs: Vec<SocketAddr>,
        proven: bool,
    },
    /// Look the name up, and meanwhile try where the relay was before.
    LookUp { meanwhile: Option<SocketAddr> },
}

impl RelayAddrs {
    /// Starts from the address where an earlier run reached the relay.
    fn starting_from(last_good: Option<SocketAddr>) -> Self {
        Self {
            state: Mutex::new(State {
                last_good,
                ..State::default()
            }),
            ..Self::default()
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn candidates(&self) -> Candidates {
        let state = self.lock();
        if state.current.is_empty() {
            return Candidates::LookUp {
                meanwhile: state.last_good,
            };
        }
        Candidates::Known {
            addrs: state.current.clone(),
            proven: state.proven,
        }
    }

    /// The first address to use, for anything that needs one.
    pub(super) fn first(&self) -> Option<SocketAddr> {
        self.lock().current.first().copied()
    }

    /// Takes the answer of a name lookup and returns the addresses in it worth trying.
    pub(super) fn found(&self, addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
        let mut state = self.lock();
        state.avoid.retain(|(_, until)| *until > Instant::now());
        let avoid = |addr: &SocketAddr| state.avoid.iter().any(|(a, _)| a == addr);
        let (bad, good): (Vec<_>, Vec<_>) = addrs.into_iter().partition(avoid);
        // An address that failed is still better than none.
        let usable = if good.is_empty() && state.last_good.is_none() {
            bad
        } else {
            good
        };
        state.current.clone_from(&usable);
        state.proven = false;
        usable
    }

    /// The relay proved itself at `addr`. Returns whether it last did so elsewhere.
    fn reached(&self, addr: SocketAddr) -> bool {
        let mut state = self.lock();
        match state.current.iter().position(|a| *a == addr) {
            Some(pos) => state.current[..=pos].rotate_right(1),
            None => state.current.insert(0, addr),
        }
        state.proven = true;
        state.avoid.retain(|(a, _)| *a != addr);
        state.last_good.replace(addr) != Some(addr)
    }

    /// Where the relay last proved itself, on any network.
    fn last_good(&self) -> Option<SocketAddr> {
        self.lock().last_good
    }

    /// Something at `addr` accepted the connection, but it was not the relay.
    pub(super) fn was_someone_else(&self, addr: SocketAddr) {
        let mut state = self.lock();
        state.current.retain(|a| *a != addr);
        state.proven = false;
        if state.last_good == Some(addr) {
            state.last_good = None;
        }
        state.avoid.push((addr, Instant::now() + AVOID_FOR));
    }

    /// Look the name up again next time. The relay may have moved, or the device has.
    pub(super) fn forget(&self) {
        let mut state = self.lock();
        state.current.clear();
        state.proven = false;
        state.avoid.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn known(addrs: &RelayAddrs) -> Vec<SocketAddr> {
        match addrs.candidates() {
            Candidates::Known { addrs, .. } => addrs,
            Candidates::LookUp { .. } => Vec::new(),
        }
    }

    #[test]
    fn a_sign_in_page_does_not_replace_the_relay() {
        let (relay, page) = (addr("192.0.2.1:443"), addr("10.0.0.1:443"));
        let addrs = RelayAddrs::default();
        addrs.reached(relay);
        addrs.forget();
        assert_eq!(addrs.found(vec![page]), [page]);
        addrs.was_someone_else(page);
        let Candidates::LookUp { meanwhile } = addrs.candidates() else {
            panic!("must look the name up again");
        };
        assert_eq!(meanwhile, Some(relay));
        // The system still repeats the lie, so only the old address is left to try.
        assert!(addrs.found(vec![page]).is_empty());
        addrs.reached(relay);
        assert_eq!(known(&addrs), [relay]);
    }

    #[test]
    fn an_address_that_failed_is_tried_when_there_is_no_other() {
        let only = addr("192.0.2.1:443");
        let addrs = RelayAddrs::default();
        addrs.found(vec![only]);
        addrs.was_someone_else(only);
        assert_eq!(addrs.found(vec![only]), [only]);
    }

    #[test]
    fn what_was_saved_is_only_for_the_same_relay() {
        let file = std::env::temp_dir().join(format!("skymux-relay-{}", std::process::id()));
        let saved = |name: &str| {
            let relay = Relay::saved_in(&file, name);
            (relay.addrs(Network::Main).last_good(), relay.ports.all())
        };
        let at = addr("[2001:db8::1]:443");
        let relay = Relay::saved_in(&file, "a.example:443");
        relay.reached(Network::Main, at);
        relay.learn_ports([443, 8444]);
        assert_eq!(saved("a.example:443"), (Some(at), vec![443, 8444]));
        assert_eq!(saved("b.example:443"), (None, vec![443]));
        std::fs::write(&file, "a.example:443 nonsense more").unwrap();
        assert_eq!(saved("a.example:443"), (None, vec![443]));
        std::fs::write(&file, "ws://127.0.0.1:9000/mux 127.0.0.1:9000 9000 8443").unwrap();
        let at = addr("127.0.0.1:9000");
        assert_eq!(saved("ws://127.0.0.1:9000/mux"), (Some(at), vec![9000]));
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn a_relay_names_other_ports_only_over_tls() {
        let plain = Relay::new("ws://127.0.0.1:9000/mux");
        assert!(!plain.learn_ports([9000, 8443]));
        assert_eq!(plain.ports.all(), [9000]);
        let secure = Relay::new("wss://relay.example/mux");
        assert!(secure.learn_ports([443, 8443]));
        assert_eq!(secure.ports.all(), [443, 8443]);
    }
}
