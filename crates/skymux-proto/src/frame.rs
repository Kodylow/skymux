use std::io::{self, IoSlice};
use std::time::Duration;

use crate::tuning::Changes;
use anyhow::{anyhow, Context, Result};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Names the protocol version. Change it with any incompatible change to the wire format.
pub const PROTO_MAGIC: &[u8; 4] = b"SKM9";
/// Frame type (1 byte), stream id (4), payload length (4) and stream offset (8).
pub const HEADER_LEN: usize = 17;
pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;
/// Most data in one frame. With the header it fills 64 KB, which TLS takes in one write. Any more
/// would leave a tiny packet after every frame.
pub const MAX_CHUNK_LEN: usize = 64 * 1024 - HEADER_LEN;
/// The credit every stream starts with in each direction. Both ends must agree on it.
pub const DEFAULT_STREAM_WINDOW: u32 = 1024 * 1024;

/// How much [`FrameReader`] asks the transport for at a time while large frames arrive.
const READ_CHUNK: usize = 64 * 1024;
/// The same after a small one, so that this is all an idle connection holds. It takes one TLS
/// record.
const QUIET_READ_CHUNK: usize = 16 * 1024;
/// Payloads shorter than this are copied out of the read buffer, so that a queue of small frames
/// cannot keep whole read buffers alive.
const MIN_SHARED_PAYLOAD: usize = 4 * 1024;
/// Carriers that one `Ack` may speak of. Far more than a session has.
const MAX_ARRIVED: usize = 256;
/// Frames that [`write_frames`] sends without allocating.
const USUAL_BATCH: usize = 8;
/// What a reset carries when nothing of the stream was passed on.
const REFUSAL: &[u8] = b"refused";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Open = 1,
    OpenOk = 2,
    Data = 3,
    Fin = 4,
    Rst = 5,
    Ping = 6,
    Pong = 7,
    WindowUpdate = 8,
    EdgeReq = 9,
    EdgeResp = 10,
    EdgeRespZstd = 11,
    /// The relay speaks another protocol version, which the payload names. It then hangs up.
    WrongVersion = 12,
    /// Joins the carrier to the device's session, so that it shares the streams of the other
    /// carriers. Without it a carrier has a session of its own, which ends with it.
    Join = 13,
    /// How many counted frames arrived on each carrier lately. It may travel on any carrier, and a
    /// later one makes up for one that got lost.
    Ack = 14,
    /// The same, and the sender has given up on that carrier.
    LaneClosed = 15,
    /// The relay restarted or forgot the session, and its streams with it. It then hangs up.
    SessionLost = 16,
    /// `Ack` for a silent carrier, sent on another one: nothing arrives there any more, so the
    /// other end should not use it until it hears from it.
    LaneStalled = 17,
    /// Asks for an Express page or an answer. See [`crate::express`] and [`crate::ask`].
    ExpressReq = 18,
    /// Bytes without a meaning, sent to find out how fast the link is.
    Padding = 19,
    /// A call began or ended on the device. See [`Outbox::set_call`](crate::session::Outbox::set_call).
    Call = 20,
    /// Where a device may send its calls. See [`crate::calls::CallPath`].
    CallPath = 21,
    /// The settings that both ends use for this session from now on, as JSON. See
    /// [`crate::tuning::Changes`]. The highest offset counts, because frames overtake each other.
    Tune = 22,
    /// What the relay has learned so far, signed. See [`crate::learning::Lesson`].
    Lesson = 23,
    /// What a device found out, for the relay to learn from. See [`crate::learning::Note`].
    Note = 24,
}

impl FrameType {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Open),
            2 => Ok(Self::OpenOk),
            3 => Ok(Self::Data),
            4 => Ok(Self::Fin),
            5 => Ok(Self::Rst),
            6 => Ok(Self::Ping),
            7 => Ok(Self::Pong),
            8 => Ok(Self::WindowUpdate),
            9 => Ok(Self::EdgeReq),
            10 => Ok(Self::EdgeResp),
            11 => Ok(Self::EdgeRespZstd),
            12 => Ok(Self::WrongVersion),
            13 => Ok(Self::Join),
            14 => Ok(Self::Ack),
            15 => Ok(Self::LaneClosed),
            16 => Ok(Self::SessionLost),
            17 => Ok(Self::LaneStalled),
            18 => Ok(Self::ExpressReq),
            19 => Ok(Self::Padding),
            20 => Ok(Self::Call),
            21 => Ok(Self::CallPath),
            22 => Ok(Self::Tune),
            23 => Ok(Self::Lesson),
            24 => Ok(Self::Note),
            other => Err(anyhow!("unknown frame type: {other}")),
        }
    }
}

/// 1-RTT Ground-Side Accelerated HTTP/HTTPS Edge Request (sent in a single satellite flight).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgeRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Which of the device's networks a carrier runs over. Their speeds have nothing to do with each
/// other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    /// The one the device uses for everything.
    Main,
    /// Another one that helps, such as mobile data beside Wi-Fi. Each byte on it may cost money.
    Extra,
}

/// What a device tells the relay when a carrier joins its session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Join {
    /// Random and secret: whoever knows it can take over the session's streams.
    pub session: [u8; 16],
    /// Names this carrier within the session. Never used twice.
    pub lane: u32,
    /// The relay has already answered on this session. If it does not know the session, it lost
    /// it, and must not guess what became of requests that the device sends again.
    pub known: bool,
    pub network: Network,
}

/// What arrived on one carrier so far, as an `Ack` tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrived {
    pub lane: u32,
    /// Counted frames. See [`is_counted`](crate::session::is_counted).
    pub count: u64,
    /// How long ago the last of them arrived when the `Ack` left, so that the other end can tell
    /// this wait from one on the link.
    pub held: Duration,
}

/// Whether anyone waits for a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Someone may be waiting.
    Ordinary,
    /// Nobody is: a backup, a folder that syncs, or an update.
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    pub host: String,
    pub port: u16,
    pub purpose: Purpose,
    /// Offset up to which the relay may send.
    pub limit: u64,
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub frame_type: FrameType,
    pub stream_id: u32,
    /// Where a `Data` or `Fin` frame belongs in its stream. For `Open`, `ExpressReq` and `WindowUpdate`, the
    /// offset up to which the other end may send. For `LaneClosed` and
    /// `LaneStalled`, a count of frames. For `Ack`, a time.
    pub offset: u64,
    pub payload: Bytes,
}

impl Frame {
    pub fn new(frame_type: FrameType, stream_id: u32, payload: impl Into<Bytes>) -> Self {
        Self {
            frame_type,
            stream_id,
            offset: 0,
            payload: payload.into(),
        }
    }

    pub fn data(stream_id: u32, offset: u64, payload: impl Into<Bytes>) -> Self {
        Self {
            offset,
            ..Self::new(FrameType::Data, stream_id, payload)
        }
    }

    /// Ends one direction of a stream after `len` bytes.
    pub fn fin(stream_id: u32, len: u64) -> Self {
        Self {
            offset: len,
            ..Self::new(FrameType::Fin, stream_id, Bytes::new())
        }
    }

    pub fn rst(stream_id: u32) -> Self {
        Self::new(FrameType::Rst, stream_id, Bytes::new())
    }

    /// Ends a stream and promises that nothing on it ever left for its destination.
    pub fn refusal(stream_id: u32) -> Self {
        Self::new(FrameType::Rst, stream_id, Bytes::from_static(REFUSAL))
    }

    pub fn is_refusal(&self) -> bool {
        self.frame_type == FrameType::Rst && self.payload == REFUSAL
    }

    pub fn join(join: Join) -> Self {
        let mut buf = BytesMut::with_capacity(18);
        buf.put_slice(&join.session);
        buf.put_u8(join.known.into());
        buf.put_u8((join.network == Network::Extra).into());
        Self::new(FrameType::Join, join.lane, buf.freeze())
    }

    pub fn parse_join(&self) -> Result<Join> {
        let malformed = || anyhow!("malformed JOIN payload");
        let (session, rest) = self.payload.split_first_chunk().ok_or_else(malformed)?;
        let &[known, extra] = rest else {
            return Err(malformed());
        };
        Ok(Join {
            session: *session,
            lane: self.stream_id,
            known: known != 0,
            network: if extra == 0 {
                Network::Main
            } else {
                Network::Extra
            },
        })
    }

    /// Acknowledges `count` frames that arrived on `lane`, without saying when.
    pub fn ack(lane: u32, count: u64) -> Self {
        let held = Duration::ZERO;
        Self::arrivals(Duration::ZERO, [Arrived { lane, count, held }])
    }

    /// Acknowledges what arrived on several carriers. `clock` is the time on the sender's own clock,
    /// which starts anywhere. Compared with other frames, it tells a queue on the way there from one
    /// on the way back. Zero says nothing.
    pub fn arrivals(clock: Duration, arrived: impl IntoIterator<Item = Arrived>) -> Self {
        let micros = |time: Duration| u64::try_from(time.as_micros()).unwrap_or(u64::MAX);
        let mut buf = BytesMut::with_capacity(64);
        for Arrived { lane, count, held } in arrived {
            put_varint(&mut buf, lane.into());
            put_varint(&mut buf, count);
            put_varint(&mut buf, micros(held));
        }
        Self {
            offset: micros(clock),
            ..Self::new(FrameType::Ack, 0, buf.freeze())
        }
    }

    /// The clock that an `Ack` left at, if it tells, and what it says about each carrier.
    pub fn arrived(&self) -> (Option<Duration>, impl Iterator<Item = Arrived> + '_) {
        let clock = (self.offset > 0).then(|| Duration::from_micros(self.offset));
        let mut rest = &self.payload[..];
        let arrived = std::iter::from_fn(move || {
            Some(Arrived {
                lane: take_varint(&mut rest)?.try_into().ok()?,
                count: take_varint(&mut rest)?,
                held: Duration::from_micros(take_varint(&mut rest)?),
            })
        });
        (clock, arrived.take(MAX_ARRIVED))
    }

    pub fn lane_closed(lane: u32, count: u64) -> Self {
        Self {
            offset: count,
            ..Self::new(FrameType::LaneClosed, lane, Bytes::new())
        }
    }

    /// Says that `count` frames arrived on a carrier, which has been silent for too long since.
    pub fn lane_stalled(lane: u32, count: u64) -> Self {
        Self {
            offset: count,
            ..Self::new(FrameType::LaneStalled, lane, Bytes::new())
        }
    }

    /// Names the settings to use after `count` changes to them.
    pub fn tune(count: u64, changes: &Changes) -> Self {
        let json = serde_json::to_vec(changes).expect("a map of numbers is valid JSON");
        Self {
            offset: count,
            ..Self::new(FrameType::Tune, 0, json)
        }
    }

    /// Says that a call began or ended, `changes` times so far. An odd number means that one is on,
    /// and the highest number counts, because frames on different carriers overtake each other.
    pub fn call(changes: u64) -> Self {
        Self {
            offset: changes,
            ..Self::new(FrameType::Call, 0, Bytes::new())
        }
    }

    pub fn open(stream_id: u32, host: &str, port: u16, purpose: Purpose) -> Self {
        let mut buf = BytesMut::with_capacity(host.len() + 3);
        buf.put_u16(port);
        buf.put_u8(purpose as u8);
        buf.put_slice(host.as_bytes());
        Self {
            offset: DEFAULT_STREAM_WINDOW.into(),
            ..Self::new(FrameType::Open, stream_id, buf.freeze())
        }
    }

    /// Opens a stream that an Express page arrives on. See [`crate::express`].
    pub fn express(stream_id: u32, request: Bytes) -> Self {
        Self {
            offset: DEFAULT_STREAM_WINDOW.into(),
            ..Self::new(FrameType::ExpressReq, stream_id, request)
        }
    }

    pub fn parse_open(&self) -> Result<Open> {
        let mut rest = &self.payload[..];
        if rest.len() < 3 {
            return Err(anyhow!("malformed OPEN payload"));
        }
        let port = rest.get_u16();
        let purpose = match rest.get_u8() {
            0 => Purpose::Ordinary,
            1 => Purpose::Background,
            other => return Err(anyhow!("unknown purpose in OPEN: {other}")),
        };
        let host = std::str::from_utf8(rest)
            .context("invalid UTF-8 host in OPEN")?
            .to_string();
        if host.is_empty() || host.len() > 255 || host.contains('\0') || port == 0 {
            return Err(anyhow!("invalid target in OPEN: {host}:{port}"));
        }
        Ok(Open {
            host,
            port,
            purpose,
            limit: self.offset,
        })
    }

    pub fn ping(seq: u64, ts_ms: u64) -> Self {
        let mut buf = BytesMut::with_capacity(16);
        buf.put_u64(seq);
        buf.put_u64(ts_ms);
        Self::new(FrameType::Ping, 0, buf.freeze())
    }

    pub fn pong(payload: Bytes) -> Self {
        Self::new(FrameType::Pong, 0, payload)
    }

    /// Allows sending up to `limit`, which is an offset, so a repeated update does no harm.
    pub fn window_update(stream_id: u32, limit: u64) -> Self {
        Self {
            offset: limit,
            ..Self::new(FrameType::WindowUpdate, stream_id, Bytes::new())
        }
    }

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(HEADER_LEN + self.payload.len());
        buf.put_slice(&encode_header(self));
        buf.put_slice(&self.payload);
        buf.freeze()
    }
}

/// Writes seven bits a byte, lowest first. The highest bit says that more follow.
fn put_varint(buf: &mut BytesMut, mut value: u64) {
    while value >= 0x80 {
        buf.put_u8(value as u8 | 0x80);
        value >>= 7;
    }
    buf.put_u8(value as u8);
}

fn take_varint(from: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (byte, rest) = from.split_first()?;
        *from = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn encode_header(frame: &Frame) -> [u8; HEADER_LEN] {
    let mut hdr = [0u8; HEADER_LEN];
    hdr[0] = frame.frame_type as u8;
    hdr[1..5].copy_from_slice(&frame.stream_id.to_be_bytes());
    hdr[5..9].copy_from_slice(&(frame.payload.len() as u32).to_be_bytes());
    hdr[9..].copy_from_slice(&frame.offset.to_be_bytes());
    hdr
}

/// The frame with an empty payload, and the length of its payload. Rejects oversized payloads.
fn decode_header(hdr: &[u8; HEADER_LEN]) -> Result<(Frame, usize)> {
    let mut rest = &hdr[..];
    let frame_type = FrameType::from_u8(rest.get_u8())?;
    let stream_id = rest.get_u32();
    let len = rest.get_u32() as usize;
    if len > MAX_FRAME_LEN {
        return Err(anyhow!("frame payload too large: {len} > {MAX_FRAME_LEN}"));
    }
    let frame = Frame {
        offset: rest.get_u64(),
        ..Frame::new(frame_type, stream_id, Bytes::new())
    };
    Ok((frame, len))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, frame: &Frame) -> Result<()> {
    w.write_all(&encode_header(frame)).await?;
    if !frame.payload.is_empty() {
        w.write_all(&frame.payload).await?;
    }
    Ok(())
}

/// Writes `frames` in order with vectored writes, without copying payloads into a staging buffer.
/// The caller flushes.
pub async fn write_frames<W: AsyncWrite + Unpin>(w: &mut W, frames: &[Frame]) -> io::Result<()> {
    let headers: SmallVec<[_; USUAL_BATCH]> = frames.iter().map(encode_header).collect();
    let mut slices = SmallVec::<[_; 2 * USUAL_BATCH]>::new();
    for (header, frame) in headers.iter().zip(frames) {
        slices.push(IoSlice::new(header));
        if !frame.payload.is_empty() {
            slices.push(IoSlice::new(&frame.payload));
        }
    }
    let mut unwritten = &mut slices[..];
    while !unwritten.is_empty() {
        let n = w.write_vectored(unwritten).await?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        IoSlice::advance_slices(&mut unwritten, n);
    }
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Frame> {
    let mut hdr = [0u8; HEADER_LEN];
    r.read_exact(&mut hdr).await?;
    let (frame, len) = decode_header(&hdr)?;
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload).await?;
    }
    Ok(Frame {
        payload: Bytes::from(payload),
        ..frame
    })
}

/// Reads frames through its own buffer, so `R` needs no buffering of its own.
///
/// Large payloads are slices of the read buffer rather than copies.
pub struct FrameReader<R> {
    inner: R,
    buf: BytesMut,
    /// The last frame was a large one, so more are likely.
    bulk: bool,
    /// `buf` was made for large frames.
    roomy: bool,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: BytesMut::new(),
            bulk: false,
            roomy: false,
        }
    }

    /// Whether the next [`read_frame`](Self::read_frame) can return without reading from `R`.
    pub fn has_buffered_frame(&self) -> bool {
        self.buf
            .first_chunk::<HEADER_LEN>()
            .is_some_and(|hdr| match decode_header(hdr) {
                Ok((_, len)) => self.buf.len() >= HEADER_LEN + len,
                Err(_) => true,
            })
    }

    /// Reads the next frame. Cancel safe: a partly received frame stays buffered.
    pub async fn read_frame(&mut self) -> Result<Frame> {
        loop {
            let mut frame_len = HEADER_LEN;
            if let Some(hdr) = self.buf.first_chunk::<HEADER_LEN>() {
                let (frame, len) = decode_header(hdr)?;
                frame_len += len;
                if self.buf.len() >= frame_len {
                    self.buf.advance(HEADER_LEN);
                    self.bulk = len >= MIN_SHARED_PAYLOAD;
                    let payload = if len < MIN_SHARED_PAYLOAD {
                        let copy = Bytes::copy_from_slice(&self.buf[..len]);
                        self.buf.advance(len);
                        copy
                    } else {
                        self.buf.split_to(len).freeze()
                    };
                    return Ok(Frame { payload, ..frame });
                }
            }
            if self.buf.is_empty() && self.roomy && !self.bulk {
                self.buf = BytesMut::new();
                self.roomy = false;
            }
            if self.buf.capacity() < frame_len || self.buf.capacity() == self.buf.len() {
                let missing = frame_len - self.buf.len();
                self.roomy |= self.bulk || frame_len > QUIET_READ_CHUNK;
                let chunk = if self.roomy {
                    READ_CHUNK
                } else {
                    QUIET_READ_CHUNK
                };
                self.buf.reserve(missing.max(chunk));
            }
            if self.inner.read_buf(&mut self.buf).await? == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn arrivals_roundtrip() {
        let arrived = [(1, 7, 0), (300, u64::MAX, 25_000)].map(|(lane, count, held)| Arrived {
            lane,
            count,
            held: Duration::from_micros(held),
        });
        let clock = Duration::from_secs(3600);
        let frame = Frame::arrivals(clock, arrived);
        assert!(frame.payload.len() < 24, "{}", frame.payload.len());
        let (told, read) = frame.arrived();
        assert_eq!(told, Some(clock));
        assert_eq!(read.collect::<Vec<_>>(), arrived);
        assert_eq!(Frame::ack(0, 1).arrived().0, None);
        // What was cut off or never ends is left out.
        let cut = Frame::new(FrameType::Ack, 0, vec![1, 7, 0, 2]);
        assert_eq!(cut.arrived().1.count(), 1);
        let endless = Frame::new(FrameType::Ack, 0, vec![0xff; 64]);
        assert_eq!(endless.arrived().1.count(), 0);
    }

    #[test]
    fn open_frame_roundtrip() {
        let f = Frame::open(42, "example.com", 443, Purpose::Background);
        let open = f.parse_open().unwrap();
        assert_eq!((open.host.as_str(), open.port), ("example.com", 443));
        assert_eq!(open.purpose, Purpose::Background);
        assert_eq!(open.limit, u64::from(DEFAULT_STREAM_WINDOW));
        let join = Join {
            session: [7; 16],
            lane: 3,
            known: true,
            network: Network::Extra,
        };
        assert_eq!(Frame::join(join).parse_join().unwrap(), join);
    }

    #[tokio::test]
    async fn codec_roundtrip_and_invalid_frames() {
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        let frames = vec![
            Frame::open(7, "api.example.com", 443, Purpose::Ordinary),
            Frame::data(7, 1 << 40, Bytes::from_static(b"hello satellite")),
            Frame::new(
                FrameType::EdgeReq,
                9,
                Bytes::from_static(b"{\"method\":\"GET\"}"),
            ),
            Frame::new(
                FrameType::EdgeRespZstd,
                9,
                Bytes::from_static(b"\x28\xb5\x2f\xfd"),
            ),
            Frame::ping(1, 123456),
            Frame::fin(7, 99),
        ];
        for f in &frames {
            write_frame(&mut a, f).await.unwrap();
        }
        drop(a);
        for expected in &frames {
            let got = read_frame(&mut b).await.unwrap();
            assert_eq!(got.frame_type, expected.frame_type);
            assert_eq!(got.stream_id, expected.stream_id);
            assert_eq!(got.offset, expected.offset);
            assert_eq!(got.payload, expected.payload);
        }
        assert!(read_frame(&mut b).await.is_err());

        // Invalid frame type must error cleanly
        let (mut c, mut d) = tokio::io::duplex(64);
        c.write_all(&[0xFF; HEADER_LEN]).await.unwrap();
        drop(c);
        assert!(read_frame(&mut d).await.is_err());

        // Truncated payload must error cleanly
        let (mut e, mut f) = tokio::io::duplex(64);
        let whole = Frame::data(1, 0, vec![1; 10]).encode();
        e.write_all(&whole[..HEADER_LEN + 2]).await.unwrap();
        drop(e);
        assert!(read_frame(&mut f).await.is_err());
    }
    #[tokio::test]
    async fn frame_reader_reassembles_frames_split_at_any_boundary() {
        let frames: Vec<_> = [0, 1, MIN_SHARED_PAYLOAD, 3 * READ_CHUNK, 10, READ_CHUNK]
            .into_iter()
            .zip(1..)
            .map(|(len, sid)| Frame::data(sid, 0, vec![sid as u8; len]))
            .collect();
        // A pipe this small forces partial vectored writes and frames that span many reads.
        for pipe in [7, 1000, 1 << 20] {
            let (mut tx, rx) = tokio::io::duplex(pipe);
            let sent = frames.clone();
            let writer = tokio::spawn(async move { write_frames(&mut tx, &sent).await });
            let mut reader = FrameReader::new(rx);
            for expected in &frames {
                let got = reader.read_frame().await.unwrap();
                assert_eq!(got.stream_id, expected.stream_id);
                assert_eq!(got.payload, expected.payload);
            }
            writer.await.unwrap().unwrap();
            assert!(reader.read_frame().await.is_err(), "EOF ends the stream");
        }
    }

    #[tokio::test]
    async fn frame_reader_rejects_invalid_and_truncated_frames() {
        let whole = Frame::data(1, 0, vec![1; 10]).encode();
        let mut too_long = whole.to_vec();
        too_long[5..9].copy_from_slice(&(MAX_FRAME_LEN as u32 + 1).to_be_bytes());
        let cases: [&[u8]; 3] = [&[0xFF; HEADER_LEN], &too_long, &whole[..HEADER_LEN + 2]];
        for wire in cases {
            assert!(FrameReader::new(wire).read_frame().await.is_err());
        }
    }
}
