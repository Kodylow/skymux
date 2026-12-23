//! The path that calls take between a device and its relay: encrypted UDP that repairs itself.
//!
//! A lost piece of a call is of no use one satellite round trip later, so nothing is sent again.
//! Instead, sound travels again inside the next packets, because its datagrams are small. Pictures are
//! left to the app: repair data for them took more from the picture's quality than it saved in pauses
//! (docs/calls.md). When nothing gets lost, nothing is sent twice.
//!
//! The relay hands out the keys over a carrier, in a [`CallPath`]. What is inside is the app's own
//! traffic, which call apps encrypt between the people in the call.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use anyhow::{anyhow, Result};
use bytes::{Buf, BufMut};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305, NONCE_LEN};
use tokio::time::Instant;

use crate::frame::{Frame, FrameType};

/// Largest datagram a device sends this way. Call apps stay near 1200 bytes. A packet with one of these is below the
/// 1400 bytes that nearly every network carries.
pub const MAX_DATAGRAM: usize = 1300;
const ID_LEN: usize = 8;
const KEY_LEN: usize = 32;
const COUNTER_LEN: usize = 8;
const HEAD_LEN: usize = ID_LEN + COUNTER_LEN;
/// No path lives long enough to get here. Keeps sums of counters from overflowing.
const MAX_COUNTER: u64 = 1 << 48;
const TAG_LEN: usize = 16;
/// What a record adds to its datagram.
const RECORD_HEAD: usize = 15;
const _: () = assert!(HEAD_LEN + RECORD_HEAD + 5 + MAX_DATAGRAM + TAG_LEN + 28 < 1400);

/// Datagrams up to this size are sent again whole. Sound is shorter. Copies of short pieces of pictures
/// took more from the picture's quality than they saved.
const SMALL: usize = 160;
/// Packets remembered to tell second copies. More than a second of a video call.
const WINDOW: u64 = 1024;
/// How often each end reports what it lost.
const REPORT_EVERY: Duration = Duration::from_millis(250);
/// How much a report changes the loss that repair is based on, when it is higher and when it is
/// lower. Loss comes in bursts, so it is forgotten slowly.
const RISE: f32 = 0.25;
const FALL: f32 = 0.03;
/// The same for how many are lost in a row.
const BURST_WEIGHT: f32 = 0.1;

const REPORT: u8 = 1;
const DATAGRAM: u8 = 2;
const CHALLENGE: u8 = 3;
const RESPONSE: u8 = 4;

/// What the relay sends to a new address of a device, to learn whether the device receives there.
pub type Challenge = [u8; 8];

/// Whether calls may use a port. The rest are ports of servers that answer a small question from a
/// forged address with a large reply, and ports below 1024, which no call uses.
pub fn is_call_port(port: u16) -> bool {
    /// SQL Server, SSDP, WS-Discovery, CoAP, mDNS, LLMNR, RTPS, game server queries, memcached and
    /// more of the kind.
    const ABUSED: [u16; 16] = [
        1194, 1434, 1604, 1900, 3283, 3389, 3702, 5093, 5353, 5355, 5683, 10001, 10074, 11211,
        27015, 32414,
    ];
    port >= 1024 && !ABUSED.contains(&port)
}

/// Whether a port belongs to servers that call apps meet at: STUN and TURN, FaceTime, WhatsApp,
/// Teams, Zoom and Google Meet.
pub fn is_call_server_port(port: u16) -> bool {
    matches!(port, 3478..=3497 | 5349 | 8801..=8810 | 19302..=19309)
}

/// Where to send calls, and the secrets of this path. The relay makes one for each session.
#[derive(Clone, PartialEq, Eq)]
pub struct CallPath {
    pub port: u16,
    pub id: [u8; ID_LEN],
    pub to_relay: [u8; KEY_LEN],
    pub to_device: [u8; KEY_LEN],
}

impl CallPath {
    pub fn to_frame(&self) -> Frame {
        let mut buf = Vec::with_capacity(2 + ID_LEN + 2 * KEY_LEN);
        buf.put_u16(self.port);
        buf.put_slice(&self.id);
        buf.put_slice(&self.to_relay);
        buf.put_slice(&self.to_device);
        Frame::new(FrameType::CallPath, 0, buf)
    }

    pub fn parse(payload: &[u8]) -> Result<Self> {
        let mut rest = payload;
        if rest.len() != 2 + ID_LEN + 2 * KEY_LEN {
            return Err(anyhow!("malformed call path"));
        }
        let mut path = Self {
            port: rest.get_u16(),
            id: [0; ID_LEN],
            to_relay: [0; KEY_LEN],
            to_device: [0; KEY_LEN],
        };
        rest.copy_to_slice(&mut path.id);
        rest.copy_to_slice(&mut path.to_relay);
        rest.copy_to_slice(&mut path.to_device);
        Ok(path)
    }
}

/// Which path a packet that arrived belongs to, before its keys are known.
pub fn path_id(packet: &[u8]) -> Option<[u8; ID_LEN]> {
    packet.first_chunk().copied()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Datagram {
    /// Names the app's socket.
    pub flow: u16,
    /// The other person or their server.
    pub peer: SocketAddrV4,
    pub data: Vec<u8>,
}

/// What a packet brought.
#[derive(Debug, Default)]
pub struct Arrived {
    pub datagrams: Vec<Datagram>,
    /// It is newer than every packet before it.
    pub newest: bool,
    /// It is a [`hello`](CallEnd::hello).
    pub hello: bool,
    /// It asks for proof that this end receives what is sent here. The next packet has it.
    pub challenged: bool,
    /// The challenge that the other end received.
    pub response: Option<Challenge>,
}

/// One end of a call path. It does no input or output of its own.
pub struct CallEnd {
    id: [u8; ID_LEN],
    seal: LessSafeKey,
    open: LessSafeKey,
    /// Number of the next packet.
    counter: u64,
    out: Outgoing,
    incoming: Incoming,
    reported_at: Option<Instant>,
    /// Goes into every packet until the device has proven its address.
    challenge: Option<Challenge>,
    response: Option<Challenge>,
}

fn key(bytes: &[u8; KEY_LEN]) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, bytes).expect("the length is right"))
}

fn nonce(counter: u64) -> Nonce {
    let mut nonce = [0; NONCE_LEN];
    nonce[NONCE_LEN - COUNTER_LEN..].copy_from_slice(&counter.to_be_bytes());
    Nonce::assume_unique_for_key(nonce)
}

impl CallEnd {
    pub fn device(path: &CallPath) -> Self {
        Self::new(path.id, &path.to_relay, &path.to_device)
    }

    pub fn relay(path: &CallPath) -> Self {
        Self::new(path.id, &path.to_device, &path.to_relay)
    }

    fn new(id: [u8; ID_LEN], seal: &[u8; KEY_LEN], open: &[u8; KEY_LEN]) -> Self {
        Self {
            id,
            seal: key(seal),
            open: key(open),
            counter: 0,
            out: Outgoing::default(),
            incoming: Incoming::default(),
            reported_at: None,
            challenge: None,
            response: None,
        }
    }

    /// Asks the other end, from now on, to prove that it receives what is sent. `None` stops that.
    pub fn challenge(&mut self, challenge: Option<Challenge>) {
        self.challenge = challenge;
    }

    /// Share of packets lost on the way to the other end, as it says.
    pub fn loss(&self) -> f32 {
        self.out.loss
    }

    /// Whether the other end has not heard for a while what arrives here.
    pub fn owes_report(&self, now: Instant) -> bool {
        self.reported_at
            .is_none_or(|at| now - at >= 4 * REPORT_EVERY)
    }

    /// A packet without a datagram, which finds out whether the path works.
    pub fn hello(&mut self, now: Instant) -> Vec<u8> {
        self.reported_at = None;
        self.seal(&[], now)
    }

    /// A packet that carries `datagram`, and small ones from before if packets get lost.
    pub fn send(&mut self, datagram: &Datagram, now: Instant) -> Vec<u8> {
        let records = self.out.records(datagram);
        self.seal(&records, now)
    }

    fn seal(&mut self, records: &[u8], now: Instant) -> Vec<u8> {
        // Zero stands for nothing seen.
        self.counter += 1;
        let mut packet = Vec::with_capacity(HEAD_LEN + 21 + records.len() + TAG_LEN);
        packet.put_slice(&self.id);
        packet.put_u64(self.counter);
        if self.reported_at.is_none_or(|at| now - at >= REPORT_EVERY) {
            self.reported_at = Some(now);
            packet.put_u8(REPORT);
            let (loss, burst) = self.incoming.take_loss();
            packet.put_u8(loss);
            packet.put_u8(burst);
        }
        for (kind, value) in [
            (CHALLENGE, self.challenge),
            (RESPONSE, self.response.take()),
        ] {
            if let Some(value) = value {
                packet.put_u8(kind);
                packet.put_slice(&value);
            }
        }
        packet.put_slice(records);
        let (head, body) = packet.split_at_mut(HEAD_LEN);
        let tag = self
            .seal
            .seal_in_place_separate_tag(nonce(self.counter), Aad::from(&*head), body)
            .expect("a packet is far below the limit");
        packet.put_slice(tag.as_ref());
        packet
    }

    /// Takes a packet from the other end. `None` if it is forged, damaged or arrived before.
    pub fn receive(&mut self, packet: &mut [u8]) -> Option<Arrived> {
        let (head, body) = packet.split_at_mut_checked(HEAD_LEN)?;
        if head[..ID_LEN] != self.id {
            return None;
        }
        let counter = u64::from_be_bytes(*head.last_chunk().expect("the head ends with it"));
        if counter > MAX_COUNTER || !self.incoming.packets.is_new(counter) {
            return None;
        }
        let aad = Aad::from(&*head);
        let records = self.open.open_in_place(nonce(counter), aad, body).ok()?;
        self.incoming.packets.note(counter);
        let mut arrived = Arrived {
            newest: self.incoming.count(counter),
            hello: true,
            ..Arrived::default()
        };
        self.read(records, &mut arrived);
        Some(arrived)
    }

    fn read(&mut self, mut rest: &[u8], arrived: &mut Arrived) -> Option<()> {
        while let Some((kind, body)) = rest.split_first() {
            rest = body;
            match *kind {
                REPORT => {
                    let ([loss, burst], tail) = rest.split_first_chunk()?;
                    rest = tail;
                    self.out
                        .learn_loss(f32::from(*loss) / 255.0, f32::from(*burst));
                }
                CHALLENGE => {
                    let (challenge, tail) = rest.split_first_chunk()?;
                    rest = tail;
                    self.response = Some(*challenge);
                    arrived.challenged = true;
                }
                RESPONSE => {
                    let (response, tail) = rest.split_first_chunk()?;
                    rest = tail;
                    arrived.response = Some(*response);
                    arrived.hello = false;
                }
                DATAGRAM => {
                    arrived.hello = false;
                    let (number, tail) = rest.split_first_chunk()?;
                    let (len, _) = tail.get(8..)?.split_first_chunk()?;
                    let end = 10 + usize::from(u16::from_be_bytes(*len));
                    let record = tail.get(..end)?;
                    rest = &tail[end..];
                    self.incoming
                        .datagram(u32::from_be_bytes(*number), record, arrived);
                }
                _ => return None,
            }
        }
        Some(())
    }
}

/// `flow, peer, length, data`: a datagram as it stands in a record.
fn encode(datagram: &Datagram) -> Vec<u8> {
    let mut buf = Vec::with_capacity(RECORD_HEAD + datagram.data.len());
    buf.put_u16(datagram.flow);
    buf.put_slice(&datagram.peer.ip().octets());
    buf.put_u16(datagram.peer.port());
    buf.put_u16(datagram.data.len() as u16);
    buf.put_slice(&datagram.data);
    buf
}

fn decode(mut record: &[u8]) -> Option<Datagram> {
    if record.len() < 10 {
        return None;
    }
    let flow = record.get_u16();
    let ip = Ipv4Addr::from(record.get_u32());
    let peer = SocketAddrV4::new(ip, record.get_u16());
    let len = usize::from(record.get_u16());
    let data = record.get(..len)?.to_vec();
    Some(Datagram { flow, peer, data })
}

fn put_record(out: &mut Vec<u8>, number: u32, record: &[u8]) {
    out.put_u8(DATAGRAM);
    out.put_u32(number);
    out.put_slice(record);
}

struct Outgoing {
    /// Number of the next datagram.
    number: u32,
    loss: f32,
    /// Packets that are lost in a row, on average.
    burst: f32,
    /// The last small datagrams, newest first.
    small: VecDeque<(u32, Vec<u8>)>,
}

impl Default for Outgoing {
    fn default() -> Self {
        Self {
            number: 0,
            // Until the other end reports, expect some.
            loss: 0.01,
            burst: 1.0,
            small: VecDeque::new(),
        }
    }
}

impl Outgoing {
    fn learn_loss(&mut self, loss: f32, burst: f32) {
        if burst > 0.0 {
            self.burst += (burst - self.burst) * BURST_WEIGHT;
        }
        let weight = if loss > self.loss { RISE } else { FALL };
        self.loss += (loss - self.loss) * weight;
    }

    /// How many small datagrams back the copies are that a packet carries. Apart, because packets
    /// are often lost together.
    fn copies(&self) -> &'static [usize] {
        match self.loss {
            loss if loss < 0.002 => &[],
            _ if self.burst >= 2.0 => &[2, 5],
            loss if loss < 0.1 => &[1],
            _ => &[1, 3],
        }
    }

    /// The records of a packet for a datagram.
    fn records(&mut self, datagram: &Datagram) -> Vec<u8> {
        let number = self.number;
        self.number = number.wrapping_add(1);
        let record = encode(datagram);
        let mut records = Vec::with_capacity(5 + record.len());
        put_record(&mut records, number, &record);
        if datagram.data.len() <= SMALL {
            for back in self.copies() {
                if let Some((number, record)) = self.small.get(back - 1) {
                    put_record(&mut records, *number, record);
                }
            }
            self.small.push_front((number, record));
            self.small.truncate(5);
        }
        records
    }
}

/// Tells numbers that were seen before, as long as they are recent.
struct Seen {
    /// The highest one so far.
    highest: Option<u64>,
    bits: [u64; WINDOW as usize / 64],
}

impl Default for Seen {
    fn default() -> Self {
        Self {
            highest: None,
            bits: [0; WINDOW as usize / 64],
        }
    }
}

impl Seen {
    fn slot(number: u64) -> (usize, u64) {
        let at = number % WINDOW;
        ((at / 64) as usize, 1 << (at % 64))
    }

    fn is_new(&self, number: u64) -> bool {
        let Some(highest) = self.highest else {
            return true;
        };
        let (word, bit) = Self::slot(number);
        number > highest || (highest - number < WINDOW && self.bits[word] & bit == 0)
    }

    fn note(&mut self, number: u64) {
        if let Some(highest) = self.highest.filter(|h| number > *h) {
            for skipped in highest + 1..=number.min(highest + WINDOW) {
                let (word, bit) = Self::slot(skipped);
                self.bits[word] &= !bit;
            }
        }
        let (word, bit) = Self::slot(number);
        self.bits[word] |= bit;
        self.highest = self.highest.max(Some(number));
    }
}

#[derive(Default)]
struct Incoming {
    packets: Seen,
    numbers: Seen,
    /// Counter of the newest packet.
    highest: u64,
    /// The same at the last report, and the packets that arrived since.
    reported: u64,
    arrived: u64,
    /// How often one or more packets in a row were missing since then.
    gaps: u64,
}

impl Incoming {
    /// Notes a packet, and returns whether it is the newest.
    fn count(&mut self, counter: u64) -> bool {
        self.arrived += 1;
        let newest = counter > self.highest;
        self.gaps += u64::from(counter > self.highest + 1);
        self.highest = self.highest.max(counter);
        newest
    }

    /// Share of packets lost since the last time, of 255, and how many in a row.
    fn take_loss(&mut self) -> (u8, u8) {
        let sent = self.highest - self.reported;
        let lost = sent.saturating_sub(self.arrived);
        self.reported = self.highest;
        self.arrived = 0;
        let burst = lost
            .checked_div(std::mem::take(&mut self.gaps))
            .unwrap_or(0);
        let loss = (lost * 255).checked_div(sent).unwrap_or(0);
        (loss as u8, burst.min(255) as u8)
    }

    /// Datagram numbers wrap around, which this undoes: the one closest to the newest is meant.
    fn whole_number(&self, number: u32) -> u64 {
        let newest = self.numbers.highest.unwrap_or(1 << 32);
        let ahead = number.wrapping_sub(newest as u32) as i32;
        newest.wrapping_add_signed(ahead.into())
    }

    fn datagram(&mut self, number: u32, record: &[u8], arrived: &mut Arrived) {
        let whole = self.whole_number(number);
        if !self.numbers.is_new(whole) {
            return;
        }
        let Some(datagram) = decode(record) else {
            return;
        };
        self.numbers.note(whole);
        arrived.datagrams.push(datagram);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ends() -> (CallEnd, CallEnd) {
        let path = CallPath {
            port: 1,
            id: [1; 8],
            to_relay: [2; 32],
            to_device: [3; 32],
        };
        let path = CallPath::parse(&path.to_frame().payload).unwrap();
        (CallEnd::device(&path), CallEnd::relay(&path))
    }

    fn sound(n: u32) -> Datagram {
        Datagram {
            flow: 7,
            peer: "93.184.216.34:5000".parse().unwrap(),
            data: n.to_be_bytes().repeat(25),
        }
    }

    /// Talks for `packets`, both ways, losing what `lost` says. Returns what the relay got, and the
    /// size of the last packet.
    fn talk(packets: u32, lost: impl Fn(u32) -> bool) -> (Vec<Datagram>, usize) {
        let (mut device, mut relay) = ends();
        let mut now = Instant::now();
        let mut got = Vec::new();
        let mut len = 0;
        for n in 0..packets {
            now += Duration::from_millis(20);
            let mut packet = device.send(&sound(n), now);
            len = packet.len();
            if !lost(n) {
                got.extend(relay.receive(&mut packet).unwrap().datagrams);
            }
            let mut answer = relay.send(&sound(n), now);
            device.receive(&mut answer).unwrap();
        }
        (got, len)
    }

    #[test]
    fn lost_sound_comes_back_in_the_next_packet() {
        let (got, _) = talk(1000, |n| n % 16 == 5);
        let mut numbers: Vec<_> = got.iter().map(|d| d.data.clone()).collect();
        numbers.sort();
        let all: Vec<_> = (0..1000).map(|n| sound(n).data).collect();
        assert!(numbers == all, "{} of 1000, none twice", numbers.len());
    }

    #[test]
    fn sound_survives_pairs_of_lost_packets_once_they_are_common() {
        let (got, _) = talk(3000, |n| n % 50 < 2);
        let late = got
            .iter()
            .filter(|d| d.data[..4] >= 1000u32.to_be_bytes()[..]);
        assert_eq!(late.count(), 2000);
    }

    #[test]
    fn a_clean_link_carries_everything_once() {
        let (_, len) = talk(1000, |_| false);
        assert!(len < 2 * sound(0).data.len(), "{len}");
    }

    #[test]
    fn packets_that_were_changed_repeated_or_made_up_are_dropped() {
        let (mut device, mut relay) = ends();
        let now = Instant::now();
        let packet = device.send(&sound(1), now);
        for at in 0..packet.len() {
            let mut bad = packet.clone();
            bad[at] ^= 1;
            assert!(relay.receive(&mut bad).is_none(), "byte {at}");
        }
        for len in 0..packet.len() {
            assert!(relay.receive(&mut packet[..len].to_vec()).is_none());
        }
        // Its own packets, sent back.
        assert!(device.receive(&mut packet.clone()).is_none());
        assert!(relay.receive(&mut packet.clone()).is_some());
        assert!(relay.receive(&mut packet.clone()).is_none(), "twice");
    }

    #[test]
    fn records_that_make_no_sense_do_no_harm() {
        let (mut device, mut relay) = ends();
        let now = Instant::now();
        let mut good = Vec::new();
        put_record(&mut good, 0, &encode(&sound(1)));
        for at in 0..16 {
            for value in 0..=255 {
                let mut bad = good.clone();
                bad[at] = value;
                let mut packet = device.seal(&bad, now);
                relay.receive(&mut packet).unwrap();
            }
        }
    }

    #[test]
    fn numbers_may_wrap_around_and_come_out_of_order() {
        let (mut device, mut relay) = ends();
        device.out.number = u32::MAX - 1;
        let now = Instant::now();
        let mut packets: Vec<_> = (0..4).map(|n| device.send(&sound(n), now)).collect();
        packets.reverse();
        let got = packets.iter_mut().map(|p| relay.receive(p).unwrap());
        assert_eq!(got.map(|a| a.datagrams.len()).sum::<usize>(), 4);
    }

    #[test]
    fn old_numbers_are_never_new_again() {
        let mut seen = Seen::default();
        for number in [5, 3, 5000, 4999] {
            assert!(seen.is_new(number));
            seen.note(number);
        }
        assert!([3, 5, 1000, 4999, 5000].iter().all(|n| !seen.is_new(*n)));
        assert!(seen.is_new(4998));
    }
}
