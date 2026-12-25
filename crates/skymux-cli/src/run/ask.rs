//! Asks the running SkyMux something.

use anyhow::{bail, Context, Result};
use skymux_client::RUN_HEADER;
use skymux_net::Head;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_ANSWER_BYTES: u64 = 1024 * 1024;

pub(super) async fn ask(proxy: &str, path: &str, body: &[u8]) -> Result<Vec<u8>> {
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {proxy}\r\n{RUN_HEADER}: 1\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let mut stream = TcpStream::connect(proxy).await?;
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    let mut answer = Vec::new();
    stream
        .take(MAX_ANSWER_BYTES)
        .read_to_end(&mut answer)
        .await?;
    let head = Head::parse(&answer).context("SkyMux didn't answer")?;
    let body = &answer[head.body_start()..];
    match head.status() {
        Some(200) => Ok(body.to_vec()),
        Some(502) => bail!("{}", String::from_utf8_lossy(body)),
        Some(403 | 400) => bail!("SkyMux has no server now, and this needs one"),
        Some(407) => bail!("it shares SkyMux with other devices, which needs a login"),
        _ => bail!("another program answers at {proxy}"),
    }
}
