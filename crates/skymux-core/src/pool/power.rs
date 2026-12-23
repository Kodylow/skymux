//! Heartbeat cadence and reaction to device network and power changes.
//!
//! Every heartbeat wakes the CPU and the radio on a phone, so the fast cadence that finds stalled
//! carriers runs only while there is traffic that a stall could hurt.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{watch, Notify};
use tokio::time::Instant;

use super::CarrierPool;

/// Heartbeat interval while traffic is flowing.
const ACTIVE_HEARTBEAT: Duration = Duration::from_millis(750);
/// Heartbeat interval while idle. The relay drops a carrier after 90 s of silence, so this leaves
/// room for several lost heartbeats.
const IDLE_HEARTBEAT: Duration = Duration::from_secs(20);
/// How long after the last non-heartbeat frame the pool still counts as active.
const ACTIVE_WINDOW: Duration = Duration::from_secs(5);

/// Longest pause in reconnecting after the device reports that it has no network. A missed
/// "network is back" report then costs a delay, not the connection.
const MAX_OFFLINE_PAUSE: Duration = Duration::from_secs(60);

/// A network or power change reported by the device the pool runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceEvent {
    /// No usable network. Reconnect attempts pause.
    NetworkLost,
    /// The device moved to a different network, so connections made on the old one are useless.
    NetworkChanged,
    /// The device woke or its network became usable, so connections may have died unnoticed.
    Woke,
}

/// Shared by the pool and its carriers. All methods are callable from any task without locking.
pub(crate) struct Activity {
    origin: Instant,
    last_traffic_ms: AtomicU64,
    idle: AtomicBool,
    wake: Notify,
    online: watch::Sender<bool>,
}

impl Activity {
    pub(crate) fn new() -> Self {
        Self {
            origin: Instant::now(),
            last_traffic_ms: AtomicU64::new(0),
            idle: AtomicBool::new(false),
            wake: Notify::new(),
            online: watch::Sender::new(true),
        }
    }

    /// Record a frame other than Ping or Pong. The first one after an idle spell triggers a
    /// heartbeat at once, so a carrier that died in the meantime is found without delay.
    pub(crate) fn record_traffic(&self) {
        let now_ms = self.origin.elapsed().as_millis() as u64;
        self.last_traffic_ms.store(now_ms, Ordering::SeqCst);
        if self.idle.load(Ordering::SeqCst) && self.idle.swap(false, Ordering::SeqCst) {
            self.wake.notify_one();
        }
    }

    /// End the current heartbeat wait now.
    fn wake(&self) {
        self.wake.notify_one();
    }

    /// Return once the device has a network, or after `MAX_OFFLINE_PAUSE`.
    pub(crate) async fn wait_online(&self) {
        let mut online = self.online.subscribe();
        let _ = tokio::time::timeout(MAX_OFFLINE_PAUSE, online.wait_for(|o| *o)).await;
    }

    /// Wait one fast heartbeat interval.
    pub(crate) async fn wait_active(&self) {
        self.sleep_or_wake(ACTIVE_HEARTBEAT).await;
    }

    /// Wait out an idle spell: until traffic resumes, `wake` is called, or the slow heartbeat is
    /// due. Returns at once if traffic is still recent. Call this only when no heartbeat is
    /// unanswered, so that a stalled carrier is evicted just as quickly when idle.
    pub(crate) async fn wait_idle(&self) {
        self.idle.store(true, Ordering::SeqCst);
        // Checked after the store: traffic recorded before it did not wake this loop.
        if !self.is_active() {
            self.sleep_or_wake(IDLE_HEARTBEAT).await;
        }
        self.idle.store(false, Ordering::SeqCst);
    }

    async fn sleep_or_wake(&self, interval: Duration) {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = self.wake.notified() => {}
        }
    }

    fn is_active(&self) -> bool {
        let last = Duration::from_millis(self.last_traffic_ms.load(Ordering::SeqCst));
        self.origin.elapsed().saturating_sub(last) < ACTIVE_WINDOW
    }
}

impl CarrierPool {
    /// React to a device change now, without waiting for a heartbeat to time out.
    pub async fn handle_device_event(&self, event: DeviceEvent) {
        match event {
            DeviceEvent::NetworkLost => {
                self.activity.online.send_replace(false);
                self.record_event("network_lost", None, "reconnects paused")
                    .await;
            }
            DeviceEvent::NetworkChanged => {
                self.activity.online.send_replace(true);
                let old: Vec<_> = self
                    .carriers
                    .write()
                    .await
                    .drain()
                    .map(|(_, c)| c)
                    .collect();
                self.record_event(
                    "network_changed",
                    None,
                    format!("replacing {} carriers", old.len()),
                )
                .await;
                for carrier in old {
                    carrier.mark_dead().await;
                }
            }
            DeviceEvent::Woke => {
                self.activity.online.send_replace(true);
                self.activity.wake();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    async fn elapsed_ms(wait: impl std::future::Future<Output = ()>) -> u128 {
        let start = Instant::now();
        wait.await;
        start.elapsed().as_millis()
    }

    async fn idle_activity() -> Arc<Activity> {
        let activity = Arc::new(Activity::new());
        tokio::time::sleep(ACTIVE_WINDOW).await;
        activity
    }

    #[tokio::test(start_paused = true)]
    async fn idle_wait_is_skipped_until_traffic_has_been_quiet_for_the_active_window() {
        let activity = idle_activity().await;
        activity.record_traffic();
        assert_eq!(elapsed_ms(activity.wait_idle()).await, 0);
        tokio::time::sleep(ACTIVE_WINDOW).await;
        let waited = elapsed_ms(activity.wait_idle()).await;
        assert_eq!(waited, IDLE_HEARTBEAT.as_millis());
    }

    #[tokio::test(start_paused = true)]
    async fn first_traffic_and_wake_both_end_an_idle_wait_at_once() {
        let end_wait: [fn(&Activity); 2] = [Activity::record_traffic, Activity::wake];
        for end in end_wait {
            let activity = idle_activity().await;
            let waker = activity.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                end(&waker);
            });
            assert_eq!(elapsed_ms(activity.wait_idle()).await, 3000);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn steady_traffic_keeps_the_fast_heartbeat_interval() {
        let activity = Activity::new();
        for _ in 0..5 {
            activity.record_traffic();
        }
        let waited = elapsed_ms(activity.wait_active()).await;
        assert_eq!(waited, ACTIVE_HEARTBEAT.as_millis());
    }

    #[tokio::test(start_paused = true)]
    async fn reconnects_pause_while_offline_but_never_forever() {
        let activity = Arc::new(Activity::new());
        assert_eq!(elapsed_ms(activity.wait_online()).await, 0);

        activity.online.send_replace(false);
        let waited = elapsed_ms(activity.wait_online()).await;
        assert_eq!(waited, MAX_OFFLINE_PAUSE.as_millis());

        let device = activity.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            device.online.send_replace(true);
        });
        assert_eq!(elapsed_ms(activity.wait_online()).await, 2000);
    }

    /// Accepts WebSocket carriers and counts them, holding each one open.
    async fn counting_relay() -> (String, Arc<AtomicU64>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/mux", listener.local_addr().unwrap());
        let accepted = Arc::new(AtomicU64::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let count = count.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    count.fetch_add(1, Ordering::SeqCst);
                    while futures_util::StreamExt::next(&mut ws).await.is_some() {}
                });
            }
        });
        (url, accepted)
    }

    async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting until {what}");
    }

    #[tokio::test]
    async fn network_change_replaces_every_carrier() {
        let (relay_addr, accepted) = counting_relay().await;
        let mut config = crate::PoolConfig::default();
        config.relay_addr = relay_addr;
        config.num_carriers = 3;
        let pool = CarrierPool::start_ws(config).unwrap();
        wait_until("all carriers connect", || {
            accepted.load(Ordering::SeqCst) == 3
        })
        .await;
        while pool.metrics().await.healthy_carriers < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        pool.handle_device_event(DeviceEvent::NetworkChanged).await;
        assert_eq!(pool.metrics().await.live_carriers, 0);
        wait_until("all carriers reconnect", || {
            accepted.load(Ordering::SeqCst) == 6
        })
        .await;
    }
}
