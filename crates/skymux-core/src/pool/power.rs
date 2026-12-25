//! Reaction to device network and power changes.

use std::sync::atomic::Ordering;
use std::sync::PoisonError;
use std::time::{Duration, SystemTime};

use skymux_proto::Network;

use super::state::CarrierPool;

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

impl CarrierPool {
    /// React to a device change now, without waiting for a heartbeat to time out.
    pub async fn handle_device_event(&self, event: DeviceEvent) {
        match event {
            DeviceEvent::NetworkLost => {
                self.activity.set_online(false);
                self.record_event("network_lost", None, "reconnects paused")
                    .await;
            }
            DeviceEvent::NetworkChanged => {
                self.activity.set_online(true);
                self.record_event("network_changed", None, "replacing every carrier")
                    .await;
                self.network_changed(true).await;
            }
            DeviceEvent::Woke => {
                self.activity.set_online(true);
                self.network_changed(false).await;
            }
        }
    }

    /// React to the device waking up or changing network.
    ///
    /// Pings every quiet carrier at once and wakes sleeping reconnects. With
    /// `sockets_lost`, also drops every carrier and in-progress dial, because sockets
    /// bound to a network that is gone only fail after long timeouts.
    pub async fn network_changed(&self, sockets_lost: bool) {
        if sockets_lost {
            self.home.addrs(Network::Main).forget();
            self.relay().addrs(Network::Main).forget();
            self.home.ports.forget_records();
            self.relay().ports.forget_records();
            self.drop_prepared();
            self.small_packets.store(false, Ordering::Relaxed);
            self.last_failure.clear();
            self.streams.forget_rtt(Network::Main);
            self.width.start_over();
            self.accepted.store(false, Ordering::Relaxed);
            self.pause_calls();
            self.network_epoch.send_modify(|n| *n += 1);
            self.early.start_over();
            for c in self.all_carriers().await {
                if c.network == Network::Main {
                    self.retire(&c).await;
                }
            }
        }
        self.redial_now();
        self.heartbeat_wake.notify_one();
    }
}

/// The relay drops a connection it hasn't heard from for 90 seconds.
const CONNECTIONS_LAST: Duration = Duration::from_secs(90);
/// It keeps the streams for a quarter of an hour more.
const SESSION_LASTS: Duration = Duration::from_secs(990);

impl CarrierPool {
    /// Replace every carrier if the device slept until just now, for so long that the relay gave up
    /// on them. Trying them first would cost seconds. The clock that timers use stops during sleep,
    /// but the time of day goes on.
    pub(super) async fn start_over_if_slept(&self) {
        let slept = {
            let mut last = self
                .last_awake
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let now = SystemTime::now();
            now.duration_since(std::mem::replace(&mut *last, now))
                .unwrap_or_default()
        };
        if slept < CONNECTIONS_LAST {
            return;
        }
        if slept >= SESSION_LASTS {
            self.start_new_session(self.session(), "the device slept")
                .await;
        }
        self.record_event("woke", None, "replacing every carrier after a long sleep")
            .await;
        self.network_changed(true).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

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

    #[tokio::test]
    async fn a_page_opened_after_a_long_sleep_finds_new_carriers() {
        let (relay_addr, accepted) = counting_relay().await;
        let mut config = crate::PoolConfig::default();
        config.relay_addr = relay_addr;
        config.num_carriers = 3;
        config.optimistic_open = true;
        let pool = CarrierPool::start_ws(config).unwrap();
        wait_until("all carriers connect", || {
            accepted.load(Ordering::SeqCst) == 3
        })
        .await;
        let session = pool.session();
        let _before = pool.open_stream("a.example", 443).await.unwrap();
        *pool.last_awake.lock().unwrap() -= SESSION_LASTS;

        let _after = pool.open_stream("b.example", 443).await.unwrap();
        // The relay has forgotten the first stream by then, so only the second goes on.
        assert_eq!(pool.streams.count().0, 1);
        assert_ne!(pool.session(), session);
        wait_until("all carriers reconnect", || {
            accepted.load(Ordering::SeqCst) == 6
        })
        .await;
    }
}
