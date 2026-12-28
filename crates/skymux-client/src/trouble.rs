//! Whose fault it is when nothing loads: this device, the Wi-Fi, the relay or none of them.
//!
//! Nothing here runs by itself. It looks when someone does, on the status page or on a page that
//! failed, and it names a cause only after trying the internet without SkyMux.

use crate::mode::{Mode, Status};
use crate::recorder::ports::{self, PortCheck};
use crate::recorder::{PortTarget, Targets};
use serde::Serialize;
use skymux_core::ConnectFailureReason;
use skymux_net::parse_server_name;
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

/// Longer than a slow satellite needs for its three round trips.
const TIMEOUT: Duration = Duration::from_secs(8);
/// Something was sent and nothing came back for this long.
const SILENCE: Duration = Duration::from_secs(4);
/// How old the last sign of a working connection may be before it no longer counts.
const STALE: Duration = Duration::from_secs(10);
/// How often to try again while something is wrong. Each try sends a few small packets.
const RETRY: Duration = Duration::from_secs(2);
/// How often [`Lookout::follow`] reads the counters.
const LISTEN: Duration = Duration::from_secs(1);
/// After this long, tries come at a tenth of the time that the trouble has lasted.
const SLOWEST_RETRY: Duration = Duration::from_secs(60);
const PATIENT_AFTER: Duration = Duration::from_secs(40);
const MOST_TRIES: usize = 4;
/// The pool needs a moment to connect again after the internet returns.
const RELAY_GRACE: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Trouble {
    /// Answers arrived a moment ago.
    None,
    /// No sign yet, either way.
    Checking,
    /// This device is on no network at all.
    NoNetwork,
    /// The network is there, but nothing beyond it answers.
    NoInternet,
    /// The network answers in the name of others until someone signs in.
    SignIn,
    /// The relay answers, and refuses the pass or token.
    Refused,
    /// The internet works, and the relay doesn't answer.
    Server,
    /// What was found doesn't fit together.
    Unsure,
}

/// What one look at the internet without SkyMux found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Findings {
    has_network: bool,
    /// See [`ports::check_portal`].
    plain_web: Option<bool>,
    /// A server proved who it is.
    proven: bool,
    /// The same through SkyMux. `None` where that says nothing more.
    through: Option<bool>,
}

const FINE: Findings = Findings {
    has_network: true,
    plain_web: Some(true),
    proven: true,
    through: None,
};

fn judge(found: Findings) -> Trouble {
    match found {
        Findings {
            proven: true,
            through: Some(false),
            ..
        } => Trouble::Server,
        Findings { proven: true, .. } => Trouble::None,
        Findings {
            plain_web: Some(false),
            ..
        } => Trouble::SignIn,
        Findings {
            has_network: false, ..
        } => Trouble::NoNetwork,
        Findings {
            plain_web: None, ..
        } => Trouble::NoInternet,
        Findings {
            plain_web: Some(true),
            ..
        } => Trouble::Unsure,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Why {
    Follow,
    Glance,
    PageFailed,
}

struct Seen {
    verdict: Trouble,
    received: u64,
    sent: u64,
    failed_dials: u64,
    /// The last time that anything showed a working connection.
    proof_at: Option<Instant>,
    /// Sent since then, with no answer.
    unanswered_since: Option<Instant>,
    tried_at: Option<Instant>,
    trouble_since: Option<Instant>,
    running: usize,
    /// When the internet was found working again while the relay still didn't answer.
    internet_since: Option<Instant>,
}

pub(crate) struct Lookout {
    mode: Mode,
    http_proxy: SocketAddr,
    /// Whether other hosts may be asked without the relay. They would see this device's own address.
    may_go_around: bool,
    targets: Targets,
    seen: Mutex<Seen>,
    changed: Notify,
}

impl Lookout {
    pub(crate) fn new(
        mode: Mode,
        http_proxy: SocketAddr,
        may_go_around: bool,
        targets: Targets,
    ) -> Arc<Self> {
        Arc::new(Self {
            mode,
            http_proxy,
            may_go_around,
            targets,
            seen: Mutex::new(Seen {
                verdict: Trouble::Checking,
                received: 0,
                sent: 0,
                failed_dials: 0,
                proof_at: None,
                unanswered_since: None,
                tried_at: None,
                trouble_since: None,
                running: 0,
                internet_since: None,
            }),
            changed: Notify::new(),
        })
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What is known now, at once. Starts a look in the background if something is odd, or if the last
    /// good sign is old. That one costs about a kilobyte.
    pub(crate) fn glance(self: &Arc<Self>, status: &Status) -> Trouble {
        self.look(status, Why::Glance)
    }

    /// Calls `on_change` with each new cause, for as long as SkyMux runs. Sends nothing while nothing is
    /// odd, so a connection that breaks while nobody uses it goes unnoticed.
    pub(crate) async fn follow(self: Arc<Self>, on_change: impl Fn(Trouble)) {
        let mut told = Trouble::None;
        {
            let mut seen = self.seen();
            seen.proof_at.get_or_insert_with(Instant::now);
            self.set(&mut seen, Trouble::None);
        }
        loop {
            tokio::time::sleep(LISTEN).await;
            let now = self.look(&self.mode.status().await, Why::Follow);
            if now != told && now != Trouble::Checking {
                told = now;
                on_change(now);
            }
        }
    }

    /// For a page that just failed: waits for a look that began after the failure.
    pub(crate) async fn explain(self: &Arc<Self>) -> Trouble {
        // What arrived before the question proves nothing about now.
        self.look(&self.mode.status().await, Why::Follow);
        let asked = Instant::now();
        let deadline = tokio::time::Instant::now() + TIMEOUT + Duration::from_secs(1);
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let verdict = self.look(&self.mode.status().await, Why::PageFailed);
            let is_new = self.seen().proof_at.is_some_and(|at| at >= asked);
            if is_new || !matches!(verdict, Trouble::None | Trouble::Checking) {
                return verdict;
            }
            tokio::select! {
                () = &mut changed => {}
                () = tokio::time::sleep(RETRY) => {}
                () = tokio::time::sleep_until(deadline) => return self.seen().verdict,
            }
        }
    }

    fn look(self: &Arc<Self>, status: &Status, why: Why) -> Trouble {
        let now = Instant::now();
        let metrics = &status.metrics;
        let is_relay = matches!(self.mode, Mode::Relay(_));
        let mut seen = self.seen();
        let is_first = seen.tried_at.is_none() && seen.proof_at.is_none();
        let got_more = metrics.bytes_rx > seen.received && !is_first;
        let failed_dials = status.direct.as_ref().map_or(0, |d| d.failed_dials);
        let sent_more = metrics.bytes_tx > seen.sent || failed_dials > seen.failed_dials;
        seen.failed_dials = failed_dials;
        seen.received = metrics.bytes_rx;
        seen.sent = metrics.bytes_tx;
        // Only the relay can send something that counts here, but without one a sign-in page counts too.
        if got_more && (is_relay || seen.verdict != Trouble::SignIn) {
            seen.proof_at = Some(now);
            seen.unanswered_since = None;
            seen.internet_since = None;
            self.set(&mut seen, Trouble::None);
        } else if sent_more && seen.unanswered_since.is_none() {
            seen.unanswered_since = Some(now);
        }
        let older = |at: Option<Instant>, limit| at.is_none_or(|at| now - at > limit);
        let is_silent = seen
            .unanswered_since
            .is_some_and(|since| now - since > SILENCE);
        let is_cut = is_relay && metrics.healthy_carriers == 0;
        let is_refused = metrics
            .last_failure
            .as_ref()
            .is_some_and(|f| f.reason == ConnectFailureReason::PassRejected);
        if is_cut && is_refused {
            self.set(&mut seen, Trouble::Refused);
            return Trouble::Refused;
        }
        if seen.verdict == Trouble::None && (is_silent || is_cut) {
            self.set(&mut seen, Trouble::Checking);
        }
        let is_calm = seen.verdict == Trouble::None;
        let wants =
            why == Why::PageFailed || !is_calm || why == Why::Glance && older(seen.proof_at, STALE);
        let lasted = seen
            .trouble_since
            .map_or(Duration::ZERO, |since| now - since);
        let pause = if lasted > PATIENT_AFTER {
            (lasted / 10).min(SLOWEST_RETRY)
        } else {
            RETRY
        };
        if wants && seen.running < MOST_TRIES && older(seen.tried_at, pause) {
            seen.tried_at = Some(now);
            seen.running += 1;
            let is_light = is_calm && why != Why::PageFailed;
            tokio::spawn(self.clone().try_once(now, is_light));
        }
        seen.verdict
    }

    fn set(&self, seen: &mut Seen, verdict: Trouble) {
        if verdict == Trouble::None {
            seen.trouble_since = None;
        } else {
            seen.trouble_since.get_or_insert_with(Instant::now);
        }
        if seen.verdict != verdict {
            seen.verdict = verdict;
            self.changed.notify_waiters();
        }
    }

    async fn try_once(self: Arc<Self>, began: Instant, is_light: bool) {
        // Enough while nothing is odd. A network that fakes this answer shows itself at the next page.
        let is_fine = is_light
            && if self.may_go_around {
                ports::check_portal(&self.targets, SILENCE).await == Some(true)
            } else {
                self.works_through().await
            };
        let found = if is_fine {
            FINE
        } else {
            if is_light {
                self.set(&mut self.seen(), Trouble::Checking);
            }
            self.find().await
        };
        let mut seen = self.seen();
        seen.running -= 1;
        // A try that began before the last good sign fails for a reason that has passed.
        if !found.proven && seen.proof_at.is_some_and(|at| at > began) {
            return;
        }
        let now = Instant::now();
        let mut verdict = judge(found);
        match verdict {
            Trouble::None => {
                seen.proof_at = Some(now);
                seen.unanswered_since = None;
                seen.internet_since = None;
            }
            Trouble::Server => {
                if now - *seen.internet_since.get_or_insert(now) < RELAY_GRACE {
                    verdict = Trouble::Checking;
                }
            }
            _ => seen.internet_since = None,
        }
        self.set(&mut seen, verdict);
        self.changed.notify_waiters();
    }

    async fn find(&self) -> Findings {
        if !self.may_go_around {
            let works = self.works_through().await;
            return Findings {
                has_network: has_network(),
                plain_web: Some(true),
                proven: works,
                through: Some(works),
            };
        }
        let proven = async {
            // The first that proves itself is enough.
            let mut tries = JoinSet::new();
            for target in &self.targets.ports {
                let (target, tls) = (target.clone(), self.targets.tls.clone());
                tries.spawn(async move {
                    ports::check(target, tls, TIMEOUT).await.result == PortCheck::Works
                });
            }
            while let Some(works) = tries.join_next().await {
                if works.unwrap_or(false) {
                    return true;
                }
            }
            false
        };
        let through = async {
            match self.mode {
                Mode::Relay(_) => Some(self.works_through().await),
                Mode::Direct(_) => None,
            }
        };
        let without = async {
            let plain_web = ports::check_portal(&self.targets, TIMEOUT);
            tokio::pin!(plain_web, proven);
            // An answer that proves itself settles it. A sign-in page is sure only once both are in.
            tokio::select! {
                yes = &mut proven => {
                    let plain_web = if yes { None } else { plain_web.await };
                    (plain_web, yes)
                }
                web = &mut plain_web => (web, proven.await),
            }
        };
        tokio::pin!(through, without);
        let ((plain_web, proven), through) = tokio::select! {
            found = &mut without => {
                // Without internet there is nothing to learn from waiting for the relay.
                let through = if found.1 { through.await } else { Some(false) };
                (found, through)
            }
            // The relay answers for the whole way.
            worked = &mut through => match worked {
                Some(true) => ((None, true), worked),
                _ => (without.await, worked),
            },
        };
        Findings {
            has_network: has_network(),
            plain_web,
            proven,
            through,
        }
    }

    /// The same as a browser does for a page.
    async fn works_through(&self) -> bool {
        let Some(target) = self.targets.ports.first() else {
            return false;
        };
        let work = async {
            let mut stream = TcpStream::connect(self.http_proxy).await.ok()?;
            let at = format!("{}:{}", target.host, target.port);
            let ask = format!("CONNECT {at} HTTP/1.1\r\nHost: {at}\r\n\r\n");
            stream.write_all(ask.as_bytes()).await.ok()?;
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.ok()?);
                if head.len() > 4096 {
                    return None;
                }
            }
            let name = parse_server_name(&target.host).ok()?;
            let tls = TlsConnector::from(self.targets.tls.clone());
            tls.connect(name, stream).await.ok()
        };
        matches!(timeout(TIMEOUT, work).await, Ok(Some(_)))
    }
}

/// Sends nothing: it only asks the system for a way out.
fn has_network() -> bool {
    [
        ("0.0.0.0:0", "1.1.1.1:443"),
        ("[::]:0", "[2606:4700:4700::1111]:443"),
    ]
    .iter()
    .any(|(here, there)| UdpSocket::bind(here).is_ok_and(|socket| socket.connect(there).is_ok()))
}

/// Three hosts of different companies, and the plain page that networks answer themselves.
pub(crate) fn targets() -> Targets {
    let https = |host: &str| PortTarget {
        host: host.to_string(),
        port: 443,
        ssh: false,
    };
    Targets {
        ports: vec![
            https("one.one.one.one"),
            https("www.google.com"),
            https("www.apple.com"),
        ],
        ..Targets::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_culprit_only_with_proof_from_outside_the_relay() {
        let nothing = Findings {
            has_network: true,
            plain_web: None,
            proven: false,
            through: Some(false),
        };
        assert_eq!(judge(nothing), Trouble::NoInternet);
        let found = Findings {
            has_network: false,
            ..nothing
        };
        assert_eq!(judge(found), Trouble::NoNetwork);
        let found = Findings {
            plain_web: Some(false),
            ..nothing
        };
        assert_eq!(judge(found), Trouble::SignIn);
        // Plain pages arrive, but no server can prove itself. That may be anything.
        let found = Findings {
            plain_web: Some(true),
            ..nothing
        };
        assert_eq!(judge(found), Trouble::Unsure);
        let internet = Findings {
            proven: true,
            ..nothing
        };
        assert_eq!(judge(internet), Trouble::Server);
        let found = Findings {
            through: Some(true),
            ..internet
        };
        assert_eq!(judge(found), Trouble::None);
        let found = Findings {
            through: None,
            ..internet
        };
        assert_eq!(judge(found), Trouble::None);
    }

    /// Answers every plain request with `reply`, and hangs up on everything else.
    async fn network(reply: &'static str) -> Targets {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut start = [0; 3];
                if stream.read_exact(&mut start).await.is_ok() && &start == b"GET" {
                    let _ = stream.write_all(reply.as_bytes()).await;
                }
            }
        });
        let host = "127.0.0.1".to_string();
        Targets {
            portal_host: host.clone(),
            portal_port: port,
            ports: vec![PortTarget {
                host,
                port,
                ssh: false,
            }],
            ..Targets::default()
        }
    }

    async fn explain(reply: &'static str) -> Trouble {
        let mode = Mode::from(Arc::new(crate::direct::DirectAccelerator::new()));
        let nowhere = SocketAddr::from(([127, 0, 0, 1], 9));
        Lookout::new(mode, nowhere, true, network(reply).await)
            .explain()
            .await
    }

    #[tokio::test]
    async fn a_failed_page_gets_a_cause_from_a_look_of_its_own() {
        let portal = "HTTP/1.1 302 Found\r\nLocation: http://wifi.test/\r\n\r\n";
        assert_eq!(explain(portal).await, Trouble::SignIn);
        // A network that fakes the plain answer still proves nothing.
        let faked = explain("HTTP/1.1 204 No Content\r\n\r\n").await;
        assert!(matches!(faked, Trouble::Unsure | Trouble::NoNetwork));
        assert_ne!(explain("").await, Trouble::None);
    }

    #[tokio::test]
    async fn asks_nobody_outside_when_everything_has_to_go_through_the_relay() {
        let mode = Mode::from(Arc::new(crate::direct::DirectAccelerator::new()));
        let nowhere = SocketAddr::from(([127, 0, 0, 1], 9));
        let targets = network("HTTP/1.1 302 Found\r\n\r\n").await;
        let found = Lookout::new(mode, nowhere, false, targets).explain().await;
        assert!(matches!(found, Trouble::Unsure | Trouble::NoNetwork));
    }
}
