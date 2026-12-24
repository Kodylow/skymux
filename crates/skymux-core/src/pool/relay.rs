//! One relay, and what is known about reaching it.

use std::net::SocketAddr;
use std::path::PathBuf;

use skymux_proto::Network;
use tokio_tungstenite::tungstenite::http::Uri;
use tracing::debug;

use crate::config::{is_plaintext_ws_url, is_ws_url};

use super::addrs::RelayAddrs;
use super::ports::Ports;

pub(super) struct Relay {
    /// A `wss://` URL, or `host:port` for mutual TLS.
    pub(super) address: String,
    pub(super) ports: Ports,
    /// One for each network.
    addrs: [RelayAddrs; 2],
    /// Keeps where the relay was last reached, and its ports, for the next start.
    file: Option<PathBuf>,
}

impl Relay {
    pub(super) fn new(address: &str) -> Self {
        Self {
            address: address.to_string(),
            ports: Ports::new(port_of(address)),
            addrs: Default::default(),
            file: None,
        }
    }

    /// Starts from what an earlier run kept in `file`, if that was the same relay.
    pub(super) fn saved_in(file: PathBuf, address: &str) -> Self {
        let mut relay = Self::new(address);
        let saved = std::fs::read_to_string(&file).unwrap_or_default();
        let mut saved = saved.split_whitespace();
        if saved.next() == Some(address) {
            let last_good = saved.next().and_then(|addr| addr.parse().ok());
            relay.addrs = [RelayAddrs::starting_from(last_good), RelayAddrs::default()];
            relay
                .ports
                .learn(saved.filter_map(|port| port.parse().ok()));
        }
        relay.file = Some(file);
        relay
    }

    pub(super) fn addrs(&self, network: Network) -> &RelayAddrs {
        &self.addrs[network as usize]
    }

    /// The relay proved itself at `addr`.
    pub(super) fn reached(&self, network: Network, addr: SocketAddr) {
        if self.addrs(network).reached(addr) && network == Network::Main {
            self.save();
        }
    }

    /// The relay can be reached on these ports too. Returns whether that is news.
    pub(super) fn learn_ports(&self, ports: impl IntoIterator<Item = u16>) -> bool {
        let is_news = self.ports.learn(ports);
        if is_news {
            self.save();
        }
        is_news
    }

    fn save(&self) {
        let (Some(file), Some(addr)) = (&self.file, self.addrs(Network::Main).last_good()) else {
            return;
        };
        let mut line = format!("{} {addr}", self.address);
        for port in self.ports.all() {
            line += &format!(" {port}");
        }
        let folder = file.parent().map_or(Ok(()), std::fs::create_dir_all);
        if let Err(error) = folder.and_then(|()| std::fs::write(file, line + "\n")) {
            debug!(%error, "could not save where the relay is");
        }
    }
}

/// The port in a relay's address.
pub(super) fn port_of(relay: &str) -> u16 {
    if is_ws_url(relay) {
        let own = relay.parse::<Uri>().ok().and_then(|uri| uri.port_u16());
        return own.unwrap_or(if is_plaintext_ws_url(relay) { 80 } else { 443 });
    }
    let port = relay.rsplit_once(':').and_then(|(_, p)| p.parse().ok());
    port.unwrap_or(443)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_saved_is_only_for_the_same_relay() {
        let file = std::env::temp_dir().join(format!("skymux-relay-{}", std::process::id()));
        let saved = |address: &str| {
            let relay = Relay::saved_in(file.clone(), address);
            (relay.addrs(Network::Main).last_good(), relay.ports.all())
        };
        let addr = "[2001:db8::1]:443".parse().unwrap();
        let relay = Relay::saved_in(file.clone(), "a.example:443");
        relay.reached(Network::Main, addr);
        relay.learn_ports([443, 8444]);
        assert_eq!(saved("a.example:443"), (Some(addr), vec![443, 8444]));
        assert_eq!(saved("b.example:443"), (None, vec![443]));
        std::fs::write(&file, "a.example:443 nonsense more").unwrap();
        assert_eq!(saved("a.example:443"), (None, vec![443]));
        let _ = std::fs::remove_file(&file);
    }
}
