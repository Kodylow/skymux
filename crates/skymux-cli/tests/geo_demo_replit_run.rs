#![cfg(target_os = "linux")]

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SKYMUX_BIN: &str = env!("CARGO_BIN_EXE_skymux");
const DEFAULT_CONTROL_PORT: u16 = 19840;
const POLL: Duration = Duration::from_millis(5);
static DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TestWorkDir {
    path: PathBuf,
}

impl TestWorkDir {
    fn new(tag: &str) -> Self {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "skymux-geo-demo-test-{tag}-{}-{ts}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create isolated test workdir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestWorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Ensures the spawned supervisor and any tracked children are killed on panic.
struct ProcessGuard {
    child: Option<Child>,
    tracked_pids: Vec<u32>,
}

impl ProcessGuard {
    fn new(child: Child) -> Self {
        Self {
            child: Some(child),
            tracked_pids: Vec::new(),
        }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("child still running").id()
    }

    fn track_pids(&mut self, pids: &[u32]) {
        for &pid in pids {
            if !self.tracked_pids.contains(&pid) {
                self.tracked_pids.push(pid);
            }
        }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.as_mut().expect("child still present").try_wait()
    }

    fn send_sigterm(&self) {
        let pid = self.pid();
        let status = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .expect("invoke kill -TERM");
        assert!(status.success(), "kill -TERM {pid} failed: {status}");
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> (std::process::ExitStatus, String, String) {
        let mut child = self.child.take().expect("child still present");
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait().expect("try_wait supervisor") {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let out = child.wait_with_output().expect("collect timed-out output");
                    panic!(
                        "skymux replit-run did not exit within {timeout:?} after SIGTERM\nstdout:\n{}\nstderr:\n{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr),
                    );
                }
                None => std::thread::sleep(POLL),
            }
        };

        let mut stdout = String::new();
        let mut stderr = String::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_string(&mut stdout);
        }
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_string(&mut stderr);
        }
        (status, stdout, stderr)
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(POLL);
            }
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        for &pid in &self.tracked_pids {
            if pid_alive(pid) {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
        }
    }
}

fn free_wildcard_port() -> u16 {
    // Below the kernel's ephemeral range, so no outgoing connection can take the port before the
    // demo binds it.
    let start = std::process::id().wrapping_mul(101);
    (0..20_000)
        .map(|i| 10_000 + (start.wrapping_add(i) % 20_000) as u16)
        .find(|&port| TcpListener::bind(("0.0.0.0", port)).is_ok())
        .expect("a free port below the ephemeral range")
}

fn pid_alive(pid: u32) -> bool {
    let stat_path = format!("/proc/{pid}/stat");
    let Ok(content) = fs::read_to_string(stat_path) else {
        return false;
    };
    let Some((_, rest)) = content.rsplit_once(')') else {
        return false;
    };
    let Some(state) = rest.split_whitespace().next() else {
        return false;
    };
    state != "Z" && state != "X"
}

fn find_child_processes(parent_pid: u32) -> Vec<(u32, Vec<String>)> {
    let mut children = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return children;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let Some(state) = fields.next() else {
            continue;
        };
        let Some(ppid_str) = fields.next() else {
            continue;
        };
        let Ok(ppid) = ppid_str.parse::<u32>() else {
            continue;
        };
        if ppid == parent_pid && state != "Z" && state != "X" {
            let cmdline = fs::read(entry.path().join("cmdline"))
                .unwrap_or_default()
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
            children.push((pid, cmdline));
        }
    }
    children
}

fn decode_proc_net_addr(addr_hex: &str, is_ipv6: bool) -> Option<SocketAddr> {
    let (ip_hex, port_hex) = addr_hex.split_once(':')?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    if !is_ipv6 {
        let raw = u32::from_str_radix(ip_hex, 16).ok()?;
        let ip = Ipv4Addr::from(raw.to_ne_bytes());
        Some(SocketAddr::new(IpAddr::V4(ip), port))
    } else {
        if ip_hex.len() != 32 {
            return None;
        }
        let mut octets = [0u8; 16];
        for i in 0..4 {
            let word = u32::from_str_radix(&ip_hex[i * 8..(i + 1) * 8], 16).ok()?;
            octets[i * 4..(i + 1) * 4].copy_from_slice(&word.to_ne_bytes());
        }
        let ip = Ipv6Addr::from(octets);
        Some(SocketAddr::new(IpAddr::V6(ip), port))
    }
}

/// A listening TCP socket. The inode identifies this exact socket, whereas its port number may be
/// handed to an unrelated process once the socket closes.
#[derive(Clone, Debug)]
struct Listener {
    addr: SocketAddr,
    inode: String,
}

fn all_listeners() -> Vec<Listener> {
    let mut listeners = Vec::new();
    for (proc_file, is_ipv6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
        let Ok(content) = fs::read_to_string(proc_file) else {
            continue;
        };
        for line in content.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 10 || parts[3] != "0A" {
                continue;
            }
            if let Some(addr) = decode_proc_net_addr(parts[1], is_ipv6) {
                listeners.push(Listener {
                    addr,
                    inode: parts[9].to_string(),
                });
            }
        }
    }
    listeners
}

fn process_listeners(pid: u32) -> Vec<Listener> {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    let inodes: BTreeSet<String> = entries
        .flatten()
        .filter_map(|entry| fs::read_link(entry.path()).ok())
        .filter_map(|target| {
            let target = target.to_string_lossy();
            let inode = target.strip_prefix("socket:[")?.strip_suffix(']')?;
            Some(inode.to_string())
        })
        .collect();
    all_listeners()
        .into_iter()
        .filter(|l| inodes.contains(&l.inode))
        .collect()
}

fn raw_http_request(port: u16, method: &str, target: &str) -> std::io::Result<(u16, String)> {
    let mut stream = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(2),
    )?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let req = format!(
        "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw)?;
    let status = raw
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("bad HTTP response: {raw:?}"),
            )
        })?;
    Ok((status, raw))
}

fn wait_for_preview_ready(guard: &mut ProcessGuard, preview_port: u16, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = guard.try_wait().expect("poll supervisor") {
            let (_, stdout, stderr) = guard.wait_for_exit(Duration::from_secs(1));
            panic!(
                "skymux replit-run exited early with {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
        }
        if let Ok((200, _)) = raw_http_request(preview_port, "GET", "/health") {
            return;
        }
        std::thread::sleep(POLL);
    }
    panic!(
        "skymux replit-run did not become ready on preview port {preview_port} within {timeout:?}"
    );
}

fn list_geo_temp_dirs(workdir: &Path) -> Vec<PathBuf> {
    let cache_dir = workdir.join(".cache");
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("skymux-geo-"))
        })
        .collect()
}

fn find_relay_and_client(supervisor_pid: u32, timeout: Duration) -> (u32, u32) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let children = find_child_processes(supervisor_pid);
        let relay = children
            .iter()
            .find(|(_, args)| args.iter().any(|a| a == "relay"))
            .map(|(pid, _)| *pid);
        let client = children
            .iter()
            .find(|(_, args)| args.iter().any(|a| a == "connect"))
            .map(|(pid, _)| *pid);
        if let (Some(r), Some(c)) = (relay, client) {
            return (r, c);
        }
        std::thread::sleep(POLL);
    }
    panic!(
        "could not find both relay and client child processes for supervisor {supervisor_pid}: {:?}",
        find_child_processes(supervisor_pid)
    );
}

fn wait_for_curl_child(supervisor_pid: u32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let running_curl = find_child_processes(supervisor_pid)
            .iter()
            .any(|(_, args)| args.first().is_some_and(|exe| exe.ends_with("curl")));
        if running_curl {
            return;
        }
        std::thread::sleep(POLL);
    }
    panic!("geo-demo started no curl traffic within {timeout:?} (is curl installed?)");
}

fn assert_cleaned_up(
    supervisor_pid: u32,
    observed_pids: &[u32],
    preview_port: u16,
    observed_listeners: &[Listener],
    workdir: &Path,
) {
    // Allow brief kernel socket/process teardown after exit.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let alive_pids: Vec<u32> = observed_pids
            .iter()
            .copied()
            .filter(|&pid| pid_alive(pid))
            .collect();
        let remaining_children = find_child_processes(supervisor_pid);
        let still_listening: Vec<Listener> = all_listeners()
            .into_iter()
            .filter(|l| observed_listeners.iter().any(|seen| seen.inode == l.inode))
            .collect();

        if alive_pids.is_empty() && remaining_children.is_empty() && still_listening.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            panic!(
                "cleanup incomplete after SIGTERM: alive_pids={alive_pids:?}, remaining_children={remaining_children:?}, still_listening={still_listening:?}"
            );
        }
        std::thread::sleep(POLL);
    }

    // Confirm the preview port can be rebound, so an immediate restart works.
    TcpListener::bind(("0.0.0.0", preview_port)).unwrap_or_else(|e| {
        panic!("preview port {preview_port} still occupied after SIGTERM: {e}")
    });

    // Confirm no skymux-geo-* temp directories remain.
    let leaked = list_geo_temp_dirs(workdir);
    assert!(
        leaked.is_empty(),
        "leaked skymux-geo-* temp directories after SIGTERM: {leaked:?}"
    );
}

#[test]
fn geo_demo_binds_ephemeral_loopback_ports_and_cleans_up_on_sigterm() {
    let workdir = TestWorkDir::new("loopback-cleanup");
    let preview_port = free_wildcard_port();

    // Hold the default control port for the whole test: geo-demo must not depend on it. If
    // something else already holds it, it is occupied either way.
    let _hold_default_control_port = TcpListener::bind(("127.0.0.1", DEFAULT_CONTROL_PORT)).ok();

    let child = Command::new(SKYMUX_BIN)
        .arg("replit-run")
        .current_dir(workdir.path())
        .env("PORT", preview_port.to_string())
        .env("SKYMUX_MODE", "geo-demo")
        .env_remove("REPLIT_DEPLOYMENT")
        .env_remove("SKYMUX_AUTH_TOKEN")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn skymux replit-run");
    let mut guard = ProcessGuard::new(child);
    let supervisor_pid = guard.pid();

    wait_for_preview_ready(&mut guard, preview_port, Duration::from_secs(25));

    // Verify temp directory exists while running.
    let running_geo_dirs = list_geo_temp_dirs(workdir.path());
    assert_eq!(
        running_geo_dirs.len(),
        1,
        "expected exactly one skymux-geo-* temp dir while running, got {running_geo_dirs:?}"
    );

    // Find relay and client child processes and track them for panic cleanup.
    let (relay_pid, client_pid) = find_relay_and_client(supervisor_pid, Duration::from_secs(5));
    guard.track_pids(&[relay_pid, client_pid]);

    // Verify strict 127.0.0.1 binding for relay, client (socks/http/accel/control),
    // simulator, and all 4 origin cluster listeners.
    let relay_listeners = process_listeners(relay_pid);
    assert_eq!(
        relay_listeners.len(),
        1,
        "expected 1 relay listener, got {relay_listeners:?}"
    );
    assert_eq!(
        relay_listeners[0].addr.ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "relay must bind strictly to 127.0.0.1, got {relay_listeners:?}"
    );

    let client_listeners = process_listeners(client_pid);
    assert_eq!(
        client_listeners.len(),
        4,
        "expected 4 client listeners (socks, http, accel, control), got {client_listeners:?}"
    );
    for Listener { addr, .. } in &client_listeners {
        assert_eq!(
            addr.ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "client listener must bind strictly to 127.0.0.1, got {client_listeners:?}"
        );
        assert_ne!(
            addr.port(),
            DEFAULT_CONTROL_PORT,
            "geo-demo must not hardcode the default control port, got {client_listeners:?}"
        );
    }

    let supervisor_listeners = process_listeners(supervisor_pid);
    assert!(
        supervisor_listeners
            .iter()
            .any(|l| l.addr == SocketAddr::from(([0, 0, 0, 0], preview_port))),
        "supervisor must listen for Preview on 0.0.0.0:{preview_port}, got {supervisor_listeners:?}"
    );
    let non_preview_supervisor: Vec<&Listener> = supervisor_listeners
        .iter()
        .filter(|l| l.addr.port() != preview_port)
        .collect();
    assert_eq!(
        non_preview_supervisor.len(),
        5,
        "expected 5 internal supervisor listeners (1 GEO simulator + 4 origin cluster), got {non_preview_supervisor:?}"
    );
    for Listener { addr, .. } in &non_preview_supervisor {
        assert_eq!(
            addr.ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "non-preview supervisor listener must bind strictly to 127.0.0.1, got {non_preview_supervisor:?}"
        );
    }

    // Verify Preview gateway serves allowlisted endpoints and blocks proxy/control-only paths.
    let (health_status, health_raw) =
        raw_http_request(preview_port, "GET", "/health").expect("GET /health");
    assert_eq!(
        health_status, 200,
        "unexpected /health response: {health_raw}"
    );

    let (status_code, status_raw) =
        raw_http_request(preview_port, "GET", "/status").expect("GET /status");
    assert_eq!(
        status_code, 200,
        "unexpected /status response: {status_raw}"
    );

    let (metrics_code, metrics_raw) =
        raw_http_request(preview_port, "GET", "/metrics").expect("GET /metrics");
    assert_eq!(
        metrics_code, 200,
        "unexpected /metrics response: {metrics_raw}"
    );

    for (method, target) in [
        ("GET", "/proxy.pac"),
        ("CONNECT", "example.com:443"),
        ("GET", "http://example.com/"),
    ] {
        let (code, resp) =
            raw_http_request(preview_port, method, target).expect("forbidden preview request");
        assert_eq!(
            code, 403,
            "expected 403 for {method} {target}, got {code}: {resp}"
        );
    }

    // Stop the demo while its background traffic is in flight, so we also test that curl
    // subprocesses are cleaned up on SIGTERM without becoming orphans.
    wait_for_curl_child(supervisor_pid, Duration::from_secs(15));

    let mut observed_pids = vec![supervisor_pid, relay_pid, client_pid];
    for (child_pid, _) in find_child_processes(supervisor_pid) {
        if !observed_pids.contains(&child_pid) {
            observed_pids.push(child_pid);
        }
    }
    guard.track_pids(&observed_pids);

    let observed_listeners = [relay_listeners, client_listeners, supervisor_listeners].concat();

    // Send SIGTERM and verify clean exit with code 0.
    guard.send_sigterm();
    let (exit_status, stdout, stderr) = guard.wait_for_exit(Duration::from_secs(15));
    assert!(
        exit_status.success(),
        "expected clean exit (code 0) after SIGTERM, got {exit_status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    assert_cleaned_up(
        supervisor_pid,
        &observed_pids,
        preview_port,
        &observed_listeners,
        workdir.path(),
    );
}
