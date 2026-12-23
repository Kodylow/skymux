//! Relay addresses, and the few plain HTTP requests the command makes to a relay.

use anyhow::{anyhow, Result};
use serde::de::DeserializeOwned;
use skymux_proto::api::{Health, RELAY_SERVICE, TUNNEL_PATH};
use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

/// Several satellite round trips, plus retransmits.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// The address of a relay reached over HTTPS or WebSocket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelayUrl {
    tls: bool,
    host: String,
    port: u16,
    path: String,
}

impl RelayUrl {
    /// Accepts `https://`, `wss://`, `http://`, `ws://`, or a bare host, which means HTTPS.
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let (scheme, rest) = trimmed.split_once("://").unwrap_or(("https", trimmed));
        let tls = match scheme.to_ascii_lowercase().as_str() {
            "https" | "wss" => true,
            "http" | "ws" => false,
            _ => {
                return Err(anyhow!(
                    "{raw:?} isn't a relay address. Use one like https://relay.example.com"
                ))
            }
        };
        let invalid = || {
            anyhow!("{raw:?} isn't a valid relay address. Use one like https://relay.example.com")
        };
        let path_start = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(path_start);
        let path = tail.split(['?', '#']).next().unwrap_or_default();

        let (host, port) = match authority.strip_prefix('[') {
            Some(v6) => {
                let (host, after) = v6.split_once(']').ok_or_else(invalid)?;
                host.parse::<std::net::Ipv6Addr>().map_err(|_| invalid())?;
                match after {
                    "" => (host, None),
                    _ => (host, Some(after.strip_prefix(':').ok_or_else(invalid)?)),
                }
            }
            None => match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            },
        };
        let port = match port {
            Some(p) => p.parse().ok().filter(|p| *p != 0).ok_or_else(invalid)?,
            None if tls => 443,
            None => 80,
        };
        let host_ok = !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'));
        let path_ok = path.bytes().all(|b| b.is_ascii_graphic());
        if !host_ok || !path_ok {
            return Err(invalid());
        }
        Ok(Self {
            tls,
            host: host.to_ascii_lowercase(),
            port,
            path: path.trim_end_matches('/').to_string(),
        })
    }

    /// `host`, or `host:port` when the port isn't the usual one.
    pub(crate) fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == if self.tls { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    pub(crate) fn ws_path(&self) -> &str {
        if self.path.is_empty() {
            TUNNEL_PATH
        } else {
            &self.path
        }
    }

    pub(crate) fn with_ws_path(mut self, path: &str) -> Result<Self> {
        if !path.starts_with('/') || !path.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(anyhow!(
                "{} answered with an invalid path",
                self.authority()
            ));
        }
        self.path = path.to_string();
        Ok(self)
    }

    /// The WebSocket address the engine connects to.
    pub(crate) fn ws_url(&self) -> String {
        let scheme = if self.tls { "wss" } else { "ws" };
        format!("{scheme}://{}{}", self.authority(), self.ws_path())
    }

    pub(crate) fn is_loopback(&self) -> bool {
        self.host == "localhost" || self.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// Tokens and codes may only cross a network inside TLS.
    pub(crate) fn require_private(&self) -> Result<()> {
        if self.tls || self.is_loopback() {
            return Ok(());
        }
        Err(anyhow!(
            "refusing to send a token to {} without encryption. Use https://{}",
            self.authority(),
            self.host
        ))
    }
}

/// Why a request got no usable answer. Each message says what a person can do about it.
#[derive(Debug)]
pub(crate) enum HttpError {
    Lookup {
        host: String,
    },
    Refused {
        at: String,
    },
    Unreachable {
        at: String,
        cause: std::io::Error,
    },
    Timeout {
        at: String,
    },
    /// The certificate isn't the relay's, which on cabin Wi-Fi usually means a sign-in page.
    Certificate {
        at: String,
        cause: String,
    },
    Closed {
        at: String,
    },
    NotHttp {
        at: String,
    },
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lookup { host } => write!(
                f,
                "can't find {host}. Check the spelling, and that the Wi-Fi is signed in"
            ),
            Self::Refused { at } => {
                write!(
                    f,
                    "nothing is answering at {at}. Check that the relay is running"
                )
            }
            Self::Unreachable { at, cause } => write!(f, "can't reach {at}: {cause}"),
            Self::Timeout { at } => write!(
                f,
                "{at} took too long to answer. The Wi-Fi may need a sign-in, or may block it"
            ),
            Self::Certificate { at, cause } => write!(
                f,
                "the secure connection to {at} isn't trusted ({cause}). \
                 If this is public Wi-Fi, sign in to it first"
            ),
            Self::Closed { at } => write!(f, "{at} closed the connection without answering"),
            Self::NotHttp { at } => write!(f, "{at} didn't answer like a SkyMux relay"),
        }
    }
}

impl std::error::Error for HttpError {}

#[derive(Debug)]
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) body: String,
}

impl HttpResponse {
    pub(crate) fn json<T: DeserializeOwned>(&self) -> Option<T> {
        serde_json::from_str(self.body.trim()).ok()
    }
}

/// Sends one request and reads the answer. A `101` answer is returned without a body.
pub(crate) async fn send(
    url: &RelayUrl,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<HttpResponse, HttpError> {
    let at = url.authority();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {at}\r\n");
    for (name, value) in headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    if !headers
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case("connection"))
    {
        req.push_str("Connection: close\r\n");
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));

    let tcp = dial(url).await?;
    if url.tls {
        let tls = handshake(url, tcp).await?;
        exchange(tls, &req, at).await
    } else {
        exchange(tcp, &req, at).await
    }
}

async fn dial(url: &RelayUrl) -> Result<TcpStream, HttpError> {
    let at = url.authority();
    let timed_out = |_| HttpError::Timeout { at: at.clone() };
    let addrs: Vec<_> = tokio::time::timeout(
        STEP_TIMEOUT,
        tokio::net::lookup_host((url.host.as_str(), url.port)),
    )
    .await
    .map_err(timed_out)?
    .map_err(|_| HttpError::Lookup {
        host: url.host.clone(),
    })?
    .collect();
    tokio::time::timeout(STEP_TIMEOUT, TcpStream::connect(addrs.as_slice()))
        .await
        .map_err(timed_out)?
        .map_err(|cause| match cause.kind() {
            std::io::ErrorKind::ConnectionRefused => HttpError::Refused { at: at.clone() },
            _ => HttpError::Unreachable {
                at: at.clone(),
                cause,
            },
        })
}

async fn handshake(
    url: &RelayUrl,
    tcp: TcpStream,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, HttpError> {
    let at = url.authority();
    let not_trusted = |cause: String| HttpError::Certificate {
        at: at.clone(),
        cause,
    };
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| not_trusted(e.to_string()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let name = rustls_pki_types::ServerName::try_from(url.host.clone())
        .map_err(|e| not_trusted(e.to_string()))?;
    tokio::time::timeout(
        STEP_TIMEOUT,
        tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp),
    )
    .await
    .map_err(|_| HttpError::Timeout { at: at.clone() })?
    .map_err(|cause| {
        let is_tls = cause.get_ref().is_some_and(|e| e.is::<rustls::Error>());
        if is_tls {
            not_trusted(cause.to_string())
        } else {
            HttpError::Closed { at: at.clone() }
        }
    })
}

async fn exchange<S>(mut stream: S, req: &str, at: String) -> Result<HttpResponse, HttpError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut raw = Vec::new();
    let done = tokio::time::timeout(STEP_TIMEOUT, async {
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;
        let mut chunk = [0u8; 4096];
        while !is_complete(&raw) && raw.len() < MAX_RESPONSE_BYTES {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        Ok::<_, std::io::Error>(())
    })
    .await;
    if raw.is_empty() {
        return Err(match done {
            Err(_) => HttpError::Timeout { at },
            Ok(_) => HttpError::Closed { at },
        });
    }
    // Some servers drop the socket without a clean TLS close, so judge by what arrived.
    parse_response(&raw).ok_or(HttpError::NotHttp { at })
}

struct Head<'a> {
    status: u16,
    content_length: Option<usize>,
    chunked: bool,
    body: &'a [u8],
}

fn split_head(raw: &[u8]) -> Option<Head<'_>> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let text = std::str::from_utf8(&raw[..end]).ok()?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next()?;
    if !status_line.starts_with("HTTP/1.") {
        return None;
    }
    let mut head = Head {
        status: status_line.split(' ').nth(1)?.parse().ok()?,
        content_length: None,
        chunked: false,
        body: &raw[end + 4..],
    };
    for (name, value) in lines.filter_map(|l| l.split_once(':')) {
        if name.eq_ignore_ascii_case("content-length") {
            head.content_length = value.trim().parse().ok();
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            head.chunked = value.to_ascii_lowercase().contains("chunked");
        }
    }
    Some(head)
}

fn is_complete(raw: &[u8]) -> bool {
    split_head(raw).is_some_and(|h| {
        matches!(h.status, 101 | 204 | 304)
            || if h.chunked {
                h.body.ends_with(b"0\r\n\r\n")
            } else {
                h.content_length.is_some_and(|len| h.body.len() >= len)
            }
    })
}

fn parse_response(raw: &[u8]) -> Option<HttpResponse> {
    let head = split_head(raw)?;
    let body = if head.chunked {
        dechunk(head.body)
    } else {
        head.body.to_vec()
    };
    Some(HttpResponse {
        status: head.status,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// Joins the chunks a reverse proxy may split a body into. Stops at the first malformed one.
fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(eol) = raw.windows(2).position(|w| w == b"\r\n") {
        let size = std::str::from_utf8(&raw[..eol])
            .ok()
            .and_then(|line| line.split(';').next())
            .and_then(|hex| usize::from_str_radix(hex.trim(), 16).ok())
            .unwrap_or(0);
        let Some(chunk) = raw.get(eol + 2..).and_then(|rest| rest.get(..size)) else {
            break;
        };
        if size == 0 {
            break;
        }
        out.extend_from_slice(chunk);
        raw = raw.get(eol + 2 + size + 2..).unwrap_or_default();
    }
    out
}

/// What the relay thinks of a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenVerdict {
    Accepted,
    Rejected,
    /// Not a relay, or a relay that is failing.
    Unexpected(u16),
}

/// Offers the token the way the engine does, by asking to open a WebSocket.
pub(crate) async fn check_token(url: &RelayUrl, token: &str) -> Result<TokenVerdict, HttpError> {
    let bearer = format!("Bearer {token}");
    let resp = send(
        url,
        "GET",
        url.ws_path(),
        &[
            ("Connection", "Upgrade"),
            ("Upgrade", "websocket"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", "c2t5bXV4LWRvY3Rvci0wMQ=="),
            ("Authorization", &bearer),
        ],
        "",
    )
    .await?;
    Ok(match resp.status {
        101 => TokenVerdict::Accepted,
        401 | 403 => TokenVerdict::Rejected,
        other => TokenVerdict::Unexpected(other),
    })
}

/// Whether a `/health` answer came from a SkyMux relay.
pub(crate) fn is_relay_health(resp: &HttpResponse) -> bool {
    resp.status == 200
        && resp
            .json()
            .is_some_and(|health: Health| health.service == RELAY_SERVICE)
}

/// Rejects tokens that could not travel in a header.
pub(crate) fn validate_token(token: &str) -> Result<()> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(anyhow!(
            "that token has spaces or special characters in it. Copy it again"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_addresses_accept_every_form_people_paste() {
        for (raw, ws) in [
            ("relay.example.com", "wss://relay.example.com/mux"),
            ("https://relay.example.com/", "wss://relay.example.com/mux"),
            ("WSS://Relay.Example.com/mux", "wss://relay.example.com/mux"),
            ("relay.example.com:8443", "wss://relay.example.com:8443/mux"),
            ("wss://r.example/custom?x=1", "wss://r.example/custom"),
            ("http://127.0.0.1:8080", "ws://127.0.0.1:8080/mux"),
            ("ws://[::1]:8080/mux", "ws://[::1]:8080/mux"),
        ] {
            assert_eq!(RelayUrl::parse(raw).unwrap().ws_url(), ws, "{raw}");
        }
        for bad in [
            "",
            "ftp://x",
            "https://",
            "a b",
            "x:0",
            "x:99999",
            "u@h",
            "[::1",
            "h\r\nX: y",
        ] {
            assert!(RelayUrl::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn tokens_only_travel_unencrypted_on_this_computer() {
        for ok in [
            "https://r.example",
            "http://localhost:1",
            "ws://[::1]:1",
            "ws://127.0.0.1:1",
        ] {
            assert!(
                RelayUrl::parse(ok).unwrap().require_private().is_ok(),
                "{ok}"
            );
        }
        assert!(RelayUrl::parse("ws://r.example")
            .unwrap()
            .require_private()
            .is_err());
    }

    #[test]
    fn responses_parse_whole_chunked_and_upgrade() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi";
        assert!(is_complete(plain));
        assert_eq!(parse_response(plain).unwrap().body, "hi");

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n3\r\n\":1\r\n1\r\n}\r\n0\r\n\r\n";
        assert!(is_complete(chunked));
        assert_eq!(
            parse_response(chunked)
                .unwrap()
                .json::<serde_json::Value>()
                .unwrap()["a"],
            1
        );

        assert!(is_complete(b"HTTP/1.1 101 Switching Protocols\r\n\r\n"));
        assert!(!is_complete(
            b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nhi"
        ));
        assert!(parse_response(b"SSH-2.0-OpenSSH\r\n\r\n").is_none());
        // A chunk that claims more than arrived must not panic.
        assert!(dechunk(b"ffffffffffffffff\r\nx").is_empty());
    }
}
