//! The kernel's CAKE queue on both directions of the line, set up through `tc`.
//!
//! CAKE takes turns between devices and then between each device's connections, so one device's
//! backup or game download can't make the others wait.

use crate::control::Limits;
use crate::network::{index, LINE_FRAMING};
use crate::rate::Kernel;
use anyhow::{bail, Context, Result};
use std::process::Command;

/// Arriving packets can't be queued where they arrive. The kernel hands them to this interface.
const ARRIVALS: &str = "skymux-in";
/// Smaller changes aren't worth making.
const SMALLEST_CHANGE: f64 = 0.01;

/// Puts everything back when dropped.
pub struct Shaper {
    interface: String,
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
        remove(interface);
        let mut shaper = Self {
            interface: interface.to_string(),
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
            "qdisc", "add", "dev", interface, "handle", "ffff:", "ingress",
        ])?;
        tc(&[
            "filter", "add", "dev", interface, "parent", "ffff:", "protocol", "all", "matchall",
            "action", "mirred", "egress", "redirect", "dev", ARRIVALS,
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
        remove(&self.interface);
    }
}

/// Marks our own queue, so that one left behind by a crash can be told from someone else's.
const HANDLE: &str = "5359:";
const HANDLE_NUMBER: u32 = 0x5359_0000;

fn someone_elses(qdiscs: &str) -> Option<&str> {
    qdiscs.lines().find_map(|line| {
        let mut words = line.split(' ').skip(1);
        let (kind, handle) = (words.next()?, words.next()?);
        let limits = ["cake", "htb", "tbf", "hfsc"].contains(&kind);
        (limits && handle != HANDLE).then_some(kind)
    })
}

/// Removes our queues from `interface`, if they are there.
pub fn remove(interface: &str) {
    let ours = tc(&["qdisc", "show", "dev", interface]).is_ok_and(|q| q.contains(HANDLE));
    if ours {
        let _ = tc(&["qdisc", "del", "dev", interface, "root"]);
        let _ = tc(&["qdisc", "del", "dev", interface, "ingress"]);
    }
    let _ = run("ip", &["link", "del", "dev", ARRIVALS]);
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
}
