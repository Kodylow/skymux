//! Builds one home out of two network namespaces and runs the check inside it.

use crate::cases::{case, Case, Servers};
use crate::home::{self, DEVICE, ROUTER};
use crate::link::{check, open_tun, set_interface};
use crate::score::{score, Run};
use crate::servers::{self, ALL, ANCHORS, APP, BOOST, PUBLIC_NAMES};
use anyhow::{anyhow, bail, Context, Result};
use rustls::pki_types::{pem::PemObject, CertificateDer};
use rustls::{ClientConfig, RootCertStore};
use skymux_client::doctor::{examine, judge, treat, Device, Exam};
use skymux_client::recorder::{PacketTarget, Targets};
use skymux_core::{CarrierPool, PoolConfig};
use skymux_net::{
    build_client_tls_config, build_https_server_tls_config, build_server_tls_config,
    generate_mtls_pki, install_crypto_provider,
};
use std::io::{BufRead, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

pub fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |name: &str| -> Option<u64> {
        let at = args.iter().position(|a| a == name)?;
        args.get(at + 1)?.parse().ok()
    };
    let has = |name: &str| args.iter().any(|a| a == name);
    match args.first().map(String::as_str) {
        Some("case") => {
            let seed = value("--seed").context("--seed is missing")?;
            let run = run_case(case(seed), has("--fix"))?;
            if has("--raw") {
                println!("{}", serde_json::to_string(&run)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&run.case)?);
                println!("{}", serde_json::to_string_pretty(&judge(&run.evidence))?);
                println!("{}", serde_json::to_string_pretty(&run.treatment)?);
                println!("{} seconds", run.evidence.seconds);
            }
            Ok(())
        }
        Some("run") => {
            let from = value("--from").unwrap_or(1);
            let count = value("--count").unwrap_or(20);
            run_many(
                from..from + count,
                value("--jobs").unwrap_or(4),
                has("--fix"),
            )
        }
        Some("score") => {
            let mut runs = Vec::new();
            for file in args[1..].iter().filter(|a| !a.starts_with("--")) {
                let file = std::fs::File::open(file)?;
                for line in std::io::BufReader::new(file).lines() {
                    runs.push(serde_json::from_str::<Run>(&line?)?);
                }
            }
            score(&runs, has("--wrong"));
            Ok(())
        }
        _ => bail!("use run, score or case"),
    }
}

/// Each home gets its own process, because namespaces and mounts belong to one.
fn run_many(seeds: std::ops::Range<u64>, jobs: u64, with_fix: bool) -> Result<()> {
    let program = std::env::current_exe()?;
    let seeds = Mutex::new(seeds);
    let next = || seeds.lock().ok()?.next();
    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                while let Some(seed) = next() {
                    let out = Command::new(&program)
                        .args(["case", "--raw", "--seed", &seed.to_string()])
                        .args(with_fix.then_some("--fix"))
                        .stderr(Stdio::inherit())
                        .output();
                    match out {
                        Ok(out) if out.status.success() => {
                            let _ = std::io::stdout().lock().write_all(&out.stdout);
                        }
                        _ => eprintln!("seed {seed} failed to run"),
                    }
                }
            });
        }
    });
    Ok(())
}

fn run_case(case: Case, with_fix: bool) -> Result<Run> {
    install_crypto_provider();
    // Which algorithms new namespaces may use is a setting of the whole computer.
    std::fs::write(
        "/proc/sys/net/ipv4/tcp_allowed_congestion_control",
        "reno cubic bbr",
    )?;
    let dir = std::env::temp_dir().join(format!("skymux-doctor-{}", std::process::id()));
    let mut names = servers::site_names();
    names.extend(["speed.lab.test", "www.lab.test", "boost.lab.test"].map(String::from));
    generate_mtls_pki(&dir, &names)?;
    let tls = build_https_server_tls_config(&dir.join("relay.crt"), &dir.join("relay.key"))?;
    let certs = |name: &str| {
        (
            dir.join(format!("{name}.crt")),
            dir.join(format!("{name}.key")),
        )
    };
    let ((relay_cert, relay_key), (cert, key)) = (certs("relay"), certs("client"));
    let boost_tls = build_server_tls_config(&dir.join("ca.crt"), &relay_cert, &relay_key)?;
    let device_tls = build_client_tls_config(&dir.join("ca.crt"), &cert, &key)?;
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_file(dir.join("ca.crt"))?)?;
    std::fs::write(dir.join("resolv.conf"), format!("nameserver {ROUTER}\n"))?;

    // The Boost server needs a name server too, on its own side of the line.
    let ground_names = dir.join("ground-resolv.conf");
    std::fs::write(&ground_names, format!("nameserver {PUBLIC_NAMES}\n"))?;

    let (tun_tx, tun_rx) = mpsc::channel();
    let (cfg, seed) = (case.servers.clone(), case.seed);
    std::thread::spawn(move || {
        let result = (|| {
            let tun = enter_namespace(&ALL, if cfg.bbr { "bbr" } else { "cubic" })?;
            use_name_servers(&ground_names)?;
            tun_tx.send(tun)?;
            runtime()?.block_on(servers::serve(cfg, seed, tls, boost_tls))
        })();
        eprintln!("the servers stopped: {result:?}");
        std::process::exit(1);
    });
    let ground = tun_rx.recv()?;
    let device = enter_namespace(&[DEVICE], "cubic")?;
    std::fs::write("/proc/sys/net/ipv4/ping_group_range", "0 2147483647")?;
    use_name_servers(&dir.join("resolv.conf"))?;
    std::fs::remove_dir_all(&dir)?;
    home::start(case.home.clone(), device, ground);
    std::thread::sleep(Duration::from_millis(300));
    start_apps(&case.servers);

    let (evidence, treatment) = runtime()?.block_on(async {
        // Let other people's and other apps' transfers reach full speed.
        let head_start = if case.servers.app_down { 12 } else { 4 };
        tokio::time::sleep(Duration::from_secs(head_start)).await;
        let mut exam = exam(&case.servers, roots);
        exam.device.radio = case.radio.clone();
        let evidence = examine(&exam, |_| {}).await;
        if !with_fix {
            return (evidence, None);
        }
        let boost = move || CarrierPool::start(boost_config(), device_tls);
        let treatment = treat(&exam, &judge(&evidence), Some(boost)).await;
        (evidence, Some(treatment))
    });
    Ok(Run {
        case,
        evidence,
        treatment,
    })
}

/// The settings of `skymux connect`.
fn boost_config() -> PoolConfig {
    let mut config = PoolConfig::default();
    config.relay_addr = format!("{BOOST}:443");
    config.server_name = "boost.lab.test".to_string();
    config.num_carriers = 8;
    config.optimistic_open = true;
    config.priority_scheduling = true;
    config.blackhole_watchdog = true;
    config
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    // Namespaces belong to threads, so stay on this one.
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn exam(cfg: &Servers, roots: RootCertStore) -> Exam {
    let ping = |ip: Ipv4Addr| PacketTarget::Ping {
        host: ip.to_string(),
    };
    let tls = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut exam = Exam::new(Device::detect());
    exam.targets = Targets {
        portal_host: "portal.lab.test".to_string(),
        speed_host: "speed.lab.test".to_string(),
        packets: vec![
            ping(ANCHORS[0]),
            ping(ANCHORS[1]),
            PacketTarget::Stun {
                host: "stun.lab.test".to_string(),
                port: 3478,
            },
        ],
        tls: Arc::new(tls),
        ..Targets::default()
    };
    exam.names = servers::site_names();
    exam.public_names = (PUBLIC_NAMES, 53).into();
    exam.site = cfg.ask_site.then(|| "www.lab.test".to_string());
    exam.relay = cfg.use_boost.then(|| ("boost.lab.test".to_string(), 443));
    exam
}

/// Eight connections, like a browser download or a cloud backup.
fn start_apps(cfg: &Servers) {
    for (is_on, first) in [(cfg.app_down, b'd'), (cfg.app_up, b'u')] {
        for _ in 0..if is_on { 8 } else { 0 } {
            std::thread::spawn(move || -> std::io::Result<()> {
                let mut tcp = TcpStream::connect((APP, 9))?;
                tcp.write_all(&[first])?;
                let mut chunk = [0u8; 16 * 1024];
                loop {
                    if first == b'd' {
                        tcp.read_exact(&mut chunk)?;
                    } else {
                        tcp.write_all(&chunk)?;
                    }
                }
            });
        }
    }
}

/// Move this thread into a new network namespace that sends everything through the returned device.
fn enter_namespace(addresses: &[Ipv4Addr], tcp_cc: &str) -> Result<OwnedFd> {
    // SAFETY: unshare takes no pointers.
    check(unsafe { libc::unshare(libc::CLONE_NEWNET) }).context("unshare needs root")?;
    std::fs::write("/proc/sys/net/ipv4/tcp_congestion_control", tcp_cc)?;
    set_interface("lo", None)?;
    let tun = open_tun("sky0")?;
    for (i, ip) in addresses.iter().enumerate() {
        let name = if i == 0 {
            "sky0".to_string()
        } else {
            format!("sky0:{i}")
        };
        set_interface(&name, Some(*ip))?;
    }
    add_default_route()?;
    Ok(tun)
}

fn control_socket(family: i32) -> Result<OwnedFd> {
    // SAFETY: the new descriptor is owned here only.
    Ok(unsafe { OwnedFd::from_raw_fd(check(libc::socket(family, libc::SOCK_DGRAM, 0))?) })
}

fn add_default_route() -> Result<()> {
    let socket = control_socket(libc::AF_INET)?;
    // SAFETY: all zeroes is valid for rtentry, whose addresses are all plain sockaddrs. The device
    // name outlives the call.
    unsafe {
        let mut route: libc::rtentry = std::mem::zeroed();
        let any = |ip: Ipv4Addr| {
            let mut out: libc::sockaddr = std::mem::zeroed();
            let sin = (&raw mut out).cast::<libc::sockaddr_in>();
            (*sin).sin_family = libc::AF_INET as libc::sa_family_t;
            (*sin).sin_addr.s_addr = u32::from(ip).to_be();
            out
        };
        route.rt_dst = any(Ipv4Addr::UNSPECIFIED);
        route.rt_genmask = any(Ipv4Addr::UNSPECIFIED);
        // The other end is reached through the device alone, but the check looks for a router here.
        route.rt_gateway = any(if std::thread::current().name() == Some("main") {
            ROUTER
        } else {
            DEVICE
        });
        route.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
        route.rt_dev = c"sky0".as_ptr().cast_mut();
        check(libc::ioctl(
            socket.as_raw_fd(),
            libc::SIOCADDRT as _,
            &route,
        ))
        .context("route")?;
    }
    Ok(())
}

/// Puts `file` in place of /etc/resolv.conf, for this thread and those it starts.
fn use_name_servers(file: &std::path::Path) -> Result<()> {
    let file = std::ffi::CString::new(file.to_str().context("path")?)?;
    let none = std::ptr::null();
    // SAFETY: every path is NUL-terminated and outlives its call.
    unsafe {
        check(libc::unshare(libc::CLONE_NEWNS))?;
        let private = libc::MS_REC | libc::MS_PRIVATE;
        check(libc::mount(none, c"/".as_ptr(), none, private, none.cast()))?;
        let target = c"/etc/resolv.conf".as_ptr();
        check(libc::mount(
            file.as_ptr(),
            target,
            none,
            libc::MS_BIND,
            none.cast(),
        ))
        .map_err(|e| anyhow!("can't replace /etc/resolv.conf: {e}"))?;
    }
    Ok(())
}
