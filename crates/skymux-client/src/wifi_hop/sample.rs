//! Sends the pings.

use super::{Answer, WifiHop};
use crate::ping;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use skymux_net::RadioNudge;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::{timeout, Instant, MissedTickBehavior};

#[derive(Debug, Clone)]
pub struct HopPlan {
    /// Between pings. Short enough to see a radio leave for 60 ms, and to keep ours awake.
    pub every: Duration,
    pub lasts: Duration,
    /// How long to wait for the last answers.
    pub patience: Duration,
}

impl Default for HopPlan {
    fn default() -> Self {
        Self {
            every: Duration::from_millis(20),
            lasts: Duration::from_millis(3000),
            patience: Duration::from_millis(500),
        }
    }
}

/// An address on the internet, for finding the way there. Nothing is sent to it.
const SOMEWHERE: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
const ROUTER_TIMEOUT: Duration = Duration::from_millis(700);

/// The first router on the way to the internet. `None` if it doesn't show itself.
pub async fn find_router() -> Option<IpAddr> {
    for _ in 0..3 {
        if let Ok(found) = timeout(ROUTER_TIMEOUT, ping::first_router(SOMEWHERE)).await {
            return found.ok();
        }
    }
    None
}

struct Pinger {
    socket: tokio::net::UdpSocket,
    to: SocketAddr,
    run_id: [u8; 8],
    started: Instant,
    sent: Vec<Instant>,
    answers: Vec<Answer>,
}

fn millis(d: Duration) -> f64 {
    (d.as_secs_f64() * 10_000.0).round() / 10.0
}

impl Pinger {
    fn new(to: IpAddr) -> io::Result<Self> {
        let mut run_id = [0; 8];
        // Only tells our pings from others', so zeroes would still work.
        let _ = SystemRandom::new().fill(&mut run_id);
        Ok(Self {
            socket: ping::socket()?,
            to: SocketAddr::new(to, 0),
            run_id,
            started: Instant::now(),
            sent: Vec::new(),
            answers: Vec::new(),
        })
    }

    fn send(&mut self) {
        let now = Instant::now();
        let packet = ping::request(self.run_id, self.sent.len() as u32);
        self.sent.push(now);
        self.answers.push(Answer {
            sent_ms: millis(now - self.started),
            rtt_ms: None,
        });
        // A send that fails because the Wi-Fi dropped is a lost packet like any other.
        // Not through tokio, whose sockets refuse the first packet until they were waited for.
        let _ = socket2::SockRef::from(&self.socket).send_to(&packet, &self.to.into());
    }

    /// Takes in answers for `time`, or until none is missing if `eager`.
    async fn receive(&mut self, time: Duration, eager: bool) {
        let until = Instant::now() + time;
        let mut buf = [0; 1500];
        while !(eager && self.answers.iter().all(|a| a.rtt_ms.is_some())) {
            let Ok(received) =
                tokio::time::timeout_at(until, self.socket.recv_from(&mut buf)).await
            else {
                return;
            };
            // Errors here are notices about earlier packets.
            let Ok((n, _)) = received else { continue };
            let Some(seq) = ping::reply(self.run_id, &buf[..n]) else {
                continue;
            };
            if let Some(answer) = self.answers.get_mut(seq as usize) {
                let rtt = millis(self.sent[seq as usize].elapsed());
                answer.rtt_ms.get_or_insert(rtt);
            }
        }
    }
}

/// Pings `router` steadily until the plan's time is over or `stop` is set. `None` if it never
/// answers, which some routers don't.
pub async fn ping_router(router: IpAddr, plan: &HopPlan, stop: &AtomicBool) -> Option<WifiHop> {
    let mut pinger = Pinger::new(router).ok()?;
    let mut tick = tokio::time::interval(plan.every);
    // Catching up in a burst would measure our own queue.
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    while pinger.started.elapsed() < plan.lasts && !stop.load(Ordering::Relaxed) {
        tick.tick().await;
        pinger.send();
        let next = tick.period().saturating_sub(Duration::from_millis(1));
        pinger.receive(next, false).await;
    }
    pinger.receive(plan.patience, true).await;
    let answers = pinger.answers;
    answers
        .iter()
        .any(|a| a.rtt_ms.is_some())
        .then_some(WifiHop { router, answers })
}

/// How much later answers come when the radio may doze off while waiting for them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestCost {
    pub awake_ms: Vec<f64>,
    pub rested_ms: Vec<f64>,
}

/// Between nudges, shorter than any known radio stays on after a packet.
const NUDGE_EVERY: Duration = Duration::from_millis(30);

/// Pings `far`, a server on the internet, `pairs` times with the radio kept awake and as often
/// without. Takes two round trips a pair. The answers have to take longer than the radio stays on
/// by itself, so the router is too near for this. `None` if this isn't Wi-Fi.
pub async fn cost_of_rest(far: IpAddr, pairs: usize) -> Option<RestCost> {
    let route = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    route.connect((far, 9)).ok()?;
    let nudge = RadioNudge::new(route.local_addr().ok()?.ip(), far).ok()??;
    let mut cost = RestCost {
        awake_ms: Vec::new(),
        rested_ms: Vec::new(),
    };
    for i in 0..pairs * 2 {
        let mut pinger = Pinger::new(far).ok()?;
        // In the order awake, rested, rested, awake, so that a link that slowly changes favours
        // neither.
        let awake = matches!(i % 4, 0 | 3);
        pinger.send();
        let until = Instant::now() + Duration::from_secs(2);
        while pinger.answers[0].rtt_ms.is_none() && Instant::now() < until {
            if awake {
                let _ = nudge.send();
            }
            pinger.receive(NUDGE_EVERY, true).await;
        }
        if let Some(rtt) = pinger.answers[0].rtt_ms {
            let list = if awake {
                &mut cost.awake_ms
            } else {
                &mut cost.rested_ms
            };
            list.push(rtt);
        }
    }
    (!cost.awake_ms.is_empty() && !cost.rested_ms.is_empty()).then_some(cost)
}
