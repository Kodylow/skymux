//! `skymux connect --direct`: the relay-free accelerator, plus the small status endpoint the Mac app polls.

use crate::config::is_non_loopback_listen_addr;
use anyhow::{anyhow, Context, Result};
use skymux_client::direct::{run_direct_listeners, DirectAccelerator};
use skymux_client::pac::proxy_pac;
use skymux_client::SavedPages;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

const JSON: &str = "application/json";
const MAX_REQUEST_HEAD_BYTES: usize = 8 * 1024;
const MAX_STATUS_CONNS: usize = 32;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs Direct Mode until a listener fails.
///
/// Neither the proxies nor the status endpoint have authentication, so every address must be
/// loopback; otherwise anyone on the cabin Wi-Fi could use them.
pub(crate) async fn run_direct(
    socks_listen: String,
    http_listen: String,
    control_listen: Option<String>,
    saved_pages: Option<SavedPages>,
) -> Result<()> {
    let listens = [
        ("--socks-listen", Some(&socks_listen)),
        ("--http-listen", Some(&http_listen)),
        ("--control-listen", control_listen.as_ref()),
    ];
    for (flag, addr) in listens {
        if let Some(addr) = addr.filter(|a| is_non_loopback_listen_addr(a)) {
            return Err(anyhow!(
                "{flag} {addr} would let other people on this network use your connection. \
                 Use a 127.0.0.1 address"
            ));
        }
    }

    let accel = Arc::new(DirectAccelerator::new());
    let status = match control_listen {
        Some(addr) => {
            let listener = TcpListener::bind(&addr)
                .await
                .with_context(|| format!("can't listen on --control-listen {addr}"))?;
            let http_port = http_listen
                .rsplit_once(':')
                .and_then(|(_, port)| port.parse().ok())
                .with_context(|| format!("--http-listen {http_listen} needs a port"))?;
            Some(serve_status(listener, accel.clone(), http_port))
        }
        None => None,
    };
    let proxies = run_direct_listeners(accel, socks_listen, http_listen, saved_pages);
    match status {
        Some(status) => tokio::select! {
            res = proxies => res,
            () = status => Ok(()),
        },
        None => proxies.await,
    }
}

async fn serve_status(listener: TcpListener, accel: Arc<DirectAccelerator>, http_port: u16) {
    let conns = Arc::new(Semaphore::new(MAX_STATUS_CONNS));
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            // For example, out of file descriptors: back off instead of spinning.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let Ok(permit) = conns.clone().try_acquire_owned() else {
            continue;
        };
        let accel = accel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = tokio::time::timeout(REQUEST_TIMEOUT, answer(stream, &accel, http_port)).await;
        });
    }
}

async fn answer(
    mut stream: TcpStream,
    accel: &DirectAccelerator,
    http_port: u16,
) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).await?;
        if n == 0 || head.len() + n > MAX_REQUEST_HEAD_BYTES {
            return Ok(());
        }
        head.extend_from_slice(&chunk[..n]);
    }
    let (status, content_type, body) = respond(&String::from_utf8_lossy(&head), accel, http_port);
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.shutdown().await
}

type Answer = (&'static str, &'static str, String);

fn respond(head: &str, accel: &DirectAccelerator, http_port: u16) -> Answer {
    let refuse = |status| (status, JSON, "{\"ok\":false}".to_string());
    let ok = |body: serde_json::Value| ("200 OK", JSON, body.to_string());

    let mut lines = head.lines();
    let mut request = lines.next().unwrap_or_default().split_whitespace();
    let method = request.next().unwrap_or_default();
    let path = request.next().unwrap_or_default();
    let host = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.trim())
        .unwrap_or_default();

    // A web page can point its own name at 127.0.0.1 to read local services; its Host gives it away.
    let has_port = host
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok());
    let host_with_port = if has_port {
        host.to_string()
    } else {
        format!("{host}:80")
    };
    if is_non_loopback_listen_addr(&host_with_port) {
        return refuse("403 Forbidden");
    }
    if method != "GET" {
        return refuse("405 Method Not Allowed");
    }
    match path.split('?').next().unwrap_or_default() {
        "/status" => {
            let mut metrics = serde_json::json!(accel.metrics());
            // The apps decode one status shape for both modes. Direct Mode has no carriers to evict.
            metrics["blackhole_evictions"] = 0.into();
            ok(metrics)
        }
        "/health" => ok(serde_json::json!({ "ok": true, "mode": "direct" })),
        "/diagnostics/bundle" => ok(accel.diagnostic_bundle()),
        "/proxy.pac" => (
            "200 OK",
            "application/x-ns-proxy-autoconfig",
            proxy_pac("127.0.0.1", http_port),
        ),
        _ => refuse("404 Not Found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(path: &str, host: &str) -> (&'static str, String) {
        let (status, _, body) = respond(
            &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n"),
            &DirectAccelerator::new(),
            8080,
        );
        (status, body)
    }

    #[test]
    fn status_has_every_field_the_mac_app_decodes() {
        let (status, body) = get("/status", "127.0.0.1:19840");
        assert_eq!(status, "200 OK");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        // Non-optional fields of `PoolStatus` in SkyMuxMenuBarApp.swift.
        for field in [
            "live_carriers",
            "target_carriers",
            "avg_rtt_ms",
            "total_streams_opened",
            "blackhole_evictions",
            "hedged_failovers",
        ] {
            assert!(json[field].is_number(), "missing {field} in {body}");
        }
    }

    #[test]
    fn proxy_pac_points_at_the_http_proxy_and_falls_back_to_direct() {
        let (status, body) = get("/proxy.pac", "127.0.0.1:19840");
        assert_eq!(status, "200 OK");
        assert!(body.contains("PROXY 127.0.0.1:8080; DIRECT"), "{body}");
    }

    #[test]
    fn status_refuses_hosts_that_are_not_this_computer() {
        for ok in [
            "127.0.0.1:19840",
            "localhost:19840",
            "localhost",
            "[::1]:19840",
        ] {
            assert_eq!(get("/health", ok).0, "200 OK", "{ok}");
        }
        for bad in [
            "evil.example",
            "evil.example:19840",
            "192.168.1.4:19840",
            "",
        ] {
            assert_eq!(get("/status", bad).0, "403 Forbidden", "{bad}");
        }
    }

    #[tokio::test]
    async fn refuses_to_listen_beyond_this_computer() {
        let loopback = || "127.0.0.1:0".to_string();
        let open = || "0.0.0.0:0".to_string();
        for (socks, http, control) in [
            (open(), loopback(), None),
            (loopback(), open(), None),
            (loopback(), loopback(), Some(open())),
        ] {
            let err = run_direct(socks, http, control, None).await.unwrap_err();
            assert!(err.to_string().contains("127.0.0.1"), "{err}");
        }
    }
}
