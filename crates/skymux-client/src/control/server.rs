//! Accepts connections to the control address.

use super::routes::{handle_control_http, write_control_response};
use super::state::ControlServerState;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

/// Answer the apps and the status page until dropped.
pub(crate) async fn run_control_server(
    listener: TcpListener,
    state: Arc<ControlServerState>,
    max_concurrent_connections: usize,
) {
    let slots = Arc::new(Semaphore::new(max_concurrent_connections));
    let refusals = Arc::new(Semaphore::new(16));
    loop {
        let Ok((mut stream, peer)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let _ = stream.set_nodelay(true);
        if let Ok(slot) = slots.clone().try_acquire_owned() {
            let state = state.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let _ = handle_control_http(stream, peer.ip(), state).await;
            });
        } else if let Ok(place) = refusals.clone().try_acquire_owned() {
            tokio::spawn(async move {
                let _place = place;
                let refusal = write_control_response(
                    &mut stream,
                    "503 Service Unavailable",
                    "application/json",
                    &[("Retry-After", "1")],
                    "{\"error\":\"too many concurrent connections\"}\n",
                );
                let _ = tokio::time::timeout(Duration::from_millis(250), refusal).await;
            });
        }
    }
}
