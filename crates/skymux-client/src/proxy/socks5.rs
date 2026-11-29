use crate::auth::ProxyAuth;
use crate::proxy::bridge::bridge_stream;
use crate::proxy::PROXY_HEADER_LINE_TIMEOUT;
use anyhow::{anyhow, Result};
use skymux_core::CarrierPool;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use zeroize::Zeroize;

pub(crate) async fn handle_socks5(
    mut local: TcpStream,
    pool: Arc<CarrierPool>,
    proxy_auth: Option<Arc<ProxyAuth>>,
) -> Result<()> {
    let mut hdr = [0u8; 2];
    tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut hdr))
        .await
        .map_err(|_| anyhow!("socks5 greeting timed out"))??;
    if hdr[0] != 5 {
        return Err(anyhow!("unsupported socks version {}", hdr[0]));
    }
    let mut methods = vec![0u8; hdr[1] as usize];
    tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut methods))
        .await
        .map_err(|_| anyhow!("socks5 method list timed out"))??;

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
        tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut sub_hdr))
            .await
            .map_err(|_| anyhow!("socks5 RFC 1929 auth header timed out"))??;
        if sub_hdr[0] != 0x01 {
            let _ = local.write_all(&[0x01, 0x01]).await;
            return Err(anyhow!(
                "unsupported socks5 RFC 1929 auth version {}",
                sub_hdr[0]
            ));
        }
        let mut user_buf = vec![0u8; sub_hdr[1] as usize];
        tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut user_buf))
            .await
            .map_err(|_| anyhow!("socks5 RFC 1929 username read timed out"))??;
        let mut plen_buf = [0u8; 1];
        tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut plen_buf))
            .await
            .map_err(|_| anyhow!("socks5 RFC 1929 password length read timed out"))??;
        let mut pass_buf = vec![0u8; plen_buf[0] as usize];
        tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut pass_buf))
            .await
            .map_err(|_| anyhow!("socks5 RFC 1929 password read timed out"))??;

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
    tokio::time::timeout(PROXY_HEADER_LINE_TIMEOUT, local.read_exact(&mut req))
        .await
        .map_err(|_| anyhow!("socks5 request header timed out"))??;
    if req[0] != 5 || req[1] != 1 {
        local.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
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
    let port = u16::from_be_bytes(pbuf);

    let stream = match pool.open_stream(&host, port).await {
        Ok(s) => s,
        Err(e) => {
            let _ = local.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            return Err(e);
        }
    };

    local.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    bridge_stream(local, stream, pool, &host, port, None).await
}
