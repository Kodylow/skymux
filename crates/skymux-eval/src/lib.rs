pub mod bench;
pub(crate) mod children;
pub(crate) mod curl;
pub mod ffi_check;
pub mod geo_sim;
pub mod layers;
pub mod load;
pub mod origin_fixtures;
pub mod perf;
pub mod recorded;
pub mod replit;
pub mod security_check;
pub mod wifi_fixture;

use anyhow::{anyhow, Context, Result};
use std::net::{TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Pick a loopback port for a server that is started next.
///
/// Ports come from below the kernel's ephemeral range. A port taken from that range can be handed
/// to any outgoing connection before the server binds it, which then fails to start.
///
/// Test programs run side by side and probe the same ports. The server is another process that takes
/// a moment to bind, so until this process ends it holds the UDP port of the same number, which tells
/// the others to leave the TCP port alone.
pub fn free_port() -> Result<u16> {
    // Every other port, because SkyMux also uses the one after its control port if it can.
    static NEXT: AtomicU32 = AtomicU32::new(0);
    (0..20_000)
        .map(|_| {
            let offset = std::process::id()
                .wrapping_mul(101)
                .wrapping_add(NEXT.fetch_add(2, Ordering::Relaxed));
            10_000 + (offset % 20_000) as u16
        })
        .find(|&port| {
            let Ok(claim) = UdpSocket::bind(("127.0.0.1", port)) else {
                return false;
            };
            let free = TcpListener::bind(("127.0.0.1", port)).is_ok();
            if free {
                std::mem::forget(claim);
            }
            free
        })
        .context("no free loopback port")
}

pub async fn wait_port(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// Ephemeral directory that deletes itself on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str, base: Option<&Path>) -> Result<Self> {
        let root = match base {
            Some(p) => {
                std::fs::create_dir_all(p)?;
                p.to_path_buf()
            }
            None => std::env::temp_dir(),
        };
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!("{prefix}{pid}-{ts}-{seq}"));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The `skymux` program built next to this one.
pub(crate) fn skymux_path() -> Result<PathBuf> {
    let path =
        std::env::current_exe()?.with_file_name(format!("skymux{}", std::env::consts::EXE_SUFFIX));
    if path.is_file() {
        Ok(path)
    } else {
        Err(anyhow!(
            "{} is missing; run `cargo build --workspace` with the same profile",
            path.display()
        ))
    }
}
