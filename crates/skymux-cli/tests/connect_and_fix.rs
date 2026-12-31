//! Runs the real binary the way a person would: start a relay, pair with a code, reconnect.

mod common;

use common::free_port;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e";

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("skymux-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn skymux(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_skymux"));
        cmd.args(args)
            .env_clear()
            .env("HOME", &self.0)
            .env("TOKIO_WORKER_THREADS", "2");
        cmd
    }

    fn output(&self, args: &[&str]) -> Output {
        self.skymux(args).output().unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn free_addr() -> String {
    format!("127.0.0.1:{}", free_port())
}

/// Whether a relay answers here. An open port is not enough: it may be another test looking for a
/// free one.
fn is_relay(addr: &str) -> bool {
    // A probe sent before bind can get no answer. Leave time to probe the live relay.
    let Ok(mut conn) =
        TcpStream::connect_timeout(&addr.parse().unwrap(), Duration::from_millis(250))
    else {
        return false;
    };
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = write!(conn, "GET /health HTTP/1.1\r\nHost: {addr}\r\n\r\n");
    let mut answer = String::new();
    let _ = conn.read_to_string(&mut answer);
    answer.contains("skymux-ws-relay")
}

fn start_relay(home: &Home) -> (Running, String) {
    start_relay_with(home, &[])
}

fn start_relay_with(home: &Home, env: &[(&str, &str)]) -> (Running, String) {
    // macOS may still be checking the newly linked executable after spawn
    // returns. Complete that first launch before timing any relay.
    #[cfg(target_os = "macos")]
    {
        static FIRST_LAUNCH: std::sync::Once = std::sync::Once::new();
        FIRST_LAUNCH.call_once(|| {
            let version = home.output(&["--version"]);
            assert!(version.status.success(), "{}", stderr(&version));
        });
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let addr = free_addr();
        let child = home
            .skymux(&["relay", "--listen", &addr])
            .env("SKYMUX_AUTH_TOKEN", TOKEN)
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut relay = Running(child);
        // A relay that stops at once lost its port to another program, so try the next one.
        while relay.0.try_wait().unwrap().is_none() {
            if is_relay(&addr) {
                return (relay, addr);
            }
            assert!(Instant::now() < deadline, "no relay on {addr}");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(Instant::now() < deadline, "the relay keeps stopping");
    }
}

/// Starts `skymux connect` on free ports and waits until it says it is on.
fn connect(home: &Home, args: &[&str]) -> (Running, String) {
    let ports = std::array::from_fn(|_| free_addr());
    connect_on(home.skymux(&["connect"]).args(args), &ports)
}

fn connect_on(connect: &mut Command, ports: &[String; 3]) -> (Running, String) {
    let [socks, http, control] = ports;
    let mut child = connect
        .args(["--socks-listen", socks, "--http-listen", http])
        .args(["--control-listen", control])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let running = Running(child);
    let mut seen = String::new();
    loop {
        let mut line = String::new();
        let n = out.read_line(&mut line).unwrap();
        assert!(n > 0, "connect exited early after:\n{seen}");
        seen.push_str(&line);
        if line.contains("SkyMux is on") {
            break;
        }
    }
    // Keep draining, so that the child never writes to a closed pipe.
    std::thread::spawn(move || std::io::copy(&mut out, &mut std::io::sink()));

    let mut status = TcpStream::connect(control).unwrap();
    write!(status, "GET /status HTTP/1.1\r\nHost: {control}\r\n\r\n").unwrap();
    let mut answer = String::new();
    let _ = status.read_to_string(&mut answer);
    assert!(answer.contains("live_carriers"), "{answer}");
    (running, seen)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_code_pairs_once_and_is_remembered_until_forgotten() {
    let home = Home::new("pair");
    let (_relay, addr) = start_relay(&home);
    let relay = format!("http://{addr}");

    // On the relay's own machine, `pair` needs no address.
    let issued = home
        .skymux(&["pair"])
        .env("SKYMUX_AUTH_TOKEN", TOKEN)
        .env("SKYMUX_LISTEN", &addr)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&issued.stdout).into_owned();
    let code = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("Code "))
        .unwrap_or_else(|| panic!("no code in {text}{}", stderr(&issued)))
        .trim();

    let (first, seen) = connect(&home, &[code, "--relay", &relay]);
    assert!(seen.contains(&format!("through {addr}")), "{seen}");
    drop(first);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let saved = home.0.join(".config/skymux/relay.json");
        let mode = std::fs::metadata(saved).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let (second, seen) = connect(&home, &[]);
    assert!(seen.contains(&format!("through {addr}")), "{seen}");
    drop(second);

    let reused = home.output(&["connect", code, "--relay", &relay]);
    assert!(!reused.status.success());
    let told = stderr(&reused);
    assert!(told.contains("already used"), "{told}");
    assert!(told.contains("`skymux pair`"), "{told}");

    assert!(home.output(&["forget"]).status.success());
    let (_direct, seen) = connect(&home, &[]);
    assert!(seen.contains("without a relay"), "{seen}");
}

#[test]
fn a_wrong_token_stops_with_one_line_that_says_what_to_do() {
    let home = Home::new("wrong");
    let (_relay, addr) = start_relay(&home);
    let relay = format!("ws://{addr}/mux");
    let [socks, http, control] = std::array::from_fn(|_| free_addr());
    let mut command = home.skymux(&["connect", "--relay", &relay, "--auth-token", "wrong"]);
    command.args(["--socks-listen", &socks, "--http-listen", &http]);
    let out = command
        .args(["--control-listen", &control])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert_eq!(err.trim().lines().count(), 1, "{err}");
    assert!(err.contains("didn't accept this token"), "{err}");
}

#[test]
fn fix_reports_the_relay_and_token_as_json() {
    let home = Home::new("setup");
    let (_relay, addr) = start_relay(&home);
    let relay = format!("http://{addr}");
    for (token, expected) in [(TOKEN, "ok"), ("wrong", "problem")] {
        let out = home.output(&[
            "fix",
            "--setup-only",
            "--json",
            "--relay",
            &relay,
            "--auth-token",
            token,
        ]);
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let outcome = |name: &str| {
            let checks = report["checks"].as_array().unwrap();
            let check = checks.iter().find(|c| c["name"] == name);
            check.unwrap_or_else(|| panic!("no {name} in {report}"))["outcome"].clone()
        };
        assert_eq!(outcome("Relay"), "ok");
        assert_eq!(outcome("Relay token"), expected);
        // The exit code follows the report, whatever this machine's network is like.
        assert_eq!(out.status.success(), report["ok"] == true);
    }
}

/// Macs start programs with a limit of 256 open files.
#[cfg(unix)]
#[test]
fn a_low_limit_on_open_files_does_not_stop_the_dashboard() {
    let home = Home::new("open-files");
    let ports = std::array::from_fn(|_| free_addr());
    let mut limited = Command::new("sh");
    limited
        .args(["-c", "ulimit -Sn 64 && exec \"$0\" connect --direct \"$@\""])
        .arg(env!("CARGO_BIN_EXE_skymux"))
        .env_clear()
        .env("HOME", &home.0);
    let (_running, _) = connect_on(&mut limited, &ports);
    let [_, http, control] = &ports;

    let _apps: Vec<_> = (0..100)
        .map(|_| TcpStream::connect(http).unwrap())
        .collect();
    let mut dashboard = TcpStream::connect(control).unwrap();
    let wait = Some(Duration::from_secs(5));
    dashboard.set_read_timeout(wait).unwrap();
    write!(dashboard, "GET /health HTTP/1.1\r\nHost: {control}\r\n\r\n").unwrap();
    let mut answer = [0; 12];
    dashboard.read_exact(&mut answer).expect("no answer");
    assert_eq!(&answer, b"HTTP/1.1 200");
}

#[test]
fn connect_keeps_trying_while_the_relay_cannot_check_a_pass() {
    let home = Home::new("outage");
    // Nothing listens on port 1.
    let database = ("DATABASE_URL", "postgres://x@127.0.0.1:1/x?sslmode=disable");
    let (_relay, addr) = start_relay_with(&home, &[database]);
    let relay = format!("http://{addr}");
    let pass = "SKYMUX-1234-5678-9ABC-DEF0-1234-5678-9ABC-DEF0";
    let [socks, http, control] = std::array::from_fn(|_| free_addr());
    let mut child = home
        .skymux(&["connect", "--relay", &relay, "--auth-token", pass])
        .args(["--socks-listen", &socks, "--http-listen", &http])
        .args(["--control-listen", &control])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut errors = BufReader::new(child.stderr.take().unwrap());
    let mut running = Running(child);
    let mut said = String::new();
    errors.read_line(&mut said).unwrap();
    assert!(said.contains("Still trying"), "{said}");

    let mut status = TcpStream::connect(&control).unwrap();
    write!(status, "GET /status HTTP/1.1\r\nHost: {control}\r\n\r\n").unwrap();
    let mut answer = String::new();
    let _ = status.read_to_string(&mut answer);
    assert!(!answer.contains("pass_rejected"), "{answer}");
    assert!(running.0.try_wait().unwrap().is_none(), "connect stopped");
}
