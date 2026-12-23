//! Runs on the server around an enclave and connects it to the world, because an enclave has no
//! network of its own. It carries only TLS that it has no key for: from devices to the enclave, and
//! from the enclave to websites.

use crate::dns::DnsCache;
use crate::edge::select_allowed_addr;
use crate::origin::connect_first;
use crate::vsock::{self, INTERNET_PORT, PAGES_PORT};
use anyhow::{ensure, Context, Result};
use skymux_net::{tune_tcp_stream, EgressPolicy};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{copy, split, AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_vsock::{VsockAddr, VsockStream};
use tracing::{debug, info};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(6);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// How long one end may keep a connection after the other has closed it. A website that never closes
/// could otherwise use up all of them.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
/// In each direction, so that neither can use up what the other needs.
const MAX_CONNECTIONS: usize = 4096;

/// Which enclave to connect, and to what.
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// The enclave's number on this server, as `nitro-cli` shows it.
    pub enclave_cid: u32,
    /// Where devices or their relay reach the enclave.
    pub listen_addr: String,
    /// What the enclave may reach. The enclave loads whatever pages people ask for, so without a
    /// limit they could reach this server's own network.
    pub egress_policy: EgressPolicy,
}

pub async fn run_bridge(config: BridgeConfig) -> Result<()> {
    let to_enclave = TcpListener::bind(&config.listen_addr)
        .await
        .with_context(|| format!("cannot listen on {}", config.listen_addr))?;
    let from_enclave = vsock::listen(INTERNET_PORT)?;
    info!(
        listen = %to_enclave.local_addr()?,
        enclave = config.enclave_cid,
        "the bridge to the enclave is open"
    );

    let cid = config.enclave_cid;
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let inward = async {
        loop {
            let slot = slots.clone().acquire_owned().await?;
            match to_enclave.accept().await {
                Ok((device, _)) => carry(slot, let_in(device, cid)),
                Err(e) => pause_after(&e).await,
            }
        }
    };
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let policy = Arc::new(config.egress_policy);
    // Remembers no site names.
    let dns = Arc::new(DnsCache::new(0, 0));
    let outward = async {
        loop {
            let slot = slots.clone().acquire_owned().await?;
            match from_enclave.accept().await {
                // Another program or enclave on this server does not get to use the bridge.
                Ok((_, peer)) if peer.cid() != cid => {}
                Ok((enclave, _)) => {
                    let (policy, dns) = (policy.clone(), dns.clone());
                    carry(slot, async move { let_out(enclave, &policy, &dns).await });
                }
                Err(e) => pause_after(&e).await,
            }
        }
    };
    tokio::select! { ended = inward => ended, ended = outward => ended }
}

fn carry(slot: impl Send + 'static, work: impl Future<Output = Result<()>> + Send + 'static) {
    tokio::spawn(async move {
        let _slot = slot;
        if let Err(e) = work.await {
            debug!(error = %e, "connection ended");
        }
    });
}

async fn pause_after(error: &std::io::Error) {
    debug!(%error, "accept failed");
    tokio::time::sleep(Duration::from_millis(50)).await;
}

async fn let_in(device: TcpStream, enclave_cid: u32) -> Result<()> {
    let _ = tune_tcp_stream(&device, None);
    let connecting = VsockStream::connect(VsockAddr::new(enclave_cid, PAGES_PORT));
    let enclave = tokio::time::timeout(CONNECT_TIMEOUT, connecting)
        .await?
        .context("the enclave does not answer")?;
    carry_bytes(device, enclave).await
}

async fn let_out<S: AsyncRead + AsyncWrite + Unpin>(
    mut enclave: S,
    policy: &EgressPolicy,
    dns: &DnsCache,
) -> Result<()> {
    let request = tokio::time::timeout(REQUEST_TIMEOUT, vsock::read_request(&mut enclave));
    let (host, port) = request.await??;
    let connected = connect(&host, port, policy, dns).await;
    vsock::answer(&mut enclave, connected.is_ok()).await?;
    carry_bytes(enclave, connected?).await
}

/// Both ways, until both ends have closed or one has for `CLOSE_TIMEOUT`.
async fn carry_bytes(a: impl AsyncRead + AsyncWrite, b: impl AsyncRead + AsyncWrite) -> Result<()> {
    let ((mut from_a, mut to_a), (mut from_b, mut to_b)) = (split(a), split(b));
    let there = async {
        copy(&mut from_a, &mut to_b).await?;
        to_b.shutdown().await
    };
    let back = async {
        copy(&mut from_b, &mut to_a).await?;
        to_a.shutdown().await
    };
    tokio::pin!(there, back);
    tokio::select! {
        ended = &mut there => {
            ended?;
            tokio::time::timeout(CLOSE_TIMEOUT, back).await??;
        }
        ended = &mut back => {
            ended?;
            tokio::time::timeout(CLOSE_TIMEOUT, there).await??;
        }
    }
    Ok(())
}

async fn connect(
    host: &str,
    port: u16,
    policy: &EgressPolicy,
    dns: &DnsCache,
) -> Result<TcpStream> {
    ensure!(!host.is_empty(), "no host");
    let addrs = tokio::time::timeout(RESOLVE_TIMEOUT, dns.resolve(host, port)).await??;
    select_allowed_addr(&addrs, policy)?;
    let (website, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect_first(&addrs)).await??;
    let _ = website.set_nodelay(true);
    Ok(website)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    /// What the enclave gets back when it asks for `host` at the address of a website that echoes.
    async fn asked_for(host: &str, policy: EgressPolicy) -> (Vec<u8>, bool) {
        let website = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = website.local_addr().unwrap().port();
        let visited = tokio::spawn(async move {
            let (mut visitor, _) = website.accept().await.unwrap();
            let (mut rd, mut wr) = visitor.split();
            tokio::io::copy(&mut rd, &mut wr).await.unwrap();
        });
        let (mut enclave, bridge): (DuplexStream, _) = tokio::io::duplex(1024);
        tokio::spawn(async move { let_out(bridge, &policy, &DnsCache::new(0, 0)).await });
        let mut request = vec![host.len() as u8];
        request.extend_from_slice(host.as_bytes());
        request.extend_from_slice(&port.to_le_bytes());
        request.extend_from_slice(b"hello");
        enclave.write_all(&request).await.unwrap();
        enclave.shutdown().await.unwrap();
        let mut answer = Vec::new();
        enclave.read_to_end(&mut answer).await.unwrap();
        let was_visited = visited.is_finished();
        visited.abort();
        (answer, was_visited)
    }

    #[tokio::test]
    async fn the_enclave_reaches_a_website_by_name_and_both_ends_can_close() {
        let policy = EgressPolicy {
            allow_loopback: true,
            ..Default::default()
        };
        let policy = EgressPolicy {
            allowed_ports: None,
            ..policy
        };
        let (answer, _) = asked_for("localhost", policy).await;
        assert_eq!(answer, b"\x01hello");
    }

    #[tokio::test]
    async fn the_enclave_does_not_reach_the_servers_own_network() {
        for host in ["localhost", "127.0.0.1", "::1", ""] {
            let policy = EgressPolicy {
                allowed_ports: None,
                ..Default::default()
            };
            let (answer, was_visited) = asked_for(host, policy).await;
            assert_eq!(answer, b"\x00", "{host}");
            assert!(!was_visited, "{host}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_website_that_never_closes_does_not_keep_a_connection() {
        let (enclave, bridge) = tokio::io::duplex(1024);
        let (to_website, website) = tokio::io::duplex(1024);
        let carrying = tokio::spawn(carry_bytes(bridge, to_website));
        drop(enclave);
        let ended = tokio::time::timeout(CLOSE_TIMEOUT * 2, carrying).await;
        assert!(ended.is_ok(), "still carried");
        drop(website);
    }
}
