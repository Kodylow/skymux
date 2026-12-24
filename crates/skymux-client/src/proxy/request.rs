//! An app's connection to the HTTP proxy, and a plain `http://` request on it.

use super::body::Rest;
use crate::app_stream::AppStream;
use anyhow::{anyhow, Result};
use tokio::io::BufReader;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

/// An app's connection to the proxy. The reader may already hold bytes past the request head.
pub(crate) struct HttpClient {
    pub(crate) reader: BufReader<OwnedReadHalf>,
    pub(crate) writer: OwnedWriteHalf,
}

impl HttpClient {
    /// Closes it with a reset, so that an answer cut short doesn't look complete.
    pub(crate) fn reset(self) {
        TcpStream::reset(self.reader.into_inner(), self.writer);
    }

    /// The whole socket again, and the bytes read from it that nobody has used yet.
    pub(crate) fn into_parts(self) -> Result<(TcpStream, Vec<u8>)> {
        let early = self.reader.buffer().to_vec();
        Ok((self.reader.into_inner().reunite(self.writer)?, early))
    }
}

/// A plain-HTTP proxy request (`GET http://host/path`), to be rewritten for the server itself.
pub(crate) struct PlainRequest {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(super) body: Rest,
    /// The request line and the headers to pass on, without `Connection`.
    head: String,
    connection: String,
    pub(super) upgrade: bool,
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
            body: Rest::Length(0),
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
                "transfer-encoding" => {
                    let last = value.rsplit(',').next().unwrap_or_default();
                    if !last.trim().eq_ignore_ascii_case("chunked") {
                        return Err(anyhow!("nothing says where the request's body ends"));
                    }
                    request.body = Rest::CHUNKED;
                }
                "upgrade" => request.upgrade = true,
                "content-length" => {
                    if let Rest::Length(_) = request.body {
                        request.body = Rest::Length(value.trim().parse()?);
                    }
                }
                _ => {}
            }
            request.head.push_str(h);
        }
        Ok(request)
    }

    /// The length of its body, if others may follow on the same connection to the server.
    pub(crate) fn length(&self) -> Option<u64> {
        match self.body {
            Rest::Length(length) if !self.upgrade => Some(length),
            _ => None,
        }
    }

    /// The head to send to the server. `last` asks it to close the connection after answering.
    pub(crate) fn head(&self, last: bool) -> String {
        let connection = if last && !self.upgrade {
            "Connection: close\r\n"
        } else {
            &self.connection
        };
        format!("{}{connection}\r\n", self.head)
    }
}

pub(super) fn parse_host_port(raw: &str, default_port: u16) -> Result<(String, u16)> {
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
        let unclear = ["Host: a.test", "Transfer-Encoding: gzip"];
        assert!(parse("POST / HTTP/1.1\r\n", &unclear).is_err());
        assert!(parse("GET ftp://a.test/ HTTP/1.1\r\n", &["Host: a.test"]).is_err());
    }
}
