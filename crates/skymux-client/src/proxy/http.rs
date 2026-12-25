//! The HTTP proxy, for both modes: `CONNECT` tunnels and plain `http://` requests.

use crate::auth::ProxyAuth;
use crate::packages;
use crate::proxy::express::{self, LocalPages, LocalRequest};
use crate::proxy::head::{is_host_local, read_proxy_head};
use crate::proxy::request::{parse_host_port, HttpClient, PlainRequest};
use crate::proxy::route::Route;
use anyhow::{anyhow, Result};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

pub(crate) const PROXY_AUTH_REQUIRED: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"SkyMux Proxy\"\r\nContent-Length: 30\r\nConnection: close\r\n\r\nProxy authentication required\n";
pub(crate) const BAD_GATEWAY: &[u8] =
    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const FULL: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Type: text/plain\r\nContent-Length: 37\r\nConnection: close\r\n\r\nSkyMux has too many open connections\n";
const BAD_REQUEST: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const CONNECTED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

/// Whether npm or pip asks for something, because of `skymux run`.
fn is_for_packages(target: &str, headers: &[String], local: SocketAddr) -> bool {
    packages::is_for_packages(target) && is_host_local(headers, local)
}

pub(crate) async fn handle_http<R: Route>(
    local: TcpStream,
    route: Arc<R>,
    proxy_auth: Option<Arc<ProxyAuth>>,
    pages: LocalPages,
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
        let local_address = client.writer.local_addr()?;
        let packages = pages.packages.as_ref();
        if let Some(packages) =
            packages.filter(|_| is_for_packages(target, &headers, local_address))
        {
            let (local, early) = client.into_parts()?;
            return packages.serve(local, method, target, &headers, early).await;
        }
        let can_answer = pages.route.is_some() || pages.saved.is_some();
        let for_us = express::is_for_us(target, &headers, local_address);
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

/// Tell an app that there is no room for its connection.
pub(crate) async fn refuse_http(app: TcpStream) {
    let mut app = BufReader::new(app);
    // Closing with its request unread would reset the connection before it sees the answer.
    if let Ok(Some(_)) = read_proxy_head(&mut app).await {
        let _ = app.write_all(FULL).await;
    }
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
