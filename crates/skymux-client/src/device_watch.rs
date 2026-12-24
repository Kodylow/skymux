//! Notices by itself that this computer changed network or woke from sleep. Phones are told by the
//! system instead.

use skymux_core::DeviceEvent;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::{Duration, SystemTime};

const INTERVAL: Duration = Duration::from_secs(1);
/// A pause this long between two looks means that the computer slept, or was too busy for anything.
const SLEPT: Duration = Duration::from_secs(5);

/// Addresses on the internet. Nothing is ever sent to them.
const OUTSIDE: [SocketAddr; 2] = [
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53),
    SocketAddr::new(
        IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
        53,
    ),
];

/// Where this computer is on the network: the address it uses for the internet over IPv4, and the
/// network part of the one over IPv6, whose rest changes daily.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Place {
    v4: Option<Ipv4Addr>,
    v6: Option<[u16; 4]>,
}

impl Place {
    fn now() -> Self {
        let [v4, v6] = OUTSIDE.map(source_address);
        Self {
            v4: match v4 {
                Some(IpAddr::V4(ip)) => Some(ip),
                _ => None,
            },
            v6: match v6 {
                Some(IpAddr::V6(ip)) => ip.segments().first_chunk().copied(),
                _ => None,
            },
        }
    }

    fn is_nowhere(self) -> bool {
        self == Self::default()
    }

    /// Whether this is another network than `before`. One kind of address often arrives seconds
    /// after the other, which is no move.
    fn has_moved_from(self, before: Self) -> bool {
        let v4_moved = self.v4.zip(before.v4).map(|(now, then)| now != then);
        let v6_moved = self.v6.zip(before.v6).map(|(now, then)| now != then);
        match (v4_moved, v6_moved) {
            (None, None) => true,
            (v4, v6) => v4 == Some(true) || v6 == Some(true),
        }
    }
}

/// The address this computer would send from to reach `to`.
fn source_address(to: SocketAddr) -> Option<IpAddr> {
    let any: IpAddr = if to.is_ipv4() {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    let socket = UdpSocket::bind((any, 0)).ok()?;
    // For UDP this only picks a route. No packet leaves.
    socket.connect(to).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// Turns what the computer looks like, once a second, into events.
#[derive(Default)]
struct Watch {
    /// The last place that was somewhere.
    last: Option<Place>,
    is_offline: bool,
}

impl Watch {
    fn look(&mut self, place: Place, since_last_look: Duration) -> Option<DeviceEvent> {
        if place.is_nowhere() {
            // The computer may still reach a relay on its own network, so don't pause anything.
            self.is_offline = true;
            return None;
        }
        let came_back = std::mem::take(&mut self.is_offline);
        let before = self.last.replace(place);
        match before {
            Some(before) if place.has_moved_from(before) => Some(DeviceEvent::NetworkChanged),
            _ if came_back || since_last_look >= SLEPT => Some(DeviceEvent::Woke),
            _ => None,
        }
    }
}

/// Waits for the next change.
pub(crate) struct DeviceWatch {
    watch: Watch,
    looked_at: SystemTime,
}

impl DeviceWatch {
    pub(crate) fn new() -> Self {
        let mut watch = Watch::default();
        watch.look(Place::now(), Duration::ZERO);
        Self {
            watch,
            looked_at: SystemTime::now(),
        }
    }

    pub(crate) async fn next(&mut self) -> DeviceEvent {
        loop {
            tokio::time::sleep(INTERVAL).await;
            // Timers stop while the computer sleeps, but the time of day goes on.
            let now = SystemTime::now();
            let since = now.duration_since(self.looked_at).unwrap_or_default();
            self.looked_at = now;
            if let Some(event) = self.watch.look(Place::now(), since) {
                return event;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: Place = Place {
        v4: Some(Ipv4Addr::new(192, 168, 1, 5)),
        v6: None,
    };
    const PLANE: Place = Place {
        v4: Some(Ipv4Addr::new(172, 19, 0, 7)),
        v6: None,
    };

    fn events(looks: &[(Place, u64)]) -> Vec<Option<DeviceEvent>> {
        let mut watch = Watch::default();
        looks
            .iter()
            .map(|(place, secs)| watch.look(*place, Duration::from_secs(*secs)))
            .collect()
    }

    #[test]
    fn moving_is_told_apart_from_waking_and_from_late_addresses() {
        use DeviceEvent::{NetworkChanged, Woke};
        let nowhere = Place::default();
        assert_eq!(
            events(&[(HOME, 1), (HOME, 1), (nowhere, 1), (HOME, 1), (HOME, 600)]),
            [None, None, None, Some(Woke), Some(Woke)]
        );
        assert_eq!(
            events(&[(HOME, 1), (nowhere, 1), (PLANE, 1), (PLANE, 1)]),
            [None, None, Some(NetworkChanged), None]
        );
        let both = Place {
            v6: Some([0x2001, 0xdb8, 0, 1]),
            ..HOME
        };
        let elsewhere = Place {
            v6: Some([0x2001, 0xdb8, 0, 2]),
            ..HOME
        };
        assert_eq!(
            events(&[(HOME, 1), (both, 1), (HOME, 1), (both, 1), (elsewhere, 1)]),
            [None, None, None, None, Some(NetworkChanged)]
        );
    }
}
