//! Asks a name server questions directly, past every cache on this device.

use super::evidence::NameServer;
use crate::names::{ask, is_public_name};
use crate::recorder::measure::{in_order, millis};
use crate::recorder::packets::resolve;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// How long an answer may take. Systems ask again after 5 seconds, so a later one is no use.
const TIMEOUT: Duration = Duration::from_millis(2500);
const GAP: Duration = Duration::from_millis(60);

pub(super) async fn time_answers(server: IpAddr, port: u16, names: &[String]) -> NameServer {
    let asking = names.iter().enumerate().map(|(i, name)| {
        let (name, wait) = (name.clone(), GAP * i as u32);
        async move {
            tokio::time::sleep(wait).await;
            let started = Instant::now();
            let answer = ask(SocketAddr::new(server, port), &name);
            match tokio::time::timeout(TIMEOUT, answer).await {
                Ok(Ok(Some(_))) => Some(millis(started.elapsed())),
                _ => None,
            }
        }
    });
    NameServer {
        answer_ms: in_order(asking).await,
    }
}

/// Looks `host` up, and asks `backup` when this device's own name server is slow or silent, so that
/// one broken part doesn't keep the check from looking at the others.
pub(super) async fn find(host: &str, port: u16, backup: SocketAddr) -> Option<SocketAddr> {
    const HEAD_START: Duration = Duration::from_millis(1500);
    let own = async { resolve(host, port, TIMEOUT * 2).await.ok() };
    let public = async {
        if !is_public_name(host) {
            return None;
        }
        tokio::time::sleep(HEAD_START).await;
        for _ in 0..2 {
            if let Ok(Ok(Some(ip))) = tokio::time::timeout(TIMEOUT / 2, ask(backup, host)).await {
                return Some(SocketAddr::from((ip, port)));
            }
        }
        None
    };
    tokio::pin!(own, public);
    tokio::select! {
        Some(found) = &mut own => Some(found),
        Some(found) = &mut public => Some(found),
        else => None,
    }
}
