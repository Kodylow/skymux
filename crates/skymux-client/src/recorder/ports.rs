//! Which TCP ports reach a real server.

use super::measure::millis;
use super::packets::resolve;
use super::speed;
use super::targets::{PortTarget, Targets};
use rustls::ClientConfig;
use serde::{Deserialize, Serialize};
use skymux_net::parse_server_name;
use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortCheck {
    Works,
    /// Nothing answered.
    NoAnswer,
    Refused,
    /// Something accepted the connection, but no reply from the server got through.
    Silent,
    /// The connection was cut before the server's reply.
    CutOff,
    /// Something other than the server answered, with a certificate that isn't valid for it.
    Intercepted,
    /// The address could not be looked up, so the port wasn't tried.
    LookupFailed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortResult {
    pub host: String,
    pub port: u16,
    pub result: PortCheck,
    /// Time for the connection to be accepted, possibly by equipment on the plane.
    pub connect_ms: Option<f64>,
    /// From there, time for the server itself to prove it answered.
    pub reply_ms: Option<f64>,
}

pub(super) async fn check(
    target: PortTarget,
    tls: Arc<ClientConfig>,
    timeout: Duration,
) -> PortResult {
    let (host, port) = (target.host.clone(), target.port);
    let mut found = PortResult {
        host,
        port,
        result: PortCheck::NoAnswer,
        connect_ms: None,
        reply_ms: None,
    };
    let Ok(addr) = resolve(&found.host, port, timeout).await else {
        found.result = PortCheck::LookupFailed;
        return found;
    };
    let started = Instant::now();
    let mut stream = match tokio::time::timeout(timeout, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) if e.kind() == ErrorKind::ConnectionRefused => {
            found.result = PortCheck::Refused;
            return found;
        }
        _ => return found,
    };
    found.connect_ms = Some(millis(started.elapsed()));

    let started = Instant::now();
    let reply = async {
        if target.ssh {
            let mut banner = [0u8; 4];
            stream.read_exact(&mut banner).await?;
            if &banner != b"SSH-" {
                return Err(ErrorKind::InvalidData.into());
            }
        } else {
            let name = parse_server_name(&found.host).map_err(io::Error::other)?;
            TlsConnector::from(tls).connect(name, stream).await?;
        }
        io::Result::Ok(())
    };
    found.result = match tokio::time::timeout(timeout, reply).await {
        Err(_) => PortCheck::Silent,
        Ok(Err(e)) if e.kind() == ErrorKind::InvalidData => PortCheck::Intercepted,
        Ok(Err(_)) => PortCheck::CutOff,
        Ok(Ok(())) => {
            found.reply_ms = Some(millis(started.elapsed()));
            PortCheck::Works
        }
    };
    found
}

/// Whether plain web requests reach the internet: `Some(false)` if the network answers with its own
/// page, and `None` if nothing answers.
pub(crate) async fn check_portal(targets: &Targets, timeout: Duration) -> Option<bool> {
    let request = async {
        let addr = resolve(&targets.portal_host, targets.portal_port, timeout).await?;
        let mut stream = TcpStream::connect(addr).await?;
        speed::get(&mut stream, &targets.portal_host, "/generate_204").await?;
        speed::read_head(&mut stream).await
    };
    let head = tokio::time::timeout(timeout, request).await.ok()?.ok()?;
    Some(head.status == Some(204))
}
