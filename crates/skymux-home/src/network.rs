//! What this machine is connected to, read from the kernel.

use crate::control::{Count, Traffic};
use anyhow::{Context, Result};
use std::fs::read_to_string;

/// Bytes that the line adds to every packet, beyond the 14 that the card counts. Cable, fiber and
/// DSL add between 18 and 44; counting too many costs a little speed, too few lets the queue fill.
pub const LINE_FRAMING: u64 = 44;
const CARD_FRAMING: u64 = 14;

/// The interface that leads to the internet.
pub fn internet_interface() -> Result<String> {
    let routes = read_to_string("/proc/net/route").context("can't read the routes")?;
    default_route(&routes).context("this machine isn't connected to the internet")
}

fn default_route(routes: &str) -> Option<String> {
    routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<_> = line.split_whitespace().collect();
            let is_default = *f.get(1)? == "00000000" && *f.get(7)? == "00000000";
            is_default.then(|| Some((f.get(6)?.parse::<u32>().ok()?, f[0].to_string())))?
        })
        .min()
        .map(|(_, name)| name)
}

/// Whether other devices' traffic passes through here.
pub fn is_router() -> bool {
    read_to_string("/proc/sys/net/ipv4/ip_forward").is_ok_and(|v| v.trim() == "1")
}

pub fn exists(interface: &str) -> bool {
    std::path::Path::new("/sys/class/net")
        .join(interface)
        .exists()
}

/// The names of all network cards.
pub fn cards() -> Vec<String> {
    let Ok(cards) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    cards
        .filter_map(|card| card.ok()?.file_name().into_string().ok())
        .collect()
}

/// The number the kernel knows it by.
pub fn index(interface: &str) -> Result<i32> {
    read_to_string(format!("/sys/class/net/{interface}/ifindex"))
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .with_context(|| format!("{interface} is gone"))
}

/// Everything the card has carried, counted the way the line does.
pub fn traffic(interface: &str) -> Result<Traffic> {
    let read = |name: &str| -> Result<u64> {
        let path = format!("/sys/class/net/{interface}/statistics/{name}");
        read_to_string(&path)
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .with_context(|| format!("{interface} is gone"))
    };
    let count = |way: &str| -> Result<Count> {
        let packets = read(&format!("{way}_packets"))?;
        let bytes = read(&format!("{way}_bytes"))? + (LINE_FRAMING - CARD_FRAMING) * packets;
        Ok(Count { bytes, packets })
    };
    Ok(Traffic {
        down: count("rx")?,
        up: count("tx")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_preferred_way_out() {
        let routes =
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
            br-lan\t0001A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n\
            wwan0\t00000000\t0100000A\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
            wan\t00000000\t0101A8C0\t0003\t0\t0\t10\t00000000\t0\t0\t0\n";
        assert_eq!(default_route(routes).as_deref(), Some("wan"));
        assert_eq!(default_route("Iface\tDestination\n"), None);
    }
}
