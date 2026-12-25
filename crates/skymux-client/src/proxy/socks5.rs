//! The SOCKS5 proxy, for both modes.

use crate::auth::ProxyAuth;
use crate::proxy::route::Route;
use anyhow::{anyhow, Result};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use zeroize::Zeroize;

/// Total time an app gets to finish the SOCKS5 handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// A reply without a bound address, which clients ignore for `CONNECT`.
const fn reply(code: u8) -> [u8; 10] {
    [5, code, 0, 1, 0, 0, 0, 0, 0, 0]
}
const SUCCEEDED: [u8; 10] = reply(0);
const GENERAL_FAILURE: [u8; 10] = reply(1);
const HOST_UNREACHABLE: [u8; 10] = reply(4);
const COMMAND_NOT_SUPPORTED: [u8; 10] = reply(7);

pub(crate) async fn handle_socks5<R: Route>(
    mut local: TcpStream,
    route: Arc<R>,
    proxy_auth: Option<Arc<ProxyAuth>>,
) -> Result<()> {
    let request = read_request(&mut local, proxy_auth.as_deref());
    let (host, port) = tokio::time::timeout(HANDSHAKE_TIMEOUT, request)
        .await
        .map_err(|_| anyhow!("SOCKS5 handshake timed out"))??;
    let conn = match route.dial(&host, port).await {
        Ok(conn) => conn,
        Err(e) => {
            let _ = local.write_all(&HOST_UNREACHABLE).await;
            return Err(e);
        }
    };
    local.write_all(&SUCCEEDED).await?;
    route.tunnel(local, Vec::new(), conn, &host, port).await
}

/// Tell an app that there is no room for its connection.
pub(crate) async fn refuse_socks5(mut app: TcpStream, proxy_auth: Option<Arc<ProxyAuth>>) {
    if read_request(&mut app, proxy_auth.as_deref()).await.is_ok() {
        let _ = app.write_all(&GENERAL_FAILURE).await;
    }
}

async fn read_request(
    local: &mut TcpStream,
    proxy_auth: Option<&ProxyAuth>,
) -> Result<(String, u16)> {
    let mut hdr = [0u8; 2];
    local.read_exact(&mut hdr).await?;
    if hdr[0] != 5 {
        return Err(anyhow!("unsupported socks version {}", hdr[0]));
    }
    let mut methods = vec![0u8; hdr[1] as usize];
    local.read_exact(&mut methods).await?;

    if let Some(auth) = proxy_auth {
        // RFC 1929 Username/Password authentication (method 0x02).
        if !methods.contains(&0x02) {
            let _ = local.write_all(&[5, 0xFF]).await;
            return Err(anyhow!(
                "socks5 client did not offer username/password auth (method 0x02)"
            ));
        }
        local.write_all(&[5, 0x02]).await?;

        let mut sub_hdr = [0u8; 2];
        local.read_exact(&mut sub_hdr).await?;
        if sub_hdr[0] != 0x01 {
            let _ = local.write_all(&[0x01, 0x01]).await;
            return Err(anyhow!(
                "unsupported socks5 RFC 1929 auth version {}",
                sub_hdr[0]
            ));
        }
        let mut user_buf = vec![0u8; sub_hdr[1] as usize];
        local.read_exact(&mut user_buf).await?;
        let mut plen_buf = [0u8; 1];
        local.read_exact(&mut plen_buf).await?;
        let mut pass_buf = vec![0u8; plen_buf[0] as usize];
        local.read_exact(&mut pass_buf).await?;

        let ok = auth.verify_bytes(&user_buf, &pass_buf);
        pass_buf.zeroize();
        if !ok {
            let _ = local.write_all(&[0x01, 0x01]).await;
            return Err(anyhow!("socks5 RFC 1929 authentication failed"));
        }
        local.write_all(&[0x01, 0x00]).await?;
    } else {
        if !methods.contains(&0x00) {
            let _ = local.write_all(&[5, 0xFF]).await;
            return Err(anyhow!("socks5 client did not offer no-auth method"));
        }
        local.write_all(&[5, 0]).await?;
    }

    let mut req = [0u8; 4];
    local.read_exact(&mut req).await?;
    if req[0] != 5 || req[1] != 1 {
        local.write_all(&COMMAND_NOT_SUPPORTED).await?;
        return Err(anyhow!("unsupported socks command {}", req[1]));
    }

    let host = match req[3] {
        1 => {
            let mut b = [0u8; 4];
            local.read_exact(&mut b).await?;
            Ipv4Addr::from(b).to_string()
        }
        3 => {
            let mut l = [0u8; 1];
            local.read_exact(&mut l).await?;
            let mut d = vec![0u8; l[0] as usize];
            local.read_exact(&mut d).await?;
            String::from_utf8(d)?
        }
        4 => {
            let mut b = [0u8; 16];
            local.read_exact(&mut b).await?;
            Ipv6Addr::from(b).to_string()
        }
        other => return Err(anyhow!("invalid socks atyp {other}")),
    };
    let mut pbuf = [0u8; 2];
    local.read_exact(&mut pbuf).await?;
    Ok((host, u16::from_be_bytes(pbuf)))
}
