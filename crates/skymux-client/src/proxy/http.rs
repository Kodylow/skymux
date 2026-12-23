//! The HTTP proxy, for both modes: `CONNECT` tunnels and plain `http://` requests.

use crate::auth::ProxyAuth;
use crate::proxy::express::{self, LocalPages, LocalRequest};
use crate::proxy::{read_proxy_head, Route};
use crate::saved::SavedPages;
use anyhow::{anyhow, Result};
use std::sync::Arc;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

pub(crate) const PROXY_AUTH_REQUIRED: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"SkyMux Proxy\"\r\nContent-Length: 30\r\nConnection: close\r\n\r\nProxy authentication required\n";
pub(crate) const BAD_GATEWAY: &[u8] =
    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const BAD_REQUEST: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const CONNECTED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

/// An app's connection to the proxy. The reader may already hold bytes past the request head.
pub(crate) struct HttpClient {
    pub(crate) reader: BufReader<OwnedReadHalf>,
    pub(crate) writer: OwnedWriteHalf,
}

impl HttpClient {
    /// The whole socket again, and the bytes read from it that nobody has used yet.
    pub(crate) fn into_parts(self) -> Result<(TcpStream, Vec<u8>)> {
        let early = self.reader.buffer().to_vec();
        Ok((self.reader.into_inner().reunite(self.writer)?, early))
    }
}

pub(crate) async fn handle_http<R: Route>(
    local: TcpStream,
    route: Arc<R>,
    proxy_auth: Option<Arc<ProxyAuth>>,
    saved: Option<SavedPages>,
) -> Result<()> {
    let (rd, writer) = local.into_split();
    let reader = BufReader::new(rd);
    let mut client = HttpClient { reader, writer };
    let (req_line, headers) = match read_proxy_head(&mut client.reader).await {
        Ok(Some(head)) => head,
        Ok(None) => return Ok(()),
        Err(e) => {
            if let Some(resp) = e.http_error_response() {
                let _ = client.writer.write_all(resp).await;
            }
            return Err(e.into());
        }
    };
    if let Some(auth) = proxy_auth {
        if !auth.verify_http_proxy_authorization(&headers) {
            let _ = client.writer.write_all(PROXY_AUTH_REQUIRED).await;
            return Err(anyhow!("http proxy authentication failed"));
        }
    }

    let mut words = req_line.split_whitespace();
    if let (Some(method), Some(target), Some(_)) = (words.next(), words.next(), words.next()) {
        if method.eq_ignore_ascii_case("CONNECT") {
            let (host, port) = parse_host_port(target, 443)?;
            let conn = dial(&route, &mut client, &host, port).await?;
            client.writer.write_all(CONNECTED).await?;
            let (local, early) = client.into_parts()?;
            return route.tunnel(local, early, conn, &host, port).await;
        }
        let pages = LocalPages {
            pool: route.express_pool(),
            saved: saved.as_ref(),
        };
        let can_answer = pages.pool.is_some() || pages.saved.is_some();
        let for_us = express::is_for_us(target, &headers, client.writer.local_addr()?);
        if can_answer && for_us && matches!(method, "GET" | "POST") {
            let (local, early) = client.into_parts()?;
            let headers = &headers;
            let request = LocalRequest {
                method,
                target,
                headers,
                early,
            };
            return pages.serve(local, request).await;
        }
    }
    let request = match PlainRequest::parse(&req_line, &headers) {
        Ok(request) => request,
        Err(e) => {
            let _ = client.writer.write_all(BAD_REQUEST).await;
            return Err(e);
        }
    };
    let conn = dial(&route, &mut client, &request.host, request.port).await?;
    route.plain_http(client, request, conn).await
}

/// Dial through `route`, telling the app if that fails.
pub(crate) async fn dial<R: Route>(
    route: &Arc<R>,
    client: &mut HttpClient,
    host: &str,
    port: u16,
) -> Result<R::Conn> {
    match route.dial(host, port).await {
        Ok(conn) => Ok(conn),
        Err(e) => {
            let _ = client.writer.write_all(BAD_GATEWAY).await;
            Err(e)
        }
    }
}

pub(crate) enum Body {
    Length(u64),
    /// Chunked or upgraded: not worth parsing, so the connection carries nothing after it.
    UntilClose,
}

/// A plain-HTTP proxy request (`GET http://host/path`), to be rewritten for the server itself.
pub(crate) struct PlainRequest {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) body: Body,
    /// The request line and the headers to pass on, without `Connection`.
    head: String,
    connection: String,
    upgrade: bool,
}

impl PlainRequest {
    pub(crate) fn parse(req_line: &str, headers: &[String]) -> Result<Self> {
        let mut words = req_line.split_whitespace();
        let (Some(method), Some(target), Some(version)) =
            (words.next(), words.next(), words.next())
        else {
            return Err(anyhow!("malformed HTTP proxy request"));
        };
        let is_absolute = target
            .get(..7)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"));
        let (authority, path) = if is_absolute {
            let rest = &target[7..];
            rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()))
        } else if target.starts_with('/') {
            let host = headers
                .iter()
                .filter_map(|h| h.split_once(':'))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("host"))
                .ok_or_else(|| anyhow!("HTTP proxy request names no host"))?;
            (host.1, target)
        } else {
            return Err(anyhow!("unsupported HTTP proxy target"));
        };
        let (host, port) = parse_host_port(authority, 80)?;
        if host.is_empty() {
            return Err(anyhow!("HTTP proxy request names no host"));
        }
        let slash = if path.starts_with('/') { "" } else { "/" };

        let mut request = Self {
            host: host.to_ascii_lowercase(),
            port,
            body: Body::Length(0),
            head: format!("{method} {slash}{path} {version}\r\n"),
            connection: String::new(),
            upgrade: false,
        };
        for h in headers {
            let (name, value) = h.split_once(':').unwrap_or((h, ""));
            match name.trim().to_ascii_lowercase().as_str() {
                "keep-alive" => continue,
                name if name.starts_with("proxy-") => continue,
                "connection" => {
                    request.connection.push_str(h);
                    continue;
                }
                "transfer-encoding" => request.body = Body::UntilClose,
                "upgrade" => request.upgrade = true,
                "content-length" => {
                    if let Body::Length(_) = request.body {
                        request.body = Body::Length(value.trim().parse()?);
                    }
                }
                _ => {}
            }
            request.head.push_str(h);
        }
        if request.upgrade {
            request.body = Body::UntilClose;
        }
        Ok(request)
    }

    /// The head to send to the server. `last` asks it to close the connection after answering.
    pub(crate) fn head(&self, last: bool) -> String {
        let last = last || matches!(self.body, Body::UntilClose);
        let connection = if last && !self.upgrade {
            "Connection: close\r\n"
        } else {
            &self.connection
        };
        format!("{}{connection}\r\n", self.head)
    }
}

fn parse_host_port(raw: &str, default_port: u16) -> Result<(String, u16)> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| anyhow!("invalid IPv6 host: {raw}"))?;
        let host = rest[..end].to_string();
        let after = &rest[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>()?
        } else {
            default_port
        };
        return Ok((host, port));
    }
    if let Some((h, p)) = trimmed.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Ok((h.to_string(), port));
        }
    }
    Ok((trimmed.to_string(), default_port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str, headers: &[&str]) -> Result<PlainRequest> {
        let headers: Vec<_> = headers.iter().map(|h| format!("{h}\r\n")).collect();
        PlainRequest::parse(line, &headers)
    }

    #[test]
    fn request_is_rewritten_for_the_server_without_proxy_headers() {
        let request = parse(
            "GET http://A.test:81?q=1 HTTP/1.1\r\n",
            &[
                "Proxy-Authorization: Basic c2VjcmV0",
                "Keep-Alive: 5",
                "Accept: */*",
                "Connection: keep-alive",
            ],
        )
        .unwrap();
        assert_eq!((request.host.as_str(), request.port), ("a.test", 81));
        assert_eq!(
            request.head(false),
            "GET /?q=1 HTTP/1.1\r\nAccept: */*\r\nConnection: keep-alive\r\n\r\n"
        );
        assert_eq!(
            request.head(true),
            "GET /?q=1 HTTP/1.1\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn upgrades_keep_their_connection_header_and_a_path_needs_a_host() {
        let headers = ["Host: a.test", "Connection: Upgrade", "Upgrade: websocket"];
        let request = parse("GET /ws HTTP/1.1\r\n", &headers).unwrap();
        assert_eq!((request.host.as_str(), request.port), ("a.test", 80));
        assert!(request.head(true).contains("Connection: Upgrade\r\n"));
        assert!(parse("GET /ws HTTP/1.1\r\n", &[]).is_err());
        assert!(parse("GET ftp://a.test/ HTTP/1.1\r\n", &["Host: a.test"]).is_err());
    }
}
