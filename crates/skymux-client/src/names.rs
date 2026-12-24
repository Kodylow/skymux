//! Asks one name server directly over UDP, past every cache on this device.

use ring::rand::{SecureRandom, SystemRandom};
use skymux_net::lookup;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;

/// How long a public server may take before the system's answer is used instead.
const PUBLIC_WAIT: Duration = Duration::from_millis(1500);

/// The addresses of `host`, asked at the public server `server`. Names that only this network
/// knows, and names that server can't find, are looked up the way the system does it.
pub(crate) async fn look_up_fast(server: SocketAddr, host: &str) -> io::Result<Vec<IpAddr>> {
    if is_public_name(host) {
        if let Ok(Ok(Some(ip))) = tokio::time::timeout(PUBLIC_WAIT, ask(server, host)).await {
            return Ok(vec![ip.into()]);
        }
    }
    let mut found = Vec::new();
    for addr in lookup((host.to_string(), 0)).await? {
        if !found.contains(&addr.ip()) {
            found.push(addr.ip());
        }
    }
    Ok(found)
}

/// Whether to show `host` to a public server at all.
fn is_public_name(host: &str) -> bool {
    const LOCAL: [&str; 7] = [
        "local",
        "lan",
        "home",
        "internal",
        "localhost",
        "corp",
        "arpa",
    ];
    let host = host.trim_end_matches('.');
    host.rsplit_once('.')
        .is_some_and(|(_, last)| !LOCAL.iter().any(|l| last.eq_ignore_ascii_case(l)))
}

/// The first address in the server's answer, or `None` if it has none.
pub(crate) async fn ask(server: SocketAddr, name: &str) -> io::Result<Option<Ipv4Addr>> {
    let any = if server.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(any).await?;
    socket.connect(server).await?;
    let mut id = [0; 2];
    SystemRandom::new()
        .fill(&mut id)
        .map_err(|_| io::Error::other("no random numbers"))?;
    socket.send(&question(id, name)).await?;
    let mut buf = [0u8; 1500];
    loop {
        let n = socket.recv(&mut buf).await?;
        if let Some(answer) = read_answer(id, &buf[..n]) {
            return Ok(answer);
        }
    }
}

/// A question for the IPv4 addresses of `name`.
fn question(id: [u8; 2], name: &str) -> Vec<u8> {
    let mut packet = vec![id[0], id[1], 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        let label = &label.as_bytes()[..label.len().min(63)];
        packet.push(label.len() as u8);
        packet.extend(label);
    }
    packet.extend([0, 0, 1, 0, 1]);
    packet
}

/// `None` for packets that don't answer our question.
fn read_answer(id: [u8; 2], packet: &[u8]) -> Option<Option<Ipv4Addr>> {
    let head = packet.get(..12)?;
    let ours = head[..2] == id && head[2] & 0x80 != 0;
    ours.then(|| {
        if head[3] & 0x0f != 0 {
            return None;
        }
        first_address(packet)
    })
}

fn first_address(packet: &[u8]) -> Option<Ipv4Addr> {
    const ADDRESS: [u8; 4] = [0, 1, 0, 1];
    let mut at = after_name(packet, 12)? + 4;
    for _ in 0..u16::from_be_bytes([packet[6], packet[7]]) {
        at = after_name(packet, at)?;
        let record = packet.get(at..at + 10)?;
        let len = usize::from(u16::from_be_bytes([record[8], record[9]]));
        let data = packet.get(at + 10..at + 10 + len)?;
        if let (true, Ok(ip)) = (record[..4] == ADDRESS, <[u8; 4]>::try_from(data)) {
            return Some(ip.into());
        }
        at += 10 + len;
    }
    None
}

/// Where the name that starts at `at` ends.
fn after_name(packet: &[u8], mut at: usize) -> Option<usize> {
    loop {
        match *packet.get(at)? {
            0 => return Some(at + 1),
            // The rest of the name is a pointer to an earlier one.
            0xc0.. => return Some(at + 2),
            len => at += 1 + usize::from(len),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_this_network_stay_on_it() {
        for local in [
            "printer",
            "nas.local",
            "router.LAN",
            "wiki.corp.",
            "localhost",
        ] {
            assert!(!is_public_name(local), "{local}");
        }
        assert!(is_public_name("www.example.com"));
    }

    #[tokio::test]
    async fn a_name_the_public_server_lacks_is_looked_up_the_usual_way() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok((n, from)) = server.recv_from(&mut buf).await {
                // "No such name".
                buf[2] = 0x81;
                buf[3] = 0x83;
                let _ = server.send_to(&buf[..n], from).await;
            }
        });
        // Every system answers this one itself, though the public server doesn't know it.
        let found = look_up_fast(addr, "127.0.0.1").await.unwrap();
        assert_eq!(found, [IpAddr::from([127, 0, 0, 1])]);
    }

    #[test]
    fn only_a_real_answer_to_our_question_counts() {
        let asked = question([7, 9], "a.example");
        assert_eq!(&asked[12..], b"\x01a\x07example\0\0\x01\0\x01");
        assert_eq!(read_answer([7, 9], &asked), None);
        let mut reply = asked.clone();
        reply[2] = 0x81;
        assert_eq!(read_answer([7, 9], &reply), Some(None));
        // Two records: an alias, then an address, both naming the question by pointer.
        reply[7] = 2;
        reply.extend([0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 2, 0xc0, 12]);
        reply.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 9]);
        let address = Ipv4Addr::new(192, 0, 2, 9);
        assert_eq!(read_answer([7, 9], &reply), Some(Some(address)));
        assert_eq!(read_answer([7, 8], &reply), None);
        for cut in 12..reply.len() {
            assert_eq!(read_answer([7, 9], &reply[..cut]), Some(None), "{cut}");
        }
        reply[3] = 2;
        assert_eq!(read_answer([7, 9], &reply), Some(None));
        assert_eq!(read_answer([7, 9], &reply[..5]), None);
    }
}
