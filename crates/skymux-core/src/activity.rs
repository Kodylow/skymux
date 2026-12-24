//! Heartbeat cadence, set by how recently the tunnel carried traffic.
//!
//! Every heartbeat wakes the CPU and the radio on a phone, so the fast cadence that finds stalled
//! carriers runs only while there is traffic that a stall could hurt.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{watch, Notify};
use tokio::time::Instant;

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

    /// Pause or resume waiting reconnects.
    pub(crate) fn set_online(&self, online: bool) {
        self.online.send_replace(online);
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

    /// Wait out an idle spell: until traffic resumes or the slow heartbeat is due. Returns
    /// at once if traffic is still recent. Call this only when no heartbeat is unanswered, so that
    /// a stalled carrier is evicted just as quickly when idle.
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
        !self.is_quiet_for(ACTIVE_WINDOW)
    }

    /// Nothing but heartbeats for at least this long.
    pub(crate) fn is_quiet_for(&self, time: Duration) -> bool {
        let last = Duration::from_millis(self.last_traffic_ms.load(Ordering::SeqCst));
        self.origin.elapsed().saturating_sub(last) >= time
    }
}

/// This much in this time is a page or a transfer, and not an app checking for messages.
const BUSY_BYTES: u64 = 64 * 1024;
const BUSY_WINDOW: Duration = Duration::from_secs(2);
/// How long after that the device still counts as busy. Long enough to read a page.
const BUSY_FOR: Duration = Duration::from_secs(120);

/// Whether the device is moving enough data for a second network to be worth its battery and cost.
pub(crate) struct Demand {
    window: Mutex<(Instant, u64)>,
    busy_until: watch::Sender<Option<Instant>>,
}

impl Demand {
    pub(crate) fn new() -> Self {
        Self {
            window: Mutex::new((Instant::now(), 0)),
            busy_until: watch::Sender::new(None),
        }
    }

    pub(crate) fn record(&self, bytes: usize) {
        let now = Instant::now();
        let mut window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        if now - window.0 > BUSY_WINDOW {
            *window = (now, 0);
        }
        window.1 += bytes as u64;
        if window.1 >= BUSY_BYTES {
            *window = (now, 0);
            drop(window);
            self.need_now();
        }
    }

    /// The main network fails while something waits for it.
    pub(crate) fn need_now(&self) {
        self.busy_until
            .send_replace(Some(Instant::now() + BUSY_FOR));
    }

    pub(crate) async fn wait_busy(&self) {
        let mut busy = self.busy_until.subscribe();
        // The sender lives as long as `self`.
        let _ = busy
            .wait_for(|until| until.is_some_and(|at| at > Instant::now()))
            .await;
    }

    pub(crate) async fn wait_quiet(&self) {
        loop {
            let until = *self.busy_until.borrow();
            match until.filter(|at| *at > Instant::now()) {
                Some(at) => tokio::time::sleep_until(at).await,
                None => return,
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
    async fn first_traffic_ends_an_idle_wait_at_once() {
        let activity = idle_activity().await;
        let browser = activity.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            browser.record_traffic();
        });
        assert_eq!(elapsed_ms(activity.wait_idle()).await, 3000);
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

        activity.set_online(false);
        let waited = elapsed_ms(activity.wait_online()).await;
        assert_eq!(waited, MAX_OFFLINE_PAUSE.as_millis());

        let device = activity.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            device.set_online(true);
        });
        assert_eq!(elapsed_ms(activity.wait_online()).await, 2000);
    }

    #[tokio::test(start_paused = true)]
    async fn small_checks_do_not_count_as_demand_but_a_page_does() {
        let demand = Arc::new(Demand::new());
        let app = demand.clone();
        tokio::spawn(async move {
            for _ in 0..10 {
                app.record(20_000);
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            (0..5).for_each(|_| app.record(16_000));
        });
        assert_eq!(elapsed_ms(demand.wait_busy()).await, 300_000);
        assert_eq!(elapsed_ms(demand.wait_quiet()).await, BUSY_FOR.as_millis());
    }
}
