//! The enclave's end of its only link to the world: sockets to the server around it. The other end
//! is `bridge`.
//!
//! The enclave asks the server to connect to a website by name, and then speaks TLS to that
//! website. So the server learns the name, as any network would, and can cut the connection, but it
//! can neither read it nor pose as the website.

use anyhow::{ensure, Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_vsock::{VsockAddr, VsockListener, VsockStream, VMADDR_CID_ANY};

/// Where the sealed service listens inside the enclave.
pub(crate) const PAGES_PORT: u32 = 8445;
/// Where the bridge listens for the enclave's requests to connect.
pub(crate) const INTERNET_PORT: u32 = 8446;
/// The number that every enclave has for the server around it.
const SERVER_CID: u32 = 3;

/// The bridge's answer once the enclave may start to talk to the website.
const CONNECTED: u8 = 1;
const REFUSED: u8 = 0;

pub(crate) fn listen(port: u32) -> Result<VsockListener> {
    VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, port))
        .with_context(|| format!("cannot listen on vsock port {port}"))
}

/// Connect to a website through the server around this enclave.
pub(crate) async fn connect_out(host: &str, port: u16) -> Result<VsockStream> {
    let mut server = VsockStream::connect(VsockAddr::new(SERVER_CID, INTERNET_PORT))
        .await
        .context("the bridge does not answer")?;
    ask(&mut server, host, port).await?;
    Ok(server)
}

async fn ask<S: AsyncRead + AsyncWrite + Unpin>(io: &mut S, host: &str, port: u16) -> Result<()> {
    let mut request = vec![u8::try_from(host.len()).context("host name too long")?];
    request.extend_from_slice(host.as_bytes());
    request.extend_from_slice(&port.to_le_bytes());
    io.write_all(&request).await?;
    io.flush().await?;
    ensure!(
        io.read_u8().await? == CONNECTED,
        "the bridge could not connect"
    );
    Ok(())
}

/// What the enclave asks for: a host and a port.
pub(crate) async fn read_request<S: AsyncRead + Unpin>(io: &mut S) -> Result<(String, u16)> {
    let mut host = vec![0; io.read_u8().await?.into()];
    io.read_exact(&mut host).await?;
    Ok((String::from_utf8(host)?, io.read_u16_le().await?))
}

pub(crate) async fn answer<S: AsyncWrite + Unpin>(io: &mut S, connected: bool) -> Result<()> {
    io.write_u8(if connected { CONNECTED } else { REFUSED })
        .await?;
    Ok(io.flush().await?)
}
