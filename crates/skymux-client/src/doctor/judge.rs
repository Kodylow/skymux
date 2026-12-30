//! Decides which part of the connection is to blame. Every cause is weighed in the same unit, the
//! seconds it adds to opening an ordinary web page, so the worst one comes first and small ones
//! are left out.

use super::evidence::{Evidence, Load, NameServer, Point, Span, Track};
use crate::radio_info::RadioInfo;
use crate::recorder::measure::round;
use serde::{Deserialize, Serialize};
use skymux_proto::checkup::Cause;

/// An ordinary page: about this many bytes, answers that have to be waited for one after another,
/// and names that have to be looked up one after another.
const PAGE_MBIT: f64 = 20.0;
const PAGE_WAITS: f64 = 10.0;
const PAGE_LOOKUPS: f64 = 3.0;
/// Packets in each of those answers whose loss would hold the page up.
const PACKETS_PER_WAIT: f64 = 10.0;
/// Extra wait before a lost packet is sent again.
const RESEND_MS: f64 = 200.0;
/// What a page costs that fails to load, or loads only after a time-out.
const BROKEN: f64 = 10.0;

/// A cause has to add this much to a page before it is worth a person's time.
const WORTH_NAMING: f64 = 0.5;
/// What a good connection has, which no cause is blamed for.
const GOOD_WIFI_MS: f64 = 8.0;
const GOOD_LINE_MS: f64 = 60.0;
/// The usual distance beyond the router, and the most that isn't a satellite far above.
const NEAR_LINE_MS: f64 = 30.0;
const FARTHEST_LINE_MS: f64 = 400.0;
const GOOD_NAMES_MS: f64 = 80.0;
const GOOD_QUEUE_MS: f64 = 60.0;
const GOOD_MBPS: f64 = 25.0;
/// Round trip above which connections are still speeding up when the check ends.
const SLOW_START_MS: f64 = 200.0;
/// Share of the time that something on a home's connection is busy enough to fill its queue.
const OFTEN_BUSY: f64 = 0.4;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    pub cause: Cause,
    /// Seconds it adds to an ordinary page, estimated from what was measured.
    pub page_seconds: f64,
}

/// The answer, worst cause first. No causes means that the connection is fine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Verdict {
    pub findings: Vec<Finding>,
    pub download_mbps: Option<f64>,
    pub upload_mbps: Option<f64>,
    /// Round trip to the router and to the internet on a quiet link.
    pub wifi_ms: Option<f64>,
    pub internet_ms: Option<f64>,
    /// Round trip to the internet while the link is full, in the worse direction.
    pub busy_ms: Option<f64>,
    /// What the Wi-Fi radio reported during the check.
    #[serde(default, skip_serializing_if = "RadioInfo::is_empty")]
    pub radio: RadioInfo,
    /// Plain-language identification of this Wi-Fi and network environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_summary: Option<String>,
}

pub fn judge(e: &Evidence) -> Verdict {
    let mut verdict = Verdict {
        radio: e.radio.clone(),
        ..Verdict::default()
    };
    if e.signed_in == Some(false) {
        verdict.add(Cause::SignInNeeded, BROKEN * 2.0);
        verdict.network_summary = summarize_network(&e.radio, &verdict);
        return verdict;
    }
    let link = Link::new(e);
    verdict.download_mbps = link.down;
    verdict.upload_mbps = link.up;
    verdict.wifi_ms = link.router.quiet.map(|w| round(w.median, 1));
    verdict.internet_ms = link.internet.quiet.map(|w| round(w.median, 1));
    verdict.busy_ms = [link.internet.down, link.internet.up]
        .into_iter()
        .flatten()
        .map(|w| round(w.last.median, 1))
        .max_by(f64::total_cmp);
    if link.internet.quiet.is_none() && e.signed_in.is_none() {
        verdict.add(Cause::Offline, BROKEN * 2.0);
        verdict.network_summary = summarize_network(&e.radio, &verdict);
        return verdict;
    }

    link.blame(&mut verdict);
    radio_insights(e, &link, &mut verdict);
    names(e, &link, &mut verdict);
    whole_or_nothing(e, &mut verdict);
    far_ends(e, &link, &mut verdict);

    verdict.findings.retain(|f| f.page_seconds >= WORTH_NAMING);
    verdict
        .findings
        .sort_by(|a, b| b.page_seconds.total_cmp(&a.page_seconds));
    verdict.network_summary = summarize_network(&e.radio, &verdict);
    verdict
}

impl Verdict {
    /// Whether nothing on the internet can be reached yet, so there is no speed to talk about.
    pub fn is_blocked(&self) -> bool {
        let worst = self.findings.first().map(|f| f.cause);
        matches!(worst, Some(Cause::SignInNeeded | Cause::Offline))
    }

    /// Whether delays could be measured. Without them, finding no cause proves nothing.
    pub fn is_complete(&self) -> bool {
        self.is_blocked() || self.internet_ms.is_some()
    }

    fn add(&mut self, cause: Cause, page_seconds: f64) {
        self.findings.push(Finding {
            cause,
            page_seconds: round(page_seconds, 1),
        });
    }
}

/// Small packets to one place during one stretch of the check.
#[derive(Debug, Clone, Copy)]
struct Window {
    floor: f64,
    median: f64,
    mean: f64,
    /// Between the fastest and the slowest tenth.
    spread: f64,
    /// The least and the most that the lost packets prove.
    loss: f64,
    most_loss: f64,
    sent: usize,
}

impl Window {
    fn of(tracks: &[&Track], span: Span) -> Option<Self> {
        let mut answers = Vec::new();
        let mut sent = 0usize;
        for track in tracks {
            for (at, rtt) in track.sent_ms.iter().zip(&track.rtt_ms) {
                if (span.from..span.to).contains(at) {
                    sent += 1;
                    answers.extend(rtt);
                }
            }
        }
        answers.sort_by(f64::total_cmp);
        Some(Self {
            floor: *answers.first()?,
            median: answers[answers.len() / 2],
            spread: answers[answers.len() * 9 / 10] - answers[answers.len() / 10],
            mean: answers.iter().sum::<f64>() / answers.len() as f64,
            loss: share(sent - answers.len(), sent, -1.0),
            most_loss: share(sent - answers.len(), sent, 1.0),
            sent,
        })
    }

    /// How far the typical answer time wanders within `span`. Chance variation evens out, but a
    /// queue that others fill and drain shows.
    fn drift(tracks: &[&Track], span: Span) -> f64 {
        const PARTS: u32 = 6;
        let step = (span.to - span.from) / f64::from(PARTS);
        let medians = (0..PARTS).filter_map(|i| {
            let from = span.from + step * f64::from(i);
            let part = Span {
                from,
                to: from + step,
            };
            Some(Self::of(tracks, part)?.median)
        });
        let mut medians: Vec<f64> = medians.collect();
        medians.sort_by(f64::total_cmp);
        // Our own first requests can fill a slow line for one part, so a single one proves nothing.
        match medians[..] {
            [_, low, .., high, _] => high - low,
            _ => 0.0,
        }
    }
}

/// The least (`side` -1) or most (`side` 1) that `lost` of `sent` proves, being wrong one time in
/// ten. One packet lost by chance proves nothing.
fn share(lost: usize, sent: usize, side: f64) -> f64 {
    const Z: f64 = 1.28;
    let (n, p) = (sent as f64, lost as f64 / sent as f64);
    let centre = p + Z * Z / (2.0 * n);
    let spread = Z * (p * (1.0 - p) / n + Z * Z / (4.0 * n * n)).sqrt();
    ((centre + side * spread) / (1.0 + Z * Z / n)).clamp(0.0, 1.0)
}

/// The same place while the link was quiet and while it was full.
#[derive(Debug, Clone, Copy, Default)]
struct Place {
    quiet: Option<Window>,
    down: Option<Full>,
    up: Option<Full>,
}

/// Round trips near the end of a transfer, in its third and its last quarter.
#[derive(Debug, Clone, Copy)]
struct Full {
    before: Window,
    last: Window,
    quarter_seconds: f64,
}

impl Full {
    fn of(tracks: &[&Track], span: Span) -> Option<Self> {
        let quarter = (span.to - span.from) / 4.0;
        let part = |i: f64| Span {
            from: span.from + quarter * i,
            to: span.from + quarter * (i + 1.0),
        };
        // Some routers answer only once a second, so a quarter can be empty.
        let (before, last) = (Window::of(tracks, part(2.0)), Window::of(tracks, part(3.0)));
        Some(Self {
            before: before.or(last)?,
            last: last.or(before)?,
            quarter_seconds: quarter / 1000.0,
        })
    }

    /// The round trip once the transfer has gone on for a few seconds more. While nothing is lost
    /// the queue isn't full yet, so it keeps growing.
    fn later(self) -> f64 {
        const SECONDS_MORE: f64 = 4.0;
        let (before, last) = (self.before.median, self.last.median);
        let growing = (last - before) / self.quarter_seconds.max(0.1);
        if self.last.loss > 0.02 || growing <= 0.0 {
            return last.max(before);
        }
        last + (growing * SECONDS_MORE).min(last * 2.0)
    }
}

struct Link<'a> {
    evidence: &'a Evidence,
    router: Place,
    internet: Place,
    /// How far the delay beyond the router wanders on a quiet link.
    drift: f64,
    /// How much one download delays everything else.
    one_growth: f64,
    down: Option<f64>,
    up: Option<f64>,
    one: Option<f64>,
}

impl<'a> Link<'a> {
    fn new(e: &'a Evidence) -> Self {
        let place = |tracks: &[&Track]| Place {
            quiet: Window::of(tracks, e.quiet),
            down: Full::of(tracks, e.download.span),
            up: Full::of(tracks, e.upload.span),
        };
        let (router, internet) = (answering(e, Point::Router), answering(e, Point::Internet));
        let median = |span| Window::of(&internet, span).map_or(0.0, |w| w.median);
        Self {
            router: place(&router),
            internet: place(&internet),
            drift: Window::drift(&internet, e.quiet) - Window::drift(&router, e.quiet),
            one_growth: median(settled(e.one_download.span)) - median(e.quiet),
            down: speed(&e.download),
            up: speed(&e.upload),
            one: speed(&e.one_download),
            evidence: e,
        }
    }

    /// Splits delay, loss and speed between the Wi-Fi and the line behind it.
    fn blame(&self, verdict: &mut Verdict) {
        let Some(net) = self.internet.quiet else {
            return;
        };
        // An answer from further away passed the router too, so it bounds the router's share.
        let wifi = self.router.quiet.map(|r| Window {
            floor: r.floor.min(net.floor),
            median: r.median.min(net.median),
            mean: r.mean.min(net.mean),
            spread: r.spread.min(net.spread),
            loss: r.loss.min(net.loss),
            ..r
        });
        let wifi_mean = wifi.map_or(0.0, |w| w.mean);

        let is_router_heard = wifi.is_some_and(|w| w.sent >= 20);
        // Beyond the router: what stays the same is distance, and what comes and goes is a queue.
        let line_mean = net.mean - wifi_mean;
        let line_floor = net.floor - wifi.map_or(0.0, |w| w.floor);
        let line_spread = net.spread - wifi.map_or(0.0, |w| w.spread);
        let is_queue = line_floor < FARTHEST_LINE_MS
            && (self.drift > 4.0_f64.max(line_mean * 0.05)
                || (is_router_heard && line_spread > 5.0_f64.max(line_mean * 0.08)));
        let line_queue = if is_queue {
            line_mean - NEAR_LINE_MS
        } else {
            0.0
        };
        let (wifi_down, line_down) = self.growth(self.internet.down, self.router.down);
        let (wifi_up, line_up) = self.growth(self.internet.up, self.router.up);
        // Blame the line only for what the Wi-Fi can't explain. A router that says little leaves
        // the loss open, so it goes where the delay is.
        let (wifi_loss, wifi_explains) = match wifi {
            Some(w) if is_router_heard && w.loss > 0.0 => (w.loss, w.most_loss),
            Some(_) if !is_router_heard && wifi_down > line_down + 10.0 => (net.loss, net.loss),
            _ => (0.0, 0.0),
        };
        let line_loss = (1.0 - (1.0 - net.loss) / (1.0 - wifi_explains).max(0.01)).max(0.0);

        let busy = self.busy_device();
        let mut wifi_cost = waits(wifi_mean - GOOD_WIFI_MS) + losses(wifi_loss, net.median);
        let mut line_cost = 0.0;
        // Over a long way, a few seconds are too short to reach full speed.
        let is_speed_known = net.median < SLOW_START_MS || wifi_down + line_down > GOOD_QUEUE_MS;
        if let Some(down) = self.down.filter(|_| is_speed_known) {
            let slow = PAGE_MBIT / down.max(0.05) - PAGE_MBIT / GOOD_MBPS;
            // The queue builds up in front of the narrowest part.
            if wifi_down > line_down && wifi_down > 10.0 {
                wifi_cost += slow.max(0.0);
            } else {
                line_cost += slow.max(0.0);
            }
        }

        let queue = [(wifi_down, line_down), (wifi_up, line_up)];
        let line_bloat = queue.iter().map(|q| q.1).fold(0.0, f64::max);
        let wifi_bloat = queue.iter().map(|q| q.0).fold(0.0, f64::max);
        wifi_cost += waits(wifi_bloat - GOOD_QUEUE_MS) * OFTEN_BUSY;
        let queue_cost = waits(line_bloat - GOOD_QUEUE_MS) * OFTEN_BUSY;
        verdict.add(Cause::RouterQueue, queue_cost);

        let standing = waits(line_queue);
        // Lost packets cost more the further away everything is. That extra is the distance's.
        let loss_cost = losses(line_loss, net.median.min(GOOD_LINE_MS));
        let far_loss_cost = losses(line_loss, net.median) - loss_cost;
        // What a page's few connections get next to someone else's many.
        let small_share = self
            .one
            .map_or(0.0, |one| {
                PAGE_MBIT / (one.max(0.05) * 3.0) - PAGE_MBIT / GOOD_MBPS
            })
            .max(line_cost);
        if busy {
            // The app fills the queues on the way, so what they cost is the app's doing.
            let waiting = waits(line_mean - NEAR_LINE_MS);
            let cost = waiting + loss_cost + small_share + wifi_cost;
            verdict.add(Cause::BackgroundApp, cost.max(WORTH_NAMING));
            return;
        }
        if standing >= 0.15 {
            let cost = standing + loss_cost + small_share + queue_cost;
            verdict.add(Cause::OthersBusy, cost);
        } else {
            if let (Some(one), Some(down)) = (self.one, self.down) {
                // Eight connections then get about eight times as much, give or take what a short
                // test of a slow connection is off by. One on its own neither speeds up further nor
                // delays anything else.
                let is_limited = one < 6.0
                    && (one * 3.0..one * 16.0).contains(&down)
                    && is_steady(&self.evidence.one_download)
                    && self.one_growth < 10.0
                    && losses(net.loss, net.median) < WORTH_NAMING;
                if is_limited && is_speed_known {
                    let cost = PAGE_MBIT / (one * 2.0) - PAGE_MBIT / GOOD_MBPS;
                    verdict.add(Cause::ConnectionLimit, cost);
                    line_cost = 0.0;
                }
            }
            // A narrow line builds up a queue. Without one, the lost packets are what slows it.
            if line_down > 10.0 || loss_cost < WORTH_NAMING {
                verdict.add(Cause::SlowLine, line_cost);
            }
            let far = waits(line_floor - GOOD_LINE_MS);
            if far >= WORTH_NAMING {
                verdict.add(Cause::FarLink, far + far_loss_cost);
                verdict.add(Cause::LineLoss, loss_cost);
            } else {
                verdict.add(Cause::LineLoss, loss_cost + far_loss_cost);
            }
        }
        verdict.add(why_slow(&self.evidence.radio), wifi_cost);
    }

    /// How much longer answers take on a full link, over the Wi-Fi and over the line behind it.
    fn growth(&self, internet: Option<Full>, router: Option<Full>) -> (f64, f64) {
        let grown = |full: Option<Full>, quiet: Option<Window>| match (full, quiet) {
            (Some(full), Some(quiet)) => (full.later() - quiet.floor).max(0.0),
            _ => 0.0,
        };
        let total = grown(internet, self.internet.quiet);
        let wifi = grown(router, self.router.quiet).min(total);
        (wifi, total - wifi)
    }

    /// Whether other apps on this device were moving a lot while we were quiet.
    fn busy_device(&self) -> bool {
        let Some(traffic) = self.evidence.quiet_traffic else {
            return false;
        };
        let seconds = self.evidence.quiet.seconds().max(0.1);
        let mbps = |bytes: u64| bytes as f64 * 8.0 / 1e6 / seconds;
        let share = |moved: u64, speed: Option<f64>| {
            let moved = mbps(moved);
            moved > 0.3 && moved > 0.25 * (moved + speed.unwrap_or(0.0))
        };
        share(traffic.received, self.down) || share(traffic.sent, self.up)
    }
}

/// What makes the Wi-Fi slow, as far as the radio tells. Each comes with other advice.
fn why_slow(radio: &RadioInfo) -> Cause {
    if radio.sticky_ap_gain_db().is_some() {
        return Cause::StickyAccessPoint;
    }
    if radio.is_asymmetric_tx() {
        return Cause::WeakUploadLink;
    }
    if radio.has_better_band() {
        return Cause::BetterBandAvailable;
    }
    match (radio.is_weak(), radio.is_slow_band()) {
        (Some(true), _) => Cause::WeakSignal,
        (_, Some(true)) => Cause::SlowBand,
        (Some(false), Some(false)) if radio.is_crowded_channel() => Cause::CrowdedChannel,
        (Some(false), Some(false)) => Cause::CrowdedWifi,
        _ if radio.is_crowded_channel() => Cause::CrowdedChannel,
        _ => Cause::Wifi,
    }
}

/// Additional Wi-Fi and device-side problems that the radio & OS directly prove, even when the
/// quiet router ping alone looks borderline.
fn radio_insights(e: &Evidence, link: &Link, verdict: &mut Verdict) {
    let radio = &e.radio;
    let has_cause = |verdict: &Verdict, cause: Cause| {
        verdict
            .findings
            .iter()
            .any(|f| f.cause == cause && f.page_seconds >= WORTH_NAMING)
    };
    let wifi_spread = link.router.quiet.map_or(0.0, |w| w.spread);

    if let Some(gain) = radio.sticky_ap_gain_db() {
        if !has_cause(verdict, Cause::StickyAccessPoint) {
            let cost = (f64::from(gain) / 10.0).clamp(0.7, 3.0);
            verdict.add(Cause::StickyAccessPoint, cost);
        }
    }
    if radio.is_asymmetric_tx() && !has_cause(verdict, Cause::WeakUploadLink) {
        verdict.add(Cause::WeakUploadLink, 1.2);
    }
    if radio.has_better_band() && !has_cause(verdict, Cause::BetterBandAvailable) {
        verdict.add(Cause::BetterBandAvailable, 0.8);
    }
    if radio.is_crowded_channel() && !has_cause(verdict, Cause::CrowdedChannel) {
        let count = radio.same_channel_aps.unwrap_or(4);
        let cost = ((f64::from(count) - 2.0) * 0.35).clamp(0.6, 2.5);
        verdict.add(Cause::CrowdedChannel, cost);
    }
    if radio.is_slow_band() == Some(true)
        && radio.bluetooth_active == Some(true)
        && wifi_spread > 8.0
    {
        verdict.add(Cause::BluetoothInterference, 0.7);
    }
    if radio.power_save == Some(true)
        && (verdict.wifi_ms.is_some_and(|ms| ms > GOOD_WIFI_MS)
            || verdict.download_mbps.is_some_and(|mbps| mbps < GOOD_MBPS))
    {
        verdict.add(Cause::LowPowerMode, 0.6);
    }
}

fn summarize_network(radio: &RadioInfo, verdict: &Verdict) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(summary) = radio.summary() {
        parts.push(summary);
    }
    if verdict
        .findings
        .iter()
        .any(|f| f.cause == Cause::SignInNeeded)
    {
        parts.push("Captive portal Wi-Fi".to_string());
    } else if verdict.findings.iter().any(|f| f.cause == Cause::FarLink) {
        parts.push("Satellite or long-distance link".to_string());
    } else if verdict
        .findings
        .iter()
        .any(|f| f.cause == Cause::ConnectionLimit)
    {
        parts.push("Per-connection throttled Wi-Fi".to_string());
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Tracks that got answers. A target that never answers is blocked, which says nothing.
fn answering(e: &Evidence, point: Point) -> Vec<&Track> {
    let mut tracks: Vec<_> = e
        .tracks
        .iter()
        .filter(|t| t.point == point && t.rtt_ms.iter().any(Option::is_some))
        .collect();
    // A router is asked in several ways. The one with the most answers tells the most.
    if point == Point::Router {
        tracks.sort_by_key(|t| std::cmp::Reverse(t.rtt_ms.iter().flatten().count()));
        tracks.truncate(1);
    }
    tracks
}

/// The later part of a transfer, once it has filled the link.
fn settled(span: Span) -> Span {
    Span {
        from: span.from + (span.to - span.from) * 0.5,
        to: span.to,
    }
}

/// Megabits a second over the later part of a transfer.
fn speed(load: &Load) -> Option<f64> {
    let span = settled(load.span);
    let start = load.progress.iter().find(|(at, _)| *at >= span.from)?;
    let end = load.progress.last()?;
    let seconds = (end.0 - start.0) / 1000.0;
    (seconds > 0.0 && end.1 > 0).then(|| round((end.1 - start.1) as f64 * 8.0 / 1e6 / seconds, 2))
}

/// Whether a transfer had stopped speeding up, as it does when something holds it back.
fn is_steady(load: &Load) -> bool {
    let moved_by = |part: f64| {
        let when = load.span.from + (load.span.to - load.span.from) * part;
        let past = load.progress.iter().find(|(at, _)| *at >= when);
        past.or(load.progress.last()).map_or(0, |(_, bytes)| *bytes) as f64
    };
    let (middle, late, end) = (moved_by(0.4), moved_by(0.7), moved_by(1.0));
    end - late < (late - middle) * 1.5
}

fn waits(extra_ms: f64) -> f64 {
    extra_ms.max(0.0) * PAGE_WAITS / 1000.0
}

/// Seconds that lost packets add to a page.
fn losses(loss: f64, rtt_ms: f64) -> f64 {
    let hit = 1.0 - (1.0 - loss.clamp(0.0, 1.0)).powf(PACKETS_PER_WAIT);
    let resending = hit * PAGE_WAITS * (rtt_ms + RESEND_MS) / 1000.0;
    // Connections also slow down at every loss: Mathis' formula, for four at once. Half of what
    // was lost there and back was lost on the way down.
    let packet_mbit = 1460.0 * 8.0 / 1e6;
    let each = 1.22 * packet_mbit / (rtt_ms.max(5.0) / 1000.0) / (loss / 2.0).max(1e-6).sqrt();
    resending + (PAGE_MBIT / (4.0 * each) - PAGE_MBIT / GOOD_MBPS).max(0.0)
}

fn names(e: &Evidence, link: &Link, verdict: &mut Verdict) {
    const NO_ANSWER_MS: f64 = 5000.0;
    let Some(own) = &e.own_names else { return };
    let loss = link.internet.quiet.map_or(0.0, |w| w.loss);
    let rtt = link.internet.quiet.map_or(0.0, |w| w.median);
    let wait = |server: &NameServer| {
        let asked = server.answer_ms.len();
        if asked == 0 {
            return None;
        }
        let mut answers: Vec<f64> = server.answer_ms.iter().flatten().copied().collect();
        answers.sort_by(f64::total_cmp);
        let failed = 1.0 - answers.len() as f64 / asked as f64;
        // One lost answer in sixteen can happen to anyone.
        let unexplained = (failed - 2.0 * loss - 1.0 / 16.0).max(0.0);
        let usual = answers.get(answers.len() / 2).copied().unwrap_or(0.0);
        Some(usual + unexplained * NO_ANSWER_MS)
    };
    if let Some(own) = wait(own) {
        // A slow link delays every name server alike.
        let public = wait(&e.public_names).filter(|ms| *ms < NO_ANSWER_MS / 4.0);
        let extra = own - public.unwrap_or(0.0).max(rtt) - GOOD_NAMES_MS;
        verdict.add(Cause::SlowNames, extra.max(0.0) * PAGE_LOOKUPS / 1000.0);
    }
}

/// Faults that make pages fail or hang instead of slowing them down a little.
fn whole_or_nothing(e: &Evidence, verdict: &mut Verdict) {
    let (big, small) = e.big_packets;
    if big == 0 && small >= 2 {
        verdict.add(Cause::BigPacketsLost, BROKEN);
    }
    if e.ipv6.offered && e.ipv6.connect_ms.is_none() {
        // Browsers give IPv6 a head start of a quarter of a second; many apps wait much longer.
        verdict.add(Cause::BrokenIpv6, 1.0);
    }
}

fn far_ends(e: &Evidence, link: &Link, verdict: &mut Verdict) {
    let internet = link.internet.quiet;
    let usual = internet.map_or(0.0, |w| w.median);
    let extra_way = |times: &[Option<f64>]| {
        let mut answers: Vec<f64> = times.iter().flatten().copied().collect();
        answers.sort_by(f64::total_cmp);
        let median = answers.get(answers.len() / 2)?;
        Some(median - usual)
    };
    if let Some(site) = &e.site {
        if let Some(extra) = extra_way(&site.connect_ms) {
            verdict.add(Cause::Route, waits(extra - 60.0));
        }
        let connect = extra_way(&site.connect_ms).map(|extra| extra + usual);
        if let (Some(first_byte), Some(connect)) = (site.first_byte_ms, connect) {
            verdict.add(Cause::SlowSite, (first_byte - connect - 600.0) / 1000.0);
        }
    }
    if let Some(relay) = &e.relay {
        match extra_way(&relay.connect_ms) {
            Some(extra) => verdict.add(Cause::BoostServer, waits(extra - 80.0)),
            None if relay.connect_ms.is_empty() => {}
            None => verdict.add(Cause::BoostServer, BROKEN),
        }
    }
}

#[cfg(test)]
#[path = "judge_tests.rs"]
mod tests;
