//! Puts a program on a network of its own, behind the recorded link.

use super::recording::{Recording, Track};
use super::schedule::{Counters, Direction, Item};
use super::split::{Arrivals, Splitter};
use crate::perf::link::{add_default_route, create_namespace, open_tun, wait_readable, Namespace};
use anyhow::{ensure, Context, Result};
use std::ffi::{CStr, CString, OsString};
use std::fs::File;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SPLIT_PORT: u16 = 1;
/// Keeps the lanes of packets apart from those of split connections, which count from 1.
const PACKETS: u64 = 1 << 63;

#[derive(Debug, clap::Args)]
pub struct Options {
    /// A list of recordings from eval/recordings, or a file made by `skymux record`
    recording: PathBuf,
    /// Which recording of the list
    #[arg(long)]
    id: Option<String>,
    /// Second of the recording to start at
    #[arg(long, default_value_t = 0.0)]
    from: f64,
    /// Decides which packets are lost
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// How much longer a round trip to this side takes than one to the internet
    #[arg(long, default_value_t = 0.0)]
    detour_ms: f64,
    /// Leave TCP whole, even if the plane splits it
    #[arg(long)]
    whole_tcp: bool,
    /// Let the program reach the internet, with this name server
    #[arg(long, value_name = "NAME_SERVER")]
    internet: Option<Ipv4Addr>,
    /// Where to write how much the link carried and lost, as JSON
    #[arg(long)]
    report: Option<PathBuf>,
    /// The program to run. It reaches this side at the address in $SKYMUX_GROUND
    #[arg(last = true, required = true)]
    command: Vec<OsString>,
}

pub async fn run(options: Options) -> Result<ExitStatus> {
    let mut recording = Recording::load(&options.recording, options.id.as_deref())?;
    recording.splits_tcp &= !options.whole_tcp;
    ensure!(options.from >= 0.0, "--from is negative");
    let link = Link::start(&recording, options.from, options.seed, options.detour_ms)?;
    let _shared = options.internet.map(|_| Shared::start(&link)).transpose()?;
    let status = link.command(&options.command, options.internet)?.wait()?;
    if let Some(path) = options.report {
        let one = |c: &Counters| {
            serde_json::json!({"bytes": c.bytes.load(Relaxed), "lost": c.lost.load(Relaxed),
                "queue_full": c.queue_full.load(Relaxed)})
        };
        let report =
            serde_json::json!({"down": one(&link.down.counters), "up": one(&link.up.counters)});
        std::fs::write(&path, report.to_string()).with_context(|| format!("write {path:?}"))?;
    }
    Ok(status)
}

struct Link {
    plane: Namespace,
    ground_address: Ipv4Addr,
    ground_name: String,
    up: Arc<Direction>,
    down: Arc<Direction>,
    stop: Arc<AtomicBool>,
}

impl Link {
    fn start(recording: &Recording, from: f64, seed: u64, detour: f64) -> Result<Self> {
        let from = Duration::try_from_secs_f64(from)?;
        // Several links can run side by side, each with a network of its own.
        let (n, ground_name, ground_tun) = (0..=255)
            .find_map(|n| {
                let name = format!("ground{n}");
                let tun = open_tun(&name, Ipv4Addr::new(10, 78, n, 2)).ok()?;
                Some((n, name, tun))
            })
            .context("can't create a network interface: this needs root")?;
        let ground_address = Ipv4Addr::new(10, 78, n, 2);
        let (plane, plane_tun) = create_namespace(Ipv4Addr::new(10, 78, n, 1))?;
        on_plane(&plane, move || add_default_route(ground_address))?;

        let start = Instant::now();
        let direction = |down| {
            let track = Track::new(recording, down);
            let mut way = Direction::new(track, start, from, seed * 2 + u64::from(down));
            if detour > 0.0 {
                way.detour = Some((ground_address.octets(), detour / 2000.0));
            }
            Arc::new(way)
        };
        let link = Self {
            plane,
            ground_address,
            ground_name,
            up: direction(false),
            down: direction(true),
            stop: Arc::default(),
        };
        let (to_plane, to_ground) = (Arc::<Arrivals>::default(), Arc::<Arrivals>::default());
        if recording.splits_tcp {
            let rule =
                format!("-t nat -A OUTPUT -p tcp -o sat0 -j REDIRECT --to-ports {SPLIT_PORT}");
            on_plane(&link.plane, move || iptables(&rule))?;
            let splitter = Splitter {
                open_delay: Duration::from_millis(recording.split_open_ms),
                up_room: Track::new(recording, false).split_bytes(),
                down_room: Track::new(recording, true).split_bytes(),
                up: link.up.clone(),
                down: link.down.clone(),
                on_plane: to_plane.clone(),
                on_ground: to_ground.clone(),
            };
            tokio::spawn(Arc::new(splitter).run(link.listener()?));
        }
        for (link_up, from_tun, to_tun, arrivals) in [
            (true, &plane_tun, &ground_tun, to_ground),
            (false, &ground_tun, &plane_tun, to_plane),
        ] {
            let direction = if link_up { &link.up } else { &link.down };
            let mut to_tun = to_tun.try_clone()?;
            let d = direction.clone();
            std::thread::spawn(move || {
                d.arrive_loop(|item| match item {
                    // The device refuses packets once its namespace is gone.
                    Item::Packet(p) => drop(to_tun.write_all(&p)),
                    Item::Piece(conn, piece) => arrivals.take(conn, piece),
                });
            });
            let d = direction.clone();
            std::thread::spawn(move || d.send_loop());
            let (d, tun) = (direction.clone(), from_tun.try_clone()?);
            let (stop, split) = (link.stop.clone(), recording.splits_tcp);
            std::thread::spawn(move || read_packets(tun, &d, &stop, split));
        }
        Ok(link)
    }

    /// Takes the connections that the plane redirects.
    fn listener(&self) -> Result<tokio::net::TcpListener> {
        let listener = on_plane(&self.plane, || {
            let listener = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, SPLIT_PORT))?;
            listener.set_nonblocking(true)?;
            Ok(listener)
        })?;
        Ok(tokio::net::TcpListener::from_std(listener)?)
    }

    fn command(
        &self,
        command: &[OsString],
        name_server: Option<Ipv4Addr>,
    ) -> Result<std::process::Child> {
        let names = name_server
            .map(|address| -> Result<CString> {
                let id = std::process::id();
                let path = std::env::temp_dir().join(format!("{}-{id}.names", self.ground_name));
                std::fs::write(&path, format!("nameserver {address}\n"))?;
                Ok(CString::new(path.into_os_string().into_encoded_bytes())?)
            })
            .transpose()?;
        let plane = self.plane.clone();
        let mut child = std::process::Command::new(&command[0]);
        child
            .args(&command[1..])
            .env("SKYMUX_GROUND", self.ground_address.to_string());
        // SAFETY: only system calls run between fork and exec, on memory prepared before.
        unsafe {
            child.pre_exec(move || {
                plane.enter().map_err(|_| std::io::Error::last_os_error())?;
                names.as_deref().map_or(Ok(()), use_name_server)
            });
        }
        child
            .spawn()
            .with_context(|| format!("start {}", command[0].display()))
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        self.up.stop();
        self.down.stop();
    }
}

fn read_packets(mut tun: File, direction: &Direction, stop: &AtomicBool, split: bool) {
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    let mut buf = vec![0u8; 65_536];
    while !stop.load(Relaxed) {
        if !wait_readable(&tun, 100) {
            continue;
        }
        let Ok(n) = tun.read(&mut buf) else { continue };
        let packet = &buf[..n];
        // Addresses and ports of a packet without IP options.
        let flow = packet.get(12..24).filter(|_| split);
        let lane = PACKETS | flow.map_or(0, |flow| hasher.hash_one(flow));
        direction.push(lane, Item::Packet(packet.to_vec()));
    }
}

/// Gives the calling process a view of the files in which `names` says where to look names up.
fn use_name_server(names: &CStr) -> std::io::Result<()> {
    let (root, resolv) = (c"/", c"/etc/resolv.conf");
    let null = std::ptr::null();
    // SAFETY: every pointer is a string that outlives the call, or null where the call allows it.
    let ok = unsafe {
        libc::unshare(libc::CLONE_NEWNS) == 0
            && libc::mount(
                null,
                root.as_ptr(),
                null,
                libc::MS_REC | libc::MS_PRIVATE,
                null.cast(),
            ) == 0
            && libc::mount(
                names.as_ptr(),
                resolv.as_ptr(),
                null,
                libc::MS_BIND,
                null.cast(),
            ) == 0
    };
    ok.then_some(()).ok_or_else(std::io::Error::last_os_error)
}

/// Does something on a thread of its own in the namespace.
fn on_plane<T: Send + 'static>(
    plane: &Namespace,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let plane = plane.clone();
    std::thread::spawn(move || plane.enter().and_then(|()| work()))
        .join()
        .map_err(|_| anyhow::anyhow!("a thread on the plane panicked"))?
}

/// The way from the link to the internet, for as long as this lives.
struct Shared(Vec<String>);

impl Shared {
    fn start(link: &Link) -> Result<Self> {
        std::fs::write("/proc/sys/net/ipv4/ip_forward", "1")?;
        let name = &link.ground_name;
        let plane = link.ground_address.octets().map(|b| b.to_string())[..3].join(".") + ".0/24";
        let mut shared = Self(Vec::new());
        for rule in [
            format!("-t nat -A POSTROUTING -s {plane} ! -d {plane} -j MASQUERADE"),
            format!("-t filter -I FORWARD -i {name} -j ACCEPT"),
            format!("-t filter -I FORWARD -o {name} -j ACCEPT"),
        ] {
            iptables(&rule)?;
            shared.0.push(rule);
        }
        Ok(shared)
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        for rule in &self.0 {
            let undo = rule.replacen(" -A ", " -D ", 1).replacen(" -I ", " -D ", 1);
            let _ = iptables(&undo);
        }
    }
}

fn iptables(rule: &str) -> Result<()> {
    let output = std::process::Command::new("iptables")
        .arg("-w")
        .args(rule.split(' '))
        .output()
        .context("start iptables")?;
    let said = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "iptables {rule}: {said}");
    Ok(())
}
