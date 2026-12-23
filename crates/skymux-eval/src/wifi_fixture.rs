//! Local stand-ins for the servers that the Wi-Fi recorder measures against.

use anyhow::Result;
use rustls::ServerConfig;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UdpSocket};
use tokio_rustls::TlsAcceptor;

/// Serves `/__down?bytes=N` and accepts `/__up` over TLS, like speed.cloudflare.com.
pub async fn serve_speed(listener: TcpListener, tls: Arc<ServerConfig>) -> Result<()> {
    let tls = TlsAcceptor::from(tls);
    loop {
        let (tcp, _) = listener.accept().await?;
        tcp.set_nodelay(true)?;
        let tls = tls.clone();
        tokio::spawn(async move { serve_requests(tls.accept(tcp).await?, 200).await });
    }
}

/// Answers every plain request with an empty `status`. 204 is an open network; anything else is a
/// sign-in page.
pub async fn serve_portal(listener: TcpListener, status: u16) -> Result<()> {
    loop {
        let (tcp, _) = listener.accept().await?;
        tokio::spawn(serve_requests(tcp, status));
    }
}

async fn serve_requests(stream: impl AsyncRead + AsyncWrite + Unpin, status: u16) -> Result<()> {
    let mut stream = BufReader::new(stream);
    loop {
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            if stream.read_line(&mut request).await? == 0 {
                return Ok(());
            }
        }
        let number_after = |key: &str| -> u64 {
            let after = request.split_once(key).map_or("", |(_, rest)| rest);
            let digits = after.find(|c: char| !c.is_ascii_digit());
            after[..digits.unwrap_or(after.len())].parse().unwrap_or(0)
        };
        let upload = number_after("Content-Length: ");
        tokio::io::copy(&mut (&mut stream).take(upload), &mut tokio::io::sink()).await?;
        let mut left = number_after("bytes=");
        let head = format!("HTTP/1.1 {status} OK\r\nContent-Length: {left}\r\n\r\n");
        stream.write_all(head.as_bytes()).await?;
        let chunk = [0x5a; 16 * 1024];
        while left > 0 {
            let n = left.min(chunk.len() as u64);
            stream.write_all(&chunk[..n as usize]).await?;
            left -= n;
        }
        stream.flush().await?;
    }
}

/// Answers STUN and unknown QUIC versions, except packets that `drops` picks by their number.
pub async fn serve_udp(socket: UdpSocket, drops: impl Fn(usize) -> bool) -> Result<()> {
    let mut buf = [0u8; 1500];
    for number in 0.. {
        let (n, from) = socket.recv_from(&mut buf).await?;
        if drops(number) {
            continue;
        }
        let request = &buf[..n];
        let reply = if n >= 1200 && request[0] & 0x80 != 0 {
            // Version 0, both connection ids (8 bytes each here), then the version we speak.
            [&[0x80, 0, 0, 0, 0], &request[5..23], &[0, 0, 0, 1]].concat()
        } else if n == 20 {
            [&[0x01, 0x01], &request[2..]].concat()
        } else {
            continue;
        };
        socket.send_to(&reply, from).await?;
    }
    Ok(())
}
