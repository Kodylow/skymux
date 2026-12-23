//! One HTTP request over an open connection, and what counts as a good answer.

use crate::config::MAX_PROBE_RESPONSE_BYTES;
use crate::probe::url::ParsedProbeUrl;
use crate::probe::{remaining_timeout, ProbeError};
use rustls::{ClientConfig, RootCertStore};
use skymux_proto::parse_server_name;
use std::io::ErrorKind;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// Trusts the public certificate authorities, like a browser. Each fetch makes a full handshake:
/// a resumed one would let whichever side runs second start ahead.
pub(super) static PUBLIC_TLS: LazyLock<Arc<ClientConfig>> = LazyLock::new(|| {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Arc::new(full_handshake_config(roots))
});

pub(super) fn full_handshake_config(roots: RootCertStore) -> ClientConfig {
    let mut cfg =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
    cfg.resumption = rustls::client::Resumption::disabled();
    cfg
}

/// Fetch `url` over a connection that already reaches its server, adding TLS for https.
pub(super) async fn fetch(
    stream: TcpStream,
    url: &ParsedProbeUrl,
    tls: &Arc<ClientConfig>,
    deadline: Instant,
) -> std::result::Result<ProbeResponse, ProbeError> {
    if !url.https {
        return get(stream, url, deadline).await;
    }
    let name = parse_server_name(&url.host)
        .map_err(|e| ProbeError::BadRequest(format!("invalid host in probe url: {e}")))?;
    let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
    let connecting = TlsConnector::from(tls.clone()).connect(name, stream);
    let stream = tokio::time::timeout(wait, connecting)
        .await
        .map_err(|_| ProbeError::Timeout("probe TLS handshake timed out".to_string()))?
        .map_err(|e| ProbeError::Internal(format!("probe TLS handshake failed: {e}")))?;
    get(stream, url, deadline).await
}

async fn get(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    url: &ParsedProbeUrl,
    deadline: Instant,
) -> std::result::Result<ProbeResponse, ProbeError> {
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        url.path,
        url.host_header()
    );
    let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
    let sending = async {
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await
    };
    tokio::time::timeout(wait, sending)
        .await
        .map_err(|_| ProbeError::Timeout("probe write timed out".to_string()))?
        .map_err(|e| ProbeError::Internal(format!("probe write failed: {e}")))?;
    read_http_probe_response(&mut stream, deadline).await
}

pub(super) struct ProbeResponse {
    pub(super) bytes: usize,
    pub(super) status: Option<u16>,
    pub(super) location: Option<String>,
    pub(super) relay_policy_blocked: bool,
    pub(super) complete: bool,
}

impl ProbeResponse {
    /// Bytes received, but only for a whole 200 response. A relay that refuses a destination
    /// just closes the stream, which would otherwise look like a very fast page.
    pub(super) fn require_success(&self) -> std::result::Result<usize, ProbeError> {
        match self.status {
            None if self.bytes == 0 => Err(ProbeError::Internal(
                "connection closed without a response".to_string(),
            )),
            None => Err(ProbeError::Internal("malformed response".to_string())),
            Some(200) if self.complete => Ok(self.bytes),
            Some(200) => Err(ProbeError::Internal(
                "response ended before it was complete".to_string(),
            )),
            Some(code) => Err(ProbeError::Internal(format!(
                "unexpected HTTP status {code}"
            ))),
        }
    }
}

/// Whether a response that ended with the connection holds all it promised. `head` is the start
/// of the response, `tail` its last bytes, `total` its full size, and `cut_off` says that TLS
/// ended without a proper close.
fn is_complete_response(head: &[u8], tail: &[u8], total: usize, cut_off: bool) -> bool {
    let Some(header_end) = head.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let body_len = total - (header_end + 4);
    let text = String::from_utf8_lossy(&head[..header_end]);
    let header = |name: &str| {
        text.lines()
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    };
    if header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().ends_with("chunked")) {
        return tail.ends_with(b"0\r\n\r\n");
    }
    match header("content-length") {
        Some(v) => v.parse() == Ok(body_len),
        None => !cut_off,
    }
}

fn parse_http_status_and_location(head: &[u8]) -> (Option<u16>, Option<String>, bool) {
    let header_end = head
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(head.len());
    let text = String::from_utf8_lossy(&head[..header_end]);
    let mut lines = text.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    let mut location = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("location") {
                location = Some(v.trim().to_string());
                break;
            }
        }
    }
    let body_preview = if header_end + 4 <= head.len() {
        String::from_utf8_lossy(&head[header_end + 4..])
    } else {
        std::borrow::Cow::Borrowed("")
    };
    let relay_policy_blocked =
        status == Some(403) && body_preview.contains("blocked by relay SSRF egress policy");
    (status, location, relay_policy_blocked)
}

pub(super) async fn read_http_probe_response(
    s: &mut (impl AsyncRead + Unpin),
    deadline: Instant,
) -> std::result::Result<ProbeResponse, ProbeError> {
    let mut buf = vec![0u8; 32 * 1024];
    let mut tail = Vec::new();
    let mut cut_off = false;
    let mut head_capture = Vec::with_capacity(4096);
    let mut total = 0usize;
    loop {
        let wait = remaining_timeout(deadline, Duration::from_secs(8))?;
        let n = match tokio::time::timeout(wait, s.read(&mut buf)).await {
            Err(_) => return Err(ProbeError::Timeout("probe read timed out".to_string())),
            Ok(Ok(n)) => n,
            // Many servers close without ending TLS first. That is fine when the response says
            // how long it is, and otherwise leaves no way to tell a whole page from a cut one.
            Ok(Err(e)) if e.kind() == ErrorKind::UnexpectedEof => {
                cut_off = true;
                0
            }
            Ok(Err(e)) => return Err(ProbeError::Internal(format!("probe read failed: {e}"))),
        };
        if n == 0 {
            break;
        }
        if head_capture.len() < 16 * 1024 {
            let take = (16 * 1024 - head_capture.len()).min(n);
            head_capture.extend_from_slice(&buf[..take]);
        }
        tail.extend_from_slice(&buf[n.saturating_sub(5)..n]);
        tail.drain(..tail.len().saturating_sub(5));
        total = total.saturating_add(n);
        if total > MAX_PROBE_RESPONSE_BYTES {
            return Err(ProbeError::Internal(format!(
                "probe response exceeded limit ({MAX_PROBE_RESPONSE_BYTES} bytes)"
            )));
        }
    }
    let (status, location, relay_policy_blocked) = parse_http_status_and_location(&head_capture);
    Ok(ProbeResponse {
        bytes: total,
        status,
        location,
        relay_policy_blocked,
        complete: is_complete_response(&head_capture, &tail, total, cut_off),
    })
}
