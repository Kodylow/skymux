//! Where the relay is: what the name lookup says, and where it was last reached.
//!
//! On Wi-Fi with a sign-in page the lookup can lie. Every name then leads to that page, which
//! accepts connections but cannot prove that it is the relay. So an address counts as the relay's
//! only once the relay has proven itself there, and one that failed to do so is avoided for a while,
//! because the system may repeat the lie from its cache.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use skymux_proto::Network;
use tokio::time::Instant;
use tracing::debug;

/// How long an address where something else answered is avoided.
const AVOID_FOR: Duration = Duration::from_secs(60);

/// One relay, and what is known about reaching it.
#[derive(Clone)]
pub(super) struct Relay {
    /// As configured, or as the configured relay named it.
    pub(super) name: Arc<str>,
    /// One for each network.
    addrs: [Arc<RelayAddrs>; 2],
}

impl Relay {
    pub(super) fn new(name: &str, main: RelayAddrs) -> Self {
        Self {
            name: name.into(),
            addrs: [main.into(), Arc::default()],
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
    /// Keeps `last_good` for the next start: the file, and the relay it is for.
    file: Option<(PathBuf, String)>,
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
    /// Starts from the address that an earlier run saved in `file` for the relay called `name`.
    pub(super) fn saved_in(file: PathBuf, name: String) -> Self {
        let saved = std::fs::read_to_string(&file).unwrap_or_default();
        let last_good = saved
            .split_once(' ')
            .filter(|(relay, _)| *relay == name)
            .and_then(|(_, addr)| addr.trim().parse().ok());
        Self {
            state: Mutex::new(State {
                last_good,
                ..State::default()
            }),
            file: Some((file, name)),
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

    /// The relay proved itself at `addr`.
    pub(super) fn reached(&self, addr: SocketAddr) {
        let mut state = self.lock();
        match state.current.iter().position(|a| *a == addr) {
            Some(pos) => state.current[..=pos].rotate_right(1),
            None => state.current.insert(0, addr),
        }
        state.proven = true;
        state.avoid.retain(|(a, _)| *a != addr);
        if state.last_good.replace(addr) == Some(addr) {
            return;
        }
        drop(state);
        if let Some((file, name)) = &self.file {
            let folder = file.parent().map_or(Ok(()), std::fs::create_dir_all);
            if let Err(error) =
                folder.and_then(|()| std::fs::write(file, format!("{name} {addr}\n")))
            {
                debug!(%error, "could not save the relay's address");
            }
        }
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
    fn the_saved_address_is_only_for_the_same_relay() {
        let file = std::env::temp_dir().join(format!("skymux-relay-addr-{}", std::process::id()));
        let relay = addr("[2001:db8::1]:443");
        let last_good = |name: &str| {
            let addrs = RelayAddrs::saved_in(file.clone(), name.to_string());
            let good = addrs.lock().last_good;
            good
        };
        RelayAddrs::saved_in(file.clone(), "a.example:443".to_string()).reached(relay);
        assert_eq!(last_good("a.example:443"), Some(relay));
        assert_eq!(last_good("b.example:443"), None);
        std::fs::write(&file, "a.example:443 nonsense").unwrap();
        assert_eq!(last_good("a.example:443"), None);
        let _ = std::fs::remove_file(&file);
    }
}
