//! The kernel's CAKE queue on both directions of the line, set up through `tc`.
//!
//! CAKE takes turns between devices and then between each device's connections, so one device's
//! backup or game download can't make the others wait.

use crate::control::Limits;
use crate::network::{self, index, LINE_FRAMING};
use crate::rate::Kernel;
use anyhow::{bail, Context, Result};
use std::process::Command;

/// Arriving packets can't be queued where they arrive. The kernel hands them to this interface.
const ARRIVALS: &str = "skymux-in";
/// Smaller changes aren't worth making.
const SMALLEST_CHANGE: f64 = 0.01;

/// Puts everything back when dropped.
pub struct Shaper {
    kernel: Kernel,
    /// The kernel's numbers for the interfaces that queue uploads and downloads.
    departures: i32,
    arrivals: i32,
    applied: Limits,
}

impl Shaper {
    /// Takes over the queues of `interface`, without a limit until one is set.
    pub fn install(interface: &str) -> Result<Self> {
        let existing = tc(&["qdisc", "show", "dev", interface])?;
        if let Some(other) = someone_elses(&existing) {
            bail!(
                "{interface} already has a speed limit ({other}). Turn off SQM or QoS on this \
                 machine first, because two limits fight each other"
            );
        }
        remove();
        if has_arriving(&tc(&["qdisc", "show", "dev", interface])?) {
            bail!(
                "another program already filters what arrives on {interface} (see `tc filter show \
                 dev {interface} ingress`), and SkyMux Home can't work beside it"
            );
        }
        let mut shaper = Self {
            kernel: Kernel::open()?,
            departures: index(interface)?,
            arrivals: 0,
            applied: Limits::default(),
        };
        run("ip", &["link", "add", "name", ARRIVALS, "type", "ifb"])
            .context("this machine's kernel can't queue downloads (ifb is missing)")?;
        shaper.arrivals = index(ARRIVALS)?;
        run("ip", &["link", "set", "dev", ARRIVALS, "up"])?;
        for (dev, sharing) in [
            (interface, "dual-srchost ack-filter"),
            (ARRIVALS, "dual-dsthost ingress"),
        ] {
            let mut args = vec!["qdisc", "replace", "dev", dev, "root", "handle", HANDLE];
            args.extend(["cake", "unlimited", "besteffort", "nat"]);
            args.extend(sharing.split(' '));
            let framing = LINE_FRAMING.to_string();
            args.extend(["overhead", &framing, "mpu", "84"]);
            tc(&args).context("this machine has no CAKE queue (sch_cake)")?;
        }
        tc(&[
            "qdisc", "add", "dev", interface, "handle", ARRIVING, "ingress",
        ])?;
        tc(&[
            "filter", "add", "dev", interface, "parent", ARRIVING, "protocol", "all", "pref",
            PREFERENCE, "matchall", "action", "mirred", "egress", "redirect", "dev", ARRIVALS,
        ])?;
        Ok(shaper)
    }

    pub fn apply(&mut self, limits: Limits) -> Result<()> {
        let was = &mut self.applied;
        for (index, old, new) in [
            (self.departures, &mut was.up, limits.up),
            (self.arrivals, &mut was.down, limits.down),
        ] {
            let Some(rate) = new else { continue };
            if old.is_none_or(|old| (rate / old - 1.0).abs() >= SMALLEST_CHANGE) {
                self.kernel.set_rate(index, HANDLE_NUMBER, rate as u64)?;
                *old = new;
            }
        }
        Ok(())
    }
}

impl Drop for Shaper {
    fn drop(&mut self) {
        remove();
    }
}

/// Marks our own queue, so that one left behind by a crash can be told from someone else's.
const HANDLE: &str = "5359:";
const HANDLE_NUMBER: u32 = 0x5359_0000;
/// The same for our filter, among the filters for arriving packets.
const PREFERENCE: &str = "5359";
const ARRIVING: &str = "ffff:";

fn someone_elses(qdiscs: &str) -> Option<&str> {
    qdiscs.lines().find_map(|line| {
        let mut words = line.split(' ').skip(1);
        let (kind, handle) = (words.next()?, words.next()?);
        let limits = ["cake", "htb", "tbf", "hfsc"].contains(&kind);
        (limits && handle != HANDLE).then_some(kind)
    })
}

/// Removes what this program added to any card, and nothing else.
pub fn remove() {
    for card in network::cards() {
        remove_from(&card);
    }
    let _ = run("ip", &["link", "del", "dev", ARRIVALS]);
}

fn remove_from(interface: &str) {
    let Ok(queues) = tc(&["qdisc", "show", "dev", interface]) else {
        return;
    };
    let ours = queues.contains(&format!("cake {HANDLE}"));
    let redirect = ["dev", interface, "parent", ARRIVING, "pref", PREFERENCE];
    let redirects = has_arriving(&queues)
        && tc(&["filter", "show", "dev", interface, "parent", ARRIVING])
            .is_ok_and(|f| f.contains(&format!("pref {PREFERENCE} ")));
    if redirects {
        let _ = tc(&[&["filter", "del"][..], &redirect].concat());
    }
    if ours {
        let _ = tc(&["qdisc", "del", "dev", interface, "root"]);
    }
    // Someone else may have added filters of their own, which can be a firewall.
    let empty = || {
        tc(&["filter", "show", "dev", interface, "parent", ARRIVING])
            .is_ok_and(|f| f.trim().is_empty())
    };
    if (ours || redirects) && empty() {
        let _ = tc(&["qdisc", "del", "dev", interface, "ingress"]);
    }
}

/// Whether the card already hands arriving packets to filters.
fn has_arriving(queues: &str) -> bool {
    queues.lines().any(|line| {
        let kind = line.split(' ').nth(1);
        matches!(kind, Some("ingress" | "clsact"))
    })
}

fn tc(args: &[&str]) -> Result<String> {
    run("tc", args)
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("can't run `{program}`"))?;
    if !out.status.success() {
        let error = String::from_utf8_lossy(&out.stderr);
        bail!("{program}: {}", error.lines().next().unwrap_or("failed"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_other_speed_limits_alone() {
        let sqm = "qdisc cake 8001: root refcnt 2 bandwidth 90Mbit besteffort\n";
        assert_eq!(someone_elses(sqm), Some("cake"));
        assert_eq!(someone_elses("qdisc fq_codel 0: root refcnt 2\n"), None);
        assert_eq!(someone_elses("qdisc cake 5359: root unlimited\n"), None);
        assert_eq!(someone_elses(""), None);
    }

    #[test]
    fn notices_filters_for_arriving_packets() {
        let root = "qdisc fq_codel 0: root refcnt 2\n";
        assert!(!has_arriving(root));
        for kind in ["ingress", "clsact"] {
            let both = format!("{root}qdisc {kind} ffff: parent ffff:fff1 ---------------- \n");
            assert!(has_arriving(&both), "{kind}");
        }
        // CAKE prints this word as one of its options.
        assert!(!has_arriving("qdisc cake 1: root dual-dsthost ingress\n"));
    }
}
