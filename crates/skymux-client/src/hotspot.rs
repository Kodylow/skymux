//! Recognizes a phone's hotspot.

use std::net::{IpAddr, UdpSocket};

/// Whether this device reaches the internet through an iPhone that shares its mobile data. iPhones
/// always use this range, and hardly anything else does.
pub(crate) fn is_on_iphone_hotspot() -> bool {
    // Connecting a UDP socket looks up the route without sending anything.
    let own_address = UdpSocket::bind("0.0.0.0:0").and_then(|socket| {
        socket.connect("1.1.1.1:80")?;
        socket.local_addr()
    });
    own_address
        .is_ok_and(|own| matches!(own.ip(), IpAddr::V4(ip) if is_from_an_iphone(ip.octets())))
}

fn is_from_an_iphone(ip: [u8; 4]) -> bool {
    matches!(ip, [172, 20, 10, 0..=15])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_range_of_iphones_counts() {
        assert!(is_from_an_iphone([172, 20, 10, 2]));
        assert!(!is_from_an_iphone([172, 20, 10, 16]));
        assert!(!is_from_an_iphone([192, 168, 1, 2]));
    }
}
