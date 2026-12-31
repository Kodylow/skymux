//! What a recording holds, and what the link is like at any moment of it.

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use skymux_client::recorder::{Direction, PacketRun, WifiRecord};
use std::path::Path;

const SCHEMA: &str = "skymux.link-recording.v1";

/// Each list of values repeats once it has run out, so one value stands for a constant.
#[derive(Debug, Clone, Deserialize)]
pub struct Recording {
    pub schema: String,
    pub id: String,
    pub kind: String,
    /// How long the recording is. Outages come again after this time.
    pub seconds: f64,
    /// Time between two values.
    pub step_ms: u64,
    pub down_mbps: Vec<f64>,
    pub up_mbps: Vec<f64>,
    pub rtt_ms: Vec<f64>,
    /// Share of packets lost, 0 to 1, outside of outages.
    pub loss_down: Vec<f64>,
    pub loss_up: Vec<f64>,
    /// Start and length, in milliseconds, of times in which nothing arrives.
    #[serde(default)]
    pub outages_down: Vec<(u64, u64)>,
    #[serde(default)]
    pub outages_up: Vec<(u64, u64)>,
    /// What the queue in front of the link holds when it is full.
    pub queue_ms: f64,
    /// Equipment on the plane answers TCP handshakes itself and carries the data its own way.
    pub splits_tcp: bool,
    /// How much longer than one round trip such equipment takes to get a new connection going.
    #[serde(default)]
    pub split_open_ms: u64,
    /// How much longer a round trip takes for data on such connections than for a packet.
    #[serde(default)]
    pub split_extra_ms: f64,
}

impl Recording {
    /// Reads one recording from a list (`.jsonl`), by its name, or a file made by `skymux record`.
    pub fn load(path: &Path, id: Option<&str>) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {path:?}"))?;
        if let Ok(record) = serde_json::from_str::<WifiRecord>(&text) {
            return Self::from_wifi_record(&record);
        }
        let all = Self::parse_all(&text)?;
        match id {
            Some(id) => all.into_iter().find(|r| r.id == id),
            None if all.len() > 1 => bail!("{path:?} holds {} recordings: name one", all.len()),
            None => all.into_iter().next(),
        }
        .with_context(|| format!("no such recording in {path:?}"))
    }

    pub fn parse_all(text: &str) -> Result<Vec<Self>> {
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .enumerate()
            .map(|(i, line)| {
                let recording: Self =
                    serde_json::from_str(line).with_context(|| format!("line {}", i + 1))?;
                recording
                    .check()
                    .with_context(|| format!("recording {}", recording.id))?;
                Ok(recording)
            })
            .collect()
    }

    fn check(&self) -> Result<()> {
        ensure!(self.schema == SCHEMA, "unknown format {:?}", self.schema);
        ensure!(self.step_ms > 0 && self.seconds > 0.0, "it has no length");
        ensure!(
            self.queue_ms >= 0.0 && self.split_extra_ms >= 0.0,
            "a negative time"
        );
        for (name, values, most) in [
            ("down_mbps", &self.down_mbps, 100_000.0),
            ("up_mbps", &self.up_mbps, 100_000.0),
            ("rtt_ms", &self.rtt_ms, 60_000.0),
            ("loss_down", &self.loss_down, 1.0),
            ("loss_up", &self.loss_up, 1.0),
        ] {
            ensure!(!values.is_empty(), "{name} is empty");
            let good = values.iter().all(|v| (0.0..=most).contains(v));
            ensure!(good, "{name} has a value outside 0 to {most}");
        }
        let moves = |rates: &[f64]| rates.iter().any(|&r| r > 0.0);
        ensure!(
            moves(&self.down_mbps) && moves(&self.up_mbps),
            "nothing ever gets through"
        );
        for outages in [&self.outages_down, &self.outages_up] {
            let ordered = outages.windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0);
            ensure!(ordered, "outages overlap or are out of order");
        }
        Ok(())
    }

    /// What `skymux record` measured. Its packets go there and back, so which way a lost one was
    /// going isn't known: each direction gets half the loss, and all of the outages.
    fn from_wifi_record(record: &WifiRecord) -> Result<Self> {
        let run = record
            .quiet
            .iter()
            .filter(|run| run.answered())
            .max_by_key(|run| run.rtt_ms.len())
            .context("the recording has no packet that was answered")?;
        let interval = record.packet_interval_ms.max(1.0);
        let (outages, loss) = outages(run, interval);
        let mut last = run.rtt_ms.iter().flatten().next().copied().unwrap_or(0.0);
        let rtt_ms = run.rtt_ms.iter().map(|rtt| {
            last = rtt.unwrap_or(last);
            last
        });
        let rates = |direction| -> Result<Vec<f64>> {
            let best = record
                .transfers
                .iter()
                .filter(|t| t.direction == direction && t.mbps.is_some())
                .max_by(|a, b| a.mbps.unwrap_or(0.0).total_cmp(&b.mbps.unwrap_or(0.0)))
                .with_context(|| format!("the recording has no {direction:?} transfer"))?;
            // The first half of a transfer is spent speeding up.
            let progress = &best.progress[best.progress.len() / 2..];
            let steps: Vec<f64> = progress
                .windows(2)
                .map(|w| w[1].saturating_sub(w[0]) as f64 * 8.0 / 500_000.0)
                .collect();
            let whole = best.mbps.unwrap_or(0.0);
            Ok(if steps.iter().any(|&r| r > 0.0) {
                steps
            } else {
                vec![whole]
            })
        };
        // Speeds come every 500 ms and round trips every few, so give both the finer step.
        let step_ms = (interval.round() as u64).max(1);
        let hold = |values: Vec<f64>| -> Vec<f64> {
            let times = (500 / step_ms).max(1) as usize;
            values
                .into_iter()
                .flat_map(|v| std::iter::repeat_n(v, times))
                .collect()
        };
        let recording = Self {
            schema: SCHEMA.into(),
            id: format!("wifi-{}", record.recorded_at),
            kind: "own".into(),
            seconds: run.rtt_ms.len() as f64 * interval / 1000.0,
            step_ms,
            rtt_ms: rtt_ms.collect(),
            down_mbps: hold(rates(Direction::Down)?),
            up_mbps: hold(rates(Direction::Up)?),
            loss_down: vec![loss / 2.0],
            loss_up: vec![loss / 2.0],
            outages_down: outages.clone(),
            outages_up: outages,
            queue_ms: 600.0,
            splits_tcp: record.summary.handshakes_answered_early,
            split_open_ms: 0,
            split_extra_ms: 0.0,
        };
        recording.check()?;
        Ok(recording)
    }
}

/// Two or more packets lost in a row are an outage. The rest is an even share.
fn outages(run: &PacketRun, interval: f64) -> (Vec<(u64, u64)>, f64) {
    let (mut found, mut single, mut since) = (Vec::new(), 0, None);
    for (i, rtt) in run.rtt_ms.iter().chain([&Some(0.0)]).enumerate() {
        match (rtt, since) {
            (None, None) => since = Some(i),
            (Some(_), Some(start)) => {
                if i - start > 1 {
                    let ms = |n: usize| (n as f64 * interval).round() as u64;
                    found.push((ms(start), ms(i) - ms(start)));
                } else {
                    single += 1;
                }
                since = None;
            }
            _ => {}
        }
    }
    (found, f64::from(single) / run.rtt_ms.len().max(1) as f64)
}

/// One direction of a recording.
#[derive(Debug, Clone)]
#[cfg(any(test, target_os = "linux"))]
pub struct Track {
    step: f64,
    /// Bytes per second.
    rates: Vec<f64>,
    round_trips: Vec<f64>,
    loss: Vec<f64>,
    outages: Vec<(f64, f64)>,
    length: f64,
    queue_ms: f64,
    split_extra: f64,
}

#[cfg(any(test, target_os = "linux"))]
impl Track {
    pub fn new(r: &Recording, down: bool) -> Self {
        let (rates, loss, outages) = if down {
            (&r.down_mbps, &r.loss_down, &r.outages_down)
        } else {
            (&r.up_mbps, &r.loss_up, &r.outages_up)
        };
        Self {
            step: r.step_ms as f64 / 1000.0,
            rates: rates.iter().map(|mbps| mbps * 125_000.0).collect(),
            round_trips: r.rtt_ms.iter().map(|ms| ms / 1000.0).collect(),
            loss: loss.clone(),
            outages: outages
                .iter()
                .map(|&(start, len)| (start as f64 / 1000.0, (start + len) as f64 / 1000.0))
                .collect(),
            length: r.seconds,
            queue_ms: r.queue_ms,
            split_extra: r.split_extra_ms / 1000.0,
        }
    }

    fn at(&self, values: &[f64], t: f64) -> f64 {
        values[(t / self.step) as usize % values.len()]
    }

    /// When the link has sent `bytes`, if it starts at `t`. All times count from the start.
    pub fn sent(&self, t: f64, bytes: usize) -> f64 {
        let (mut t, mut left) = (t, bytes as f64);
        loop {
            let rate = self.at(&self.rates, t);
            let mut end_of_step = ((t / self.step).floor() + 1.0) * self.step;
            // Rounding can leave `t` a hair before the boundary it was meant to be on.
            if end_of_step - t < 1e-9 {
                end_of_step += self.step;
            }
            if rate * (end_of_step - t) >= left {
                return t + left / rate;
            }
            left -= rate * (end_of_step - t);
            t = end_of_step;
        }
    }

    pub fn one_way(&self, t: f64) -> f64 {
        self.at(&self.round_trips, t) / 2.0
    }

    /// The same for data on a connection that is split.
    pub fn one_way_split(&self, t: f64) -> f64 {
        self.one_way(t) + self.split_extra / 2.0
    }

    /// Whether a packet sent at `t` is lost, given a random number from 0 to 1.
    pub fn loses(&self, t: f64, chance: f64) -> bool {
        let within = t % self.length;
        let i = self.outages.partition_point(|o| o.1 <= within);
        self.outages.get(i).is_some_and(|o| o.0 <= within) || chance < self.at(&self.loss, t)
    }

    pub fn queue_bytes(&self) -> usize {
        let rate = self.rates.iter().sum::<f64>() / self.rates.len() as f64;
        (rate * self.queue_ms / 1000.0).max(64.0 * 1500.0) as usize
    }

    /// What equipment that splits TCP keeps for one connection: twice what the link holds.
    pub fn split_bytes(&self) -> usize {
        let rate = self.rates.iter().copied().fold(0.0, f64::max);
        let trip = self.round_trips.iter().copied().fold(0.0, f64::max);
        ((2.0 * rate * trip) as usize).clamp(256 << 10, 4 << 20)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = r#"{"schema":"skymux.link-recording.v1","id":"a","kind":"test","seconds":1.0,"step_ms":100,
        "down_mbps":[0.8,0.0,1.6],"up_mbps":[0.8],"rtt_ms":[100,300],"loss_down":[0.5],"loss_up":[0],
        "outages_down":[[200,50],[600,100]],"queue_ms":100,"splits_tcp":false}"#;

    fn recording(line: &str) -> Result<Recording> {
        Ok(Recording::parse_all(&line.replace('\n', ""))?.remove(0))
    }

    #[test]
    fn packets_take_as_long_as_the_speeds_of_that_moment_allow() {
        let track = Track::new(&recording(LINE).unwrap(), true);
        let near = |a: f64, b: f64| assert!((a - b).abs() < 1e-6, "{a} is not {b}");
        // 0.8 Mbps is 100 bytes a millisecond.
        near(track.sent(0.0, 1000), 0.010);
        // 10 ms at 100 bytes, nothing for 100 ms, then 200 bytes a millisecond.
        near(track.sent(0.090, 3000), 0.210);
        near(track.one_way(0.05), 0.05);
        near(track.one_way(0.15), 0.15);
        near(track.one_way_split(0.15), 0.15);
        assert_eq!(track.queue_bytes(), 96_000);
        assert_eq!(track.split_bytes(), 256 << 10);
    }

    #[test]
    fn nothing_arrives_in_an_outage_and_outages_come_again() {
        let track = Track::new(&recording(LINE).unwrap(), true);
        for (t, lost) in [(0.1, false), (0.22, true), (0.25, false), (0.65, true)] {
            assert_eq!(track.loses(t, 0.9), lost, "at {t}");
            assert_eq!(track.loses(t + 3.0, 0.9), lost, "at {t} the fourth time");
        }
        assert!(track.loses(0.1, 0.4), "half of all packets are lost anyway");
    }

    #[test]
    fn a_recording_that_makes_no_sense_is_refused() {
        for (from, to) in [
            ("[0.8,0.0,1.6]", "[]"),
            ("[0.8,0.0,1.6]", "[0,0]"),
            ("[0.5]", "[1.5]"),
            ("[600,100]", "[220,100]"),
            ("recording.v1", "recording.v9"),
            (":100,", ":0,"),
        ] {
            assert!(LINE.contains(from), "{from}");
            assert!(recording(&LINE.replacen(from, to, 1)).is_err(), "{to}");
        }
    }

    #[test]
    fn a_recording_made_by_skymux_replays() {
        let quiet: Vec<_> = (0..100)
            .map(|i| match i {
                10 | 40..=44 => serde_json::Value::Null,
                _ => 600.0.into(),
            })
            .collect();
        let transfer = |direction: &str, mbps: f64| {
            let step = (mbps * 62_500.0) as u64;
            serde_json::json!({"direction": direction, "connections": 8, "seconds": 4.0, "bytes": step * 8,
                "first_byte_ms": 600.0, "mbps": mbps, "progress": (0..8).map(|i| i * step).collect::<Vec<_>>(),
                "tcp": [], "errors": [], "packets": []})
        };
        let record = serde_json::json!({"schema": "x", "recorded_at": 7, "skymux_version": "0", "platform": "linux",
            "context": null, "seconds": 60.0, "reply_ms": [], "ports": [], "quic": [], "packet_interval_ms": 20.0,
            "quiet": [{"target": "a", "kind": "b", "rtt_ms": quiet, "error": null}],
            "transfers": [transfer("down", 8.0), transfer("up", 2.0)], "held": [],
            "summary": {"handshakes_answered_early": true, "udp_works": true, "quic_works": true, "ports_open": [],
                "ports_blocked": [], "idle_connections_dropped": false}});
        let record: WifiRecord = serde_json::from_value(record).unwrap();
        let r = Recording::from_wifi_record(&record).unwrap();
        assert!(r.splits_tcp);
        assert_eq!(r.outages_down, [(800, 100)]);
        assert_eq!(r.loss_up, [0.005]);
        assert_eq!((r.down_mbps[0], r.up_mbps[0], r.seconds), (8.0, 2.0, 2.0));
    }

    #[test]
    fn every_recording_in_the_repository_can_be_replayed() {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/recordings");
        let mut count = 0;
        for file in std::fs::read_dir(folder).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_some_and(|e| e == "jsonl") {
                let text = std::fs::read_to_string(&path).unwrap();
                count += Recording::parse_all(&text).unwrap().len();
            }
        }
        assert!(count > 200, "found only {count}");
    }
}
