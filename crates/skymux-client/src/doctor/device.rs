//! What this device knows about its own connection.

use super::evidence::Counters;
use crate::radio_info::RadioInfo;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

type ReadCounters = Arc<dyn Fn() -> Option<Counters> + Send + Sync>;

/// The router, the name servers and the traffic counters. Phones pass in what the system tells the
/// app; [`Device::detect`] finds them on a computer.
#[derive(Clone)]
pub struct Device {
    pub router: Option<Ipv4Addr>,
    pub name_servers: Vec<IpAddr>,
    pub counters: ReadCounters,
    pub radio: RadioInfo,
}

impl Default for Device {
    fn default() -> Self {
        Self {
            router: None,
            name_servers: Vec::new(),
            counters: Arc::new(|| None),
            radio: RadioInfo::default(),
        }
    }
}

impl Device {
    pub fn detect() -> Self {
        let route = default_route();
        let interface = route.as_ref().map(|(name, _)| name.clone());
        Self {
            router: route.map(|(_, router)| router),
            name_servers: name_servers(),
            counters: Arc::new(move || read_counters(interface.as_deref()?)),
            radio: RadioInfo::read(),
        }
    }
}

fn name_servers() -> Vec<IpAddr> {
    // On systemd computers the first file names a local cache, and the second the real servers.
    let real = std::fs::read_to_string("/run/systemd/resolve/resolv.conf").unwrap_or_default();
    let usual = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let mut found = parse_name_servers(&real);
    if found.is_empty() {
        found = parse_name_servers(&usual);
    }
    found
}

fn parse_name_servers(text: &str) -> Vec<IpAddr> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("nameserver"))
        .filter_map(|rest| rest.trim().parse().ok())
        .collect()
}

/// The interface and router that traffic to the internet leaves through.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn default_route() -> Option<(String, Ipv4Addr)> {
    parse_routes(&std::fs::read_to_string("/proc/net/route").ok()?)
}

/// Reads `/proc/net/route`, where addresses are hexadecimal in this computer's byte order.
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn parse_routes(table: &str) -> Option<(String, Ipv4Addr)> {
    let routes = table.lines().skip(1).filter_map(|line| {
        let cells: Vec<_> = line.split_whitespace().collect();
        let router = u32::from_str_radix(cells.get(2)?, 16).ok()?;
        let metric: u32 = cells.get(6)?.parse().ok()?;
        let is_default = cells[1] == "00000000" && cells.get(7) == Some(&"00000000") && router != 0;
        is_default.then(|| {
            let router = Ipv4Addr::from(router.to_ne_bytes());
            (metric, cells[0].to_string(), router)
        })
    });
    let (_, name, router) = routes.min_by_key(|(metric, ..)| *metric)?;
    Some((name, router))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn read_counters(interface: &str) -> Option<Counters> {
    let table = std::fs::read_to_string("/proc/net/dev").ok()?;
    let row = table
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim() == interface)?
        .1;
    let cells: Vec<u64> = row
        .split_whitespace()
        .map_while(|cell| cell.parse().ok())
        .collect();
    Some(Counters {
        received: *cells.first()?,
        sent: *cells.get(8)?,
    })
}

#[cfg(target_os = "macos")]
fn default_route() -> Option<(String, Ipv4Addr)> {
    parse_mac_route(&run("/sbin/route", &["-n", "get", "default"])?)
}

#[cfg(any(target_os = "macos", test))]
fn parse_mac_route(text: &str) -> Option<(String, Ipv4Addr)> {
    let value = |key: &str| {
        text.lines()
            .filter_map(|line| line.trim().split_once(": "))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.trim())
    };
    Some((
        value("interface")?.to_string(),
        value("gateway")?.parse().ok()?,
    ))
}

#[cfg(target_os = "macos")]
fn read_counters(interface: &str) -> Option<Counters> {
    parse_mac_counters(&run("/usr/sbin/netstat", &["-ibn", "-I", interface])?)
}

/// Reads `netstat -ib`. The Address column can be empty, so count from the right.
#[cfg(any(target_os = "macos", test))]
fn parse_mac_counters(text: &str) -> Option<Counters> {
    let mut lines = text.lines();
    let titles: Vec<_> = lines.next()?.split_whitespace().rev().collect();
    let cells: Vec<_> = lines.next()?.split_whitespace().rev().collect();
    let value = |title: &str| {
        let column = titles.iter().position(|t| *t == title)?;
        cells.get(column)?.parse().ok()
    };
    Some(Counters {
        received: value("Ibytes")?,
        sent: value("Obytes")?,
    })
}

#[cfg(target_os = "macos")]
fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    String::from_utf8(out.stdout).ok()
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn default_route() -> Option<(String, Ipv4Addr)> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn read_counters(_: &str) -> Option<Counters> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_route_with_the_lowest_metric_wins() {
        let table =
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
            eth0\t00000000\t0100000A\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
            wlan0\t00000000\t0107A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
            wlan0\t0007A8C0\t00000000\t0001\t0\t0\t50\t00FFFFFF\t0\t0\t0\n";
        let expected = ("wlan0".to_string(), Ipv4Addr::new(192, 168, 7, 1));
        if cfg!(target_endian = "little") {
            assert_eq!(parse_routes(table), Some(expected));
        }
        assert_eq!(parse_routes(""), None);
    }

    #[test]
    fn mac_tools_are_read_by_their_titles() {
        let route = "   route to: default\ndestination: default\n    gateway: 192.168.7.1\n  interface: en0\n";
        assert_eq!(
            parse_mac_route(route),
            Some(("en0".to_string(), Ipv4Addr::new(192, 168, 7, 1)))
        );
        let table = "Name  Mtu   Network       Address            Ipkts Ierrs     Ibytes    Opkts Oerrs     Obytes  Coll\n\
            en0   1500  <Link#6>    a1:b2:c3:d4:e5:f6   100     0     9000    80     0     4000     0\n";
        assert_eq!(
            parse_mac_counters(table),
            Some(Counters {
                received: 9000,
                sent: 4000
            })
        );
    }

    #[test]
    fn name_servers_come_from_the_usual_file() {
        let text = "# comment\nnameserver 192.168.7.1\nsearch lan\nnameserver 2001:db8::1\n";
        assert_eq!(
            parse_name_servers(text),
            [
                "192.168.7.1".parse::<IpAddr>().unwrap(),
                "2001:db8::1".parse().unwrap()
            ]
        );
    }
}
