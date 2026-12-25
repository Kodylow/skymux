//! Turns "Address already in use" into which address, and what to do about it.

use crate::relay_http::{send, RelayUrl};
use anyhow::{anyhow, Error};
use std::io::ErrorKind;
use std::time::Duration;
use tokio::net::TcpListener;

pub(crate) const DEFAULT_CONTROL_LISTEN: &str = "127.0.0.1:19840";
const LOCAL_TIMEOUT: Duration = Duration::from_secs(1);

/// Status of a SkyMux already running on this computer, if there is one.
pub(crate) async fn running_status(control: &str) -> Option<serde_json::Value> {
    let url = RelayUrl::parse(&format!("http://{control}")).ok()?;
    if !url.is_loopback() {
        return None;
    }
    // Local, so a slow answer means that something else has the port.
    let answer = tokio::time::timeout(LOCAL_TIMEOUT, send(&url, "GET", "/status", &[], "")).await;
    let status: serde_json::Value = answer.ok()?.ok()?.json()?;
    status["live_carriers"].is_number().then_some(status)
}

/// Names the address behind a failed listen. Errors with another cause are returned unchanged.
pub(crate) async fn explain(err: Error, listens: &[(&str, &str)]) -> Error {
    explain_beside(DEFAULT_CONTROL_LISTEN, err, listens).await
}

async fn explain_beside(control: &str, err: Error, listens: &[(&str, &str)]) -> Error {
    let kind = err
        .chain()
        .find_map(|c| c.downcast_ref::<std::io::Error>())
        .map(std::io::Error::kind);
    let Some(kind) = kind else { return err };
    for (flag, addr) in listens {
        // The listeners are gone by now, so binding again shows which one failed.
        let Err(e) = TcpListener::bind(addr).await else {
            continue;
        };
        if e.kind() != kind {
            continue;
        }
        return match kind {
            ErrorKind::AddrInUse => {
                if running_status(control).await.is_some() {
                    return anyhow!(
                        "SkyMux is already on. Turn that one off first, or see how it is doing with `skymux fix --setup-only`"
                    );
                }
                anyhow!("another app is using {addr}. Quit it, or choose another port with {flag}")
            }
            ErrorKind::PermissionDenied => anyhow!(
                "not allowed to listen on {addr}. Ports below 1024 need administrator rights; \
                 choose a higher one with {flag}"
            ),
            ErrorKind::AddrNotAvailable => {
                anyhow!("{addr} isn't an address of this computer. Change {flag}")
            }
            _ => anyhow!("can't listen on {addr} ({flag}): {e}"),
        };
    }
    err
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn names_the_busy_address_and_its_flag() {
        let busy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = busy.local_addr().unwrap().to_string();
        let err = TcpListener::bind(&addr).await.unwrap_err();
        let listens = [("--socks-listen", "127.0.0.1:0"), ("--http-listen", &addr)];
        let msg = explain_beside(&addr, err.into(), &listens)
            .await
            .to_string();
        assert!(
            msg.contains(&addr) && msg.contains("--http-listen"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn leaves_other_errors_alone() {
        let msg = explain(anyhow!("relay said no"), &[("--listen", "127.0.0.1:0")]).await;
        assert_eq!(msg.to_string(), "relay said no");
    }
}
