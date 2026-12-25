//! How the registry on this device answers npm, pip and `skymux run`.

use super::origin::{Length, Origin};
use anyhow::{anyhow, ensure, Context, Result};
use ring::rand::{SecureRandom, SystemRandom};
use skymux_net::Head;
use tokio::io::{AsyncWrite, AsyncWriteExt};

/// A website can't make a browser send this without asking first, and this never agrees.
pub const RUN_HEADER: &str = "x-skymux-run";

/// What npm and pip send that the registry needs. A sign-in is for the real registry only, and never comes
/// here.
const PASSED_ON: [&str; 8] = [
    "accept",
    "accept-encoding",
    "content-type",
    "content-encoding",
    "user-agent",
    "npm-command",
    "npm-session",
    "range",
];

pub(super) fn header<'a>(headers: &'a [String], name: &str) -> Option<&'a str> {
    let mut pairs = headers.iter().filter_map(|h| h.split_once(':'));
    pairs
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

/// Sends what a tool asks for to the registry, and its answer back as it arrives.
pub(super) async fn pass_on(
    origin: &Origin,
    writer: &mut (impl AsyncWrite + Unpin),
    head: &Head,
    path: &str,
    body: &[u8],
) -> Result<()> {
    let (method, _) = head.request().context("malformed request")?;
    ensure!(
        matches!(method, "GET" | "POST"),
        "a tool asked for something new"
    );
    let mut request = format!("{method} /{path} HTTP/1.1\r\n");
    for (name, value) in head.headers() {
        if PASSED_ON
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
        {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    // Without a length, it would count as the next request on this connection.
    let body = if method == "POST" { body } else { &[] };
    if method == "POST" {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    let opened = match origin.open(&request, body).await {
        Ok(opened) => opened,
        Err(e) => {
            answer_with(writer, "502 Bad Gateway", b"{}").await?;
            return Err(e);
        }
    };
    let status = opened.head.status().unwrap_or(502);
    let mut head = format!("HTTP/1.1 {status} From the registry\r\nConnection: close\r\n");
    for (name, value) in opened.head.headers() {
        let is_ours = [
            "connection",
            "transfer-encoding",
            "keep-alive",
            "content-length",
        ];
        if !is_ours.iter().any(|ours| name.eq_ignore_ascii_case(ours)) {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    if let Length::Known(len) = opened.length {
        head.push_str(&format!("Content-Length: {len}\r\n"));
    }
    // npm and pip check the hash of a package, so they notice one that was cut short.
    writer.write_all(format!("{head}\r\n").as_bytes()).await?;
    opened.copy_to(writer).await
}

pub(super) async fn answer_with(
    writer: &mut (impl AsyncWriteExt + Unpin),
    status: &str,
    body: &[u8],
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(head.as_bytes()).await?;
    Ok(writer.write_all(body).await?)
}

/// A name for one install that no website can guess.
pub(super) fn random_name() -> Result<String> {
    let mut name = [0; 8];
    SystemRandom::new()
        .fill(&mut name)
        .map_err(|_| anyhow!("no random numbers"))?;
    Ok(name.map(|b| format!("{b:02x}")).concat())
}
