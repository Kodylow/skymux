//! Asks one name server directly over UDP, past every cache on this device.

use ring::rand::{SecureRandom, SystemRandom};
use skymux_net::lookup;
use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tokio::net::UdpSocket;

/// How long a public server may take before the system's answer is used instead.
const PUBLIC_WAIT: Duration = Duration::from_millis(1500);

/// The addresses of `host` as this device looks them up: with its hosts file, and at the name
/// server of the network it is on.
pub(crate) async fn look_up_here(host: &str) -> io::Result<Vec<IpAddr>> {
    let mut found = Vec::new();
    for addr in lookup((host.to_string(), 0)).await? {
        if !found.contains(&addr.ip()) {
            found.push(addr.ip());
        }
    }
    Ok(found)
}

/// Looks names up at a public server, except those that only this device or network knows.
pub(crate) struct FastNames {
    server: SocketAddr,
    hosts: HostsFile,
}

impl FastNames {
    pub(crate) fn new(server: SocketAddr) -> Self {
        Self {
            server,
            hosts: HostsFile::new(hosts_path()),
        }
    }

    pub(crate) async fn look_up(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        if is_public_name(host) && !self.hosts.has(host) {
            let answer = tokio::time::timeout(PUBLIC_WAIT, ask(self.server, host));
            if let Ok(Ok(Some(ip))) = answer.await {
                return Ok(vec![ip.into()]);
            }
        }
        look_up_here(host).await
    }
}

fn hosts_path() -> PathBuf {
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        PathBuf::from(root).join("System32\\drivers\\etc\\hosts")
    } else {
        "/etc/hosts".into()
    }
}

/// The names in this device's hosts file, read again when the file changes.
struct HostsFile {
    path: PathBuf,
    read: Mutex<(Option<SystemTime>, HashSet<String>)>,
}

impl HostsFile {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            read: Mutex::default(),
        }
    }

    fn has(&self, host: &str) -> bool {
        let changed = std::fs::metadata(&self.path)
            .and_then(|m| m.modified())
            .ok();
        // The names are replaced in one step, so a poisoned lock is still usable.
        let mut read = self.read.lock().unwrap_or_else(|e| e.into_inner());
        if read.0 != changed {
            let text = std::fs::read(&self.path).unwrap_or_default();
            *read = (changed, names_in(&String::from_utf8_lossy(&text)));
        }
        read.1
            .contains(&host.trim_end_matches('.').to_ascii_lowercase())
    }
}

fn names_in(hosts: &str) -> HashSet<String> {
    hosts
        .lines()
        .filter_map(|line| line.split('#').next())
        .flat_map(|line| line.split_whitespace().skip(1))
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Whether a public server may be asked about `host` at all. Routers answer to some names
/// themselves, and a stranger could own the same name on the internet.
pub(crate) fn is_public_name(host: &str) -> bool {
    const LOCAL_ENDINGS: [&str; 15] = [
        "arpa",
        "box",
        "corp",
        "cpe",
        "cube",
        "home",
        "internal",
        "intranet",
        "ip",
        "lan",
        "local",
        "localdomain",
        "localhost",
        "private",
        "router",
    ];
    const ROUTERS: [&str; 18] = [
        "asusrouter.com",
        "mabbox.bytel.fr",
        "mafreebox.freebox.fr",
        "miwifi.com",
        "my.meraki.com",
        "mywifiext.net",
        "orbilogin.com",
        "orbilogin.net",
        "repeater.asus.com",
        "router.asus.com",
        "routerlogin.com",
        "routerlogin.net",
        "setup.meraki.com",
        "tendawifi.com",
        "tplinklogin.net",
        "tplinkmodem.net",
        "tplinkrepeater.net",
        "tplinkwifi.net",
    ];
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let is_router = ROUTERS.iter().any(|router| {
        host.strip_suffix(router)
            .is_some_and(|before| before.is_empty() || before.ends_with('.'))
    });
    !is_router
        && host
            .rsplit_once('.')
            .is_some_and(|(_, last)| !LOCAL_ENDINGS.contains(&last))
}

/// The first address in the server's answer, or `None` if it has none.
pub(crate) async fn ask(server: SocketAddr, name: &str) -> io::Result<Option<Ipv4Addr>> {
    let mut id = [0; 2];
    SystemRandom::new()
        .fill(&mut id)
        .map_err(|_| io::Error::other("no random numbers"))?;
    let question = question(id, name)?;
    let any = if server.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(any).await?;
    socket.connect(server).await?;
    socket.send(&question).await?;
    let mut buf = [0u8; 1500];
    loop {
        let n = socket.recv(&mut buf).await?;
        if let Some(answer) = read_answer(&question, &buf[..n]) {
            return Ok(answer);
        }
    }
}

/// A question for the IPv4 addresses of `name`.
fn question(id: [u8; 2], name: &str) -> io::Result<Vec<u8>> {
    const LONGEST_NAME: usize = 253;
    let name = name.trim_end_matches('.');
    let mut packet = vec![id[0], id[1], 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 || name.len() > LONGEST_NAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a valid name",
            ));
        }
        packet.push(label.len() as u8);
        packet.extend(label.as_bytes());
    }
    packet.extend([0, 0, 1, 0, 1]);
    Ok(packet)
}

/// `None` for packets that don't answer `question`.
fn read_answer(question: &[u8], packet: &[u8]) -> Option<Option<Ipv4Addr>> {
    let head = packet.get(..12)?;
    let asked = packet.get(12..question.len())?;
    let ours = head[..2] == question[..2]
        && head[2] & 0x80 != 0
        && asked.eq_ignore_ascii_case(&question[12..]);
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
            "fritz.box",
            "www.routerlogin.net",
            "TPLinkWiFi.net.",
        ] {
            assert!(!is_public_name(local), "{local}");
        }
        for public in ["www.example.com", "myrouterlogin.net", "box.com"] {
            assert!(is_public_name(public), "{public}");
        }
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
        let found = FastNames::new(addr).look_up("127.0.0.1").await.unwrap();
        assert_eq!(found, [IpAddr::from([127, 0, 0, 1])]);
    }

    #[test]
    fn names_in_the_hosts_file_are_noticed_and_kept_up_to_date() {
        let names =
            names_in("# 1.1.1.1 old.example\n0.0.0.0 Blocked.example www.b.example # x\n\n::1");
        assert_eq!(
            names,
            HashSet::from(["blocked.example".into(), "www.b.example".into()])
        );
        let file = format!("skymux-hosts-{}", std::process::id());
        let hosts = HostsFile::new(std::env::temp_dir().join(file));
        let _ = std::fs::remove_file(&hosts.path);
        assert!(!hosts.has("nas.example"));
        std::fs::write(&hosts.path, "192.168.1.5 nas.example").unwrap();
        assert!(hosts.has("NAS.example.") && !hosts.has("example"));
        std::fs::remove_file(&hosts.path).unwrap();
    }

    #[test]
    fn only_a_real_answer_to_our_question_counts() {
        let asked = question([7, 9], "a.example.").unwrap();
        assert_eq!(&asked[12..], b"\x01a\x07example\0\0\x01\0\x01");
        assert_eq!(read_answer(&asked, &asked), None);
        let mut reply = asked.clone();
        reply[2] = 0x81;
        assert_eq!(read_answer(&asked, &reply), Some(None));
        // Two records: an alias, then an address, both naming the question by pointer.
        reply[7] = 2;
        reply.extend([0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 2, 0xc0, 12]);
        reply.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 9]);
        let address = Ipv4Addr::new(192, 0, 2, 9);
        assert_eq!(read_answer(&asked, &reply), Some(Some(address)));
        for other in [([7, 8], "a.example"), ([7, 9], "b.example")] {
            let other = question(other.0, other.1).unwrap();
            assert_eq!(read_answer(&other, &reply), None);
        }
        for cut in asked.len()..reply.len() {
            assert_eq!(read_answer(&asked, &reply[..cut]), Some(None), "{cut}");
        }
        reply[3] = 2;
        assert_eq!(read_answer(&asked, &reply), Some(None));
        assert_eq!(read_answer(&asked, &reply[..5]), None);
    }

    #[test]
    fn a_name_that_does_not_fit_is_refused_instead_of_cut() {
        for name in ["", "a..example", &"a".repeat(64), &"a.".repeat(130)] {
            assert!(question([0, 0], name).is_err(), "{name}");
        }
    }
}
