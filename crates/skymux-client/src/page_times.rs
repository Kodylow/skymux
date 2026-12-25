//! How long a small page takes to start with and without SkyMux, for the phone test.

use crate::recorder::measure::millis;
use crate::recorder::speed::{header, parse_status};
use crate::recorder::targets::PUBLIC_TLS;
use anyhow::{bail, ensure, Context, Result};
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use serde::Serialize;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

/// Reached by address, so that no name lookup counts, and on the one port every relay carries.
const PAGE_AT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443);
const PAGE_PATH: &str = "/cdn-cgi/trace";
const MAX_PAGE_BYTES: u64 = 64 * 1024;
const MAX_ROUNDS: u32 = 5;
const GIVE_UP: Duration = Duration::from_secs(10);
const GIVE_UP_ON_ALL: Duration = Duration::from_secs(30);

/// The middle time of all loads, in milliseconds.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct PageTimes {
    pub without_ms: f64,
    pub with_ms: f64,
}

/// Load the page `rounds` times straight from the network and through the SOCKS proxy at `socks`,
/// in turns. One failed load ends it, because the times would then prove nothing.
pub(crate) async fn compare(socks: SocketAddr, rounds: u32) -> Result<PageTimes> {
    timeout(
        GIVE_UP_ON_ALL,
        compare_at(PAGE_AT, &PUBLIC_TLS, socks, rounds),
    )
    .await
    .context("the pages took too long")?
}

async fn compare_at(
    page: SocketAddr,
    tls: &Arc<ClientConfig>,
    socks: SocketAddr,
    rounds: u32,
) -> Result<PageTimes> {
    let (mut without, mut with) = (Vec::new(), Vec::new());
    for _ in 0..rounds.clamp(1, MAX_ROUNDS) {
        without.push(time_load(page, tls, None).await.context("without SkyMux")?);
        with.push(
            time_load(page, tls, Some(socks))
                .await
                .context("with SkyMux")?,
        );
    }
    Ok(PageTimes {
        without_ms: middle(without),
        with_ms: middle(with),
    })
}

fn middle(mut times: Vec<f64>) -> f64 {
    times.sort_by(f64::total_cmp);
    times[times.len() / 2]
}

async fn time_load(
    page: SocketAddr,
    tls: &Arc<ClientConfig>,
    socks: Option<SocketAddr>,
) -> Result<f64> {
    let started = Instant::now();
    timeout(GIVE_UP, load(page, tls, socks))
        .await
        .context("the page took too long")??;
    Ok(millis(started.elapsed()))
}

async fn load(page: SocketAddr, tls: &Arc<ClientConfig>, socks: Option<SocketAddr>) -> Result<()> {
    let mut tcp = TcpStream::connect(socks.unwrap_or(page)).await?;
    tcp.set_nodelay(true)?;
    if socks.is_some() {
        connect_through_socks(&mut tcp, page).await?;
    }
    let name = ServerName::IpAddress(page.ip().into());
    let mut stream = TlsConnector::from(tls.clone()).connect(name, tcp).await?;
    let request = format!("GET {PAGE_PATH} HTTP/1.1\r\nHost: {page}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    read_page(&mut stream).await
}

async fn connect_through_socks(tcp: &mut TcpStream, page: SocketAddr) -> Result<()> {
    let IpAddr::V4(address) = page.ip() else {
        bail!("the page has an IPv4 address");
    };
    tcp.write_all(&[5, 1, 0]).await?;
    let mut chosen = [0; 2];
    tcp.read_exact(&mut chosen).await?;
    ensure!(chosen == [5, 0], "the proxy refused the greeting");
    let mut request = vec![5, 1, 0, 1];
    request.extend(address.octets());
    request.extend(page.port().to_be_bytes());
    tcp.write_all(&request).await?;
    let mut reply = [0; 10];
    tcp.read_exact(&mut reply).await?;
    ensure!(reply[1] == 0, "the proxy answered {}", reply[1]);
    Ok(())
}

/// Succeeds only for a whole page. A relay that refuses an address just closes the connection,
/// which would otherwise look like a very fast page.
async fn read_page(stream: &mut (impl AsyncRead + Unpin)) -> Result<()> {
    let mut page = Vec::new();
    // Many servers close without ending TLS first. That is fine when the page says how long it is,
    // and otherwise leaves no way to tell a whole page from a cut one.
    let cut_off = match stream.take(MAX_PAGE_BYTES).read_to_end(&mut page).await {
        Ok(_) => false,
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => true,
        Err(e) => return Err(e.into()),
    };
    let head_end = page.windows(4).position(|w| w == b"\r\n\r\n");
    let head_end = head_end.context("the connection closed without an answer")?;
    let (head, body) = (
        String::from_utf8_lossy(&page[..head_end]),
        &page[head_end + 4..],
    );
    ensure!(
        parse_status(&head) == Some(200),
        "the page did not answer 200"
    );
    let whole = if header(&head, "transfer-encoding").is_some_and(|v| v.ends_with("chunked")) {
        body.ends_with(b"0\r\n\r\n")
    } else if let Some(length) = header(&head, "content-length") {
        length.parse() == Ok(body.len())
    } else {
        !cut_off
    };
    ensure!(whole && !body.is_empty(), "the page ended early");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::targets::full_handshake_config;
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    use rustls::{RootCertStore, ServerConfig};
    use skymux_net::{build_https_server_tls_config, generate_mtls_pki};
    use tokio::net::TcpListener;

    /// Serves `reply` over TLS, and a SOCKS proxy that reaches it with `answer`.
    async fn serve(
        (server_tls, trusted): &(Arc<ServerConfig>, Arc<ClientConfig>),
        reply: &'static str,
        clean_close: bool,
        answer: u8,
    ) -> (Result<PageTimes>, bool) {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let page = origin.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(server_tls.clone());
        tokio::spawn(async move {
            while let Ok((tcp, _)) = origin.accept().await {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    continue;
                };
                let _ = tls.read(&mut [0; 1024]).await;
                tls.write_all(reply.as_bytes()).await.unwrap();
                tls.flush().await.unwrap();
                if clean_close {
                    tls.shutdown().await.unwrap();
                }
            }
        });
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks = proxy.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut app, _)) = proxy.accept().await {
                app.read_exact(&mut [0; 3]).await.unwrap();
                app.write_all(&[5, 0]).await.unwrap();
                app.read_exact(&mut [0; 10]).await.unwrap();
                app.write_all(&[5, answer, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();
                if answer == 0 {
                    let mut site = TcpStream::connect(page).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut app, &mut site).await;
                }
            }
        });
        let stranger = compare_at(page, &PUBLIC_TLS, socks, 1).await.is_err();
        (compare_at(page, trusted, socks, 3).await, stranger)
    }

    #[tokio::test]
    async fn only_whole_pages_give_a_time() {
        let dir = std::env::temp_dir().join(format!("skymux-page-times-{}", std::process::id()));
        generate_mtls_pki(&dir, &["127.0.0.1".to_string()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_file(dir.join("ca.crt")).unwrap())
            .unwrap();
        let tls = (
            build_https_server_tls_config(&dir.join("relay.crt"), &dir.join("relay.key")).unwrap(),
            Arc::new(full_handshake_config(roots)),
        );
        std::fs::remove_dir_all(&dir).unwrap();
        const SIZED: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        const UNSIZED: &str = "HTTP/1.1 200 OK\r\n\r\nok";
        const CHUNKED: &str =
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n";
        for (reply, clean_close, answer, works) in [
            (SIZED, true, 0, true),
            (SIZED, false, 0, true),
            (CHUNKED, false, 0, true),
            (UNSIZED, true, 0, true),
            (UNSIZED, false, 0, false),
            (SIZED, true, 5, false),
            ("", true, 0, false),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                true,
                0,
                false,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nok",
                true,
                0,
                false,
            ),
            (
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\n\r\nno",
                true,
                0,
                false,
            ),
        ] {
            let (times, stranger_refused) = serve(&tls, reply, clean_close, answer).await;
            assert_eq!(
                times.is_ok(),
                works,
                "{reply:?} {clean_close} {answer}: {times:?}"
            );
            assert!(
                stranger_refused,
                "an unknown certificate must not be trusted"
            );
            if let Ok(times) = times {
                assert!(times.without_ms > 0.0 && times.with_ms > 0.0);
            }
        }
    }
}
