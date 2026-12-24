//! One relay, and what is known about reaching it from here.

use std::path::PathBuf;

use skymux_proto::Network;

use super::addrs::RelayAddrs;
use super::connect::port_of;
use super::ports::Ports;

pub(super) struct Relay {
    /// A `wss://` URL, or `host:port` for mutual TLS.
    pub(super) address: String,
    pub(super) ports: Ports,
    /// One for each network.
    addrs: [RelayAddrs; 2],
}

impl Relay {
    pub(super) fn new(address: &str) -> Self {
        Self {
            address: address.to_string(),
            ports: Ports::new(port_of(address)),
            addrs: Default::default(),
        }
    }

    /// The relay's IP address is kept in `file` for the next start.
    pub(super) fn saved_in(file: PathBuf, address: &str) -> Self {
        let main = RelayAddrs::saved_in(file, address.to_string());
        Self {
            addrs: [main, RelayAddrs::default()],
            ..Self::new(address)
        }
    }

    pub(super) fn addrs(&self, network: Network) -> &RelayAddrs {
        &self.addrs[network as usize]
    }
}
