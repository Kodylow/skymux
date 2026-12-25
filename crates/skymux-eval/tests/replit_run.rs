#![cfg(target_os = "linux")]

use skymux_eval::free_port;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "a-token-that-only-this-test-knows-0123456789";

/// `skymux-dev replit-run` and the relay it starts. Both end with it.
struct Server {
    process: Child,
    port: u16,
}

impl Server {
    fn start(token: Option<&str>) -> Self {
        let port = free_port().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_skymux-dev"));
        command
            .arg("replit-run")
            .env("PORT", port.to_string())
            .env_remove("SKYMUX_AUTH_TOKEN")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        if let Some(token) = token {
            command.env("SKYMUX_AUTH_TOKEN", token);
        }
        let process = command.spawn().unwrap();
        let server = Self { process, port };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !server
            .get("/health", None)
            .is_some_and(|r| r.contains("\"ok\":true"))
        {
            assert!(Instant::now() < deadline, "the relay did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        server
    }

    fn get(&self, path: &str, token: Option<&str>) -> Option<String> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).ok()?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let sign_in = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
        let host = self.port;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{host}\r\nAccept: text/html\r\n{sign_in}Connection: close\r\n\r\n"
        )
        .ok()?;
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).ok()?;
        Some(String::from_utf8_lossy(&reply).into_owned())
    }

    /// Whether the relay's main token opens a page that only it may open.
    fn accepts(&self, token: &str) -> bool {
        let reply = self.get("/debug/proxy", Some(token)).unwrap();
        reply.starts_with("HTTP/1.1 200 ")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let group = format!("-{}", self.process.id());
        let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
        let _ = self.process.wait();
    }
}

#[test]
fn runs_the_relay_with_the_token_and_the_website() {
    let server = Server::start(Some(TOKEN));
    assert!(server.accepts(TOKEN));
    assert!(!server.accepts("another-token-of-the-same-length-0123456789"));
    let website = server.get("/", None).unwrap();
    assert!(website.starts_with("HTTP/1.1 200 ") && website.contains("<html"));
}

#[test]
fn without_a_token_only_the_website_works() {
    let server = Server::start(None);
    assert!(!server.accepts(TOKEN) && !server.accepts(""));
    assert!(server.get("/", None).unwrap().starts_with("HTTP/1.1 200 "));
}
