//! The SOCKS5 proxy, for both modes.

use crate::proxy::route::Route;
use anyhow::{anyhow, Result};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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

pub(crate) async fn handle_socks5<R: Route>(mut local: TcpStream, route: Arc<R>) -> Result<()> {
    let request = read_request(&mut local);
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
pub(crate) async fn refuse_socks5(mut app: TcpStream) {
    if read_request(&mut app).await.is_ok() {
        let _ = app.write_all(&GENERAL_FAILURE).await;
    }
}

async fn read_request(local: &mut TcpStream) -> Result<(String, u16)> {
    let mut hdr = [0u8; 2];
    local.read_exact(&mut hdr).await?;
    if hdr[0] != 5 {
        return Err(anyhow!("unsupported socks version {}", hdr[0]));
    }
    let mut methods = vec![0u8; hdr[1] as usize];
    local.read_exact(&mut methods).await?;

    if !methods.contains(&0x00) {
        let _ = local.write_all(&[5, 0xFF]).await;
        return Err(anyhow!("socks5 client did not offer no-auth method"));
    }
    local.write_all(&[5, 0]).await?;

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
