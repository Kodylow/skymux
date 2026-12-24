//! Turning it on for good, and off again.

use crate::args::Options;
use crate::state::State;
use crate::{network, shaper};
use anyhow::{bail, Context, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// How this system starts programs.
#[derive(Debug, Clone, Copy, PartialEq)]
enum System {
    OpenWrt,
    Systemd,
}

impl System {
    fn find() -> Result<Self> {
        if Path::new("/etc/openwrt_release").exists() {
            Ok(Self::OpenWrt)
        } else if Path::new("/run/systemd/system").exists() {
            Ok(Self::Systemd)
        } else {
            bail!(
                "this system has neither OpenWrt's service manager nor systemd. Start \
                 `skymux-home run` with whatever starts programs here"
            )
        }
    }

    fn program(self) -> &'static str {
        match self {
            Self::OpenWrt => "/usr/sbin/skymux-home",
            Self::Systemd => "/usr/local/sbin/skymux-home",
        }
    }

    fn file(self) -> &'static str {
        match self {
            Self::OpenWrt => "/etc/init.d/skymux-home",
            Self::Systemd => "/etc/systemd/system/skymux-home.service",
        }
    }

    fn definition(self, options: &Options) -> String {
        let command = format!("{} run {}", self.program(), options.to_args());
        match self {
            Self::OpenWrt => format!(
                "#!/bin/sh /etc/rc.common\n\
                 START=99\n\
                 STOP=10\n\
                 USE_PROCD=1\n\
                 start_service() {{\n\
                 \tprocd_open_instance\n\
                 \tprocd_set_param command {command}\n\
                 \tprocd_set_param respawn 3600 10 0\n\
                 \tprocd_set_param stderr 1\n\
                 \tprocd_close_instance\n\
                 }}\n"
            ),
            Self::Systemd => format!(
                "[Unit]\n\
                 Description=SkyMux Home: keeps the internet quick for every device\n\
                 Wants=network-online.target\n\
                 After=network-online.target\n\
                 StartLimitIntervalSec=0\n\
                 \n\
                 [Service]\n\
                 ExecStart={command}\n\
                 Restart=always\n\
                 RestartSec=10\n\
                 CapabilityBoundingSet=CAP_NET_ADMIN CAP_NET_RAW\n\
                 NoNewPrivileges=yes\n\
                 ProtectSystem=strict\n\
                 ReadWritePaths=/run\n\
                 ProtectHome=yes\n\
                 RestrictAddressFamilies=AF_INET AF_NETLINK AF_UNIX\n\
                 \n\
                 [Install]\n\
                 WantedBy=multi-user.target\n"
            ),
        }
    }

    fn start(self) -> Result<()> {
        match self {
            Self::OpenWrt => {
                command(self.file(), &["enable"])?;
                command(self.file(), &["restart"])
            }
            Self::Systemd => {
                command("systemctl", &["daemon-reload"])?;
                command("systemctl", &["enable", "--quiet", "skymux-home"])?;
                command("systemctl", &["restart", "skymux-home"])
            }
        }
    }

    fn stop(self) {
        // Each step may already have been done.
        let _ = match self {
            Self::OpenWrt => {
                let _ = command(self.file(), &["stop"]);
                command(self.file(), &["disable"])
            }
            Self::Systemd => command("systemctl", &["disable", "--now", "--quiet", "skymux-home"]),
        };
    }

    fn log_command(self) -> &'static str {
        match self {
            Self::OpenWrt => "logread -e skymux-home",
            Self::Systemd => "journalctl -u skymux-home",
        }
    }
}

pub fn on(options: &Options) -> Result<()> {
    need_root()?;
    let system = System::find()?;
    let interface = match &options.interface {
        Some(name) => name.clone(),
        None => network::internet_interface()?,
    };
    if !network::exists(&interface) {
        bail!("there is no network card named {interface}");
    }
    if system == System::OpenWrt {
        if hardware_skips_queues() {
            bail!(
                "this router sends traffic past its processor, so nothing can manage it. Turn that \
                 off, then run this again:\n  uci set firewall.@defaults[0].flow_offloading_hw=0\n  \
                 uci commit firewall\n  service firewall restart"
            );
        }
        add_packages()?;
    }
    // One that is already on, or about to start again after a crash, would get in the way.
    system.stop();
    // Fails here, with a clear message, rather than later in the background.
    drop(shaper::Shaper::install(&interface)?);

    install_program(system.program())?;
    let mode = if system == System::OpenWrt {
        0o755
    } else {
        0o644
    };
    write(system.file(), &system.definition(options), mode)?;
    State::clear();
    system.start()?;
    let started = Instant::now();
    while State::load().is_none() {
        if started.elapsed() > Duration::from_secs(15) {
            bail!("it didn't start. See why with: {}", system.log_command());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("SkyMux Home is on, now and after every restart.");
    if network::is_router() {
        println!("It learns this line's speed the next time someone uploads or downloads a lot.");
    } else {
        println!(
            "This computer isn't the router, so SkyMux Home only keeps this computer from slowing \
             the others down. To cover every device, run it on the router."
        );
    }
    println!("See what it does: skymux-home status\nTurn it off:      skymux-home off");
    Ok(())
}

pub fn off() -> Result<()> {
    need_root()?;
    let system = System::find()?;
    system.stop();
    for file in [system.file(), system.program()] {
        match fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("can't remove {file}"));
            }
            _ => {}
        }
    }
    if system == System::Systemd {
        let _ = command("systemctl", &["daemon-reload"]);
    }
    // In case it was killed before it could clean up.
    shaper::remove();
    State::clear();
    println!("SkyMux Home is off, and nothing of it is left on this machine.");
    Ok(())
}

pub fn need_root() -> Result<()> {
    // SAFETY: takes nothing and can't fail.
    if unsafe { libc::geteuid() } != 0 {
        bail!("this changes the network, so run it with sudo or as root");
    }
    Ok(())
}

/// Whether OpenWrt lets a chip forward traffic, which then never meets a queue.
fn hardware_skips_queues() -> bool {
    Command::new("uci")
        .args(["-q", "get", "firewall.@defaults[0].flow_offloading_hw"])
        .output()
        .is_ok_and(|o| o.stdout.starts_with(b"1"))
}

fn add_packages() -> Result<()> {
    const PACKAGES: [&str; 3] = ["kmod-sched-cake", "kmod-ifb", "tc-tiny"];
    let works = Command::new("tc").arg("-V").output().is_ok()
        && Path::new("/sys/module/sch_cake").exists()
        && Path::new("/sys/module/ifb").exists();
    if works {
        return Ok(());
    }
    println!("Adding OpenWrt's own packages: {}", PACKAGES.join(", "));
    let (program, update, add) = if Path::new("/usr/bin/apk").exists() {
        ("apk", "update", "add")
    } else {
        ("opkg", "update", "install")
    };
    command(program, &[update])?;
    command(program, &[&[add][..], &PACKAGES[..]].concat())
}

fn install_program(to: &str) -> Result<()> {
    let own = std::env::current_exe().context("can't find this program's own file")?;
    if own == Path::new(to) {
        return Ok(());
    }
    // A running program's file can't be written to, but it can be replaced.
    let new = format!("{to}.new");
    fs::copy(&own, &new).with_context(|| format!("can't write {new}"))?;
    fs::set_permissions(&new, fs::Permissions::from_mode(0o755))?;
    fs::rename(&new, to).with_context(|| format!("can't write {to}"))
}

fn write(path: &str, text: &str, mode: u32) -> Result<()> {
    fs::write(path, text).with_context(|| format!("can't write {path}"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn command(program: &str, args: &[&str]) -> Result<()> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("can't run `{program}`"))?;
    if !out.status.success() {
        let error = String::from_utf8_lossy(&out.stderr);
        bail!("`{program} {}` failed: {}", args.join(" "), error.trim());
    }
    Ok(())
}
