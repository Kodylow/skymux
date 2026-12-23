use anyhow::{anyhow, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Names the protocol version. Change it with any incompatible change to the wire format.
pub const PROTO_MAGIC: &[u8; 4] = b"SKM2";
pub const HEADER_LEN: usize = 9; // 1B frame_type + 4B stream_id + 4B payload_len
pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;
pub const MAX_CHUNK_LEN: usize = 64 * 1024;
/// The credit every stream starts with in each direction. Both ends must agree on it.
pub const DEFAULT_STREAM_WINDOW: u32 = 1024 * 1024;
/// Slots in each carrier's bulk queue. Streams take turns for a slot, so a short queue keeps one
/// large transfer from putting its whole backlog ahead of the others.
pub const BULK_QUEUE_FRAMES: usize = 16;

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

#[derive(Debug, Clone)]
pub struct Frame {
    pub frame_type: FrameType,
    pub stream_id: u32,
    pub payload: Bytes,
}

impl Frame {
    pub fn new(frame_type: FrameType, stream_id: u32, payload: impl Into<Bytes>) -> Self {
        Self {
            frame_type,
            stream_id,
            payload: payload.into(),
        }
    }

    pub fn open(stream_id: u32, host: &str, port: u16) -> Self {
        let mut buf = BytesMut::with_capacity(host.len() + 3);
        buf.put_slice(host.as_bytes());
        buf.put_u8(0);
        buf.put_u16(port);
        Self::new(FrameType::Open, stream_id, buf.freeze())
    }

    pub fn parse_open(payload: &[u8]) -> Result<(String, u16)> {
        let nul = payload
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| anyhow!("malformed OPEN payload: missing NUL"))?;
        if payload.len() < nul + 3 {
            return Err(anyhow!("malformed OPEN payload: truncated port"));
        }
        let host = std::str::from_utf8(&payload[..nul])
            .context("invalid UTF-8 host in OPEN")?
            .to_string();
        let port = u16::from_be_bytes([payload[nul + 1], payload[nul + 2]]);
        if host.is_empty() || host.len() > 255 || port == 0 {
            return Err(anyhow!("invalid target in OPEN: {host}:{port}"));
        }
        Ok((host, port))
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

    pub fn window_update(stream_id: u32, delta: u32) -> Self {
        let mut buf = BytesMut::with_capacity(4);
        buf.put_u32(delta);
        Self::new(FrameType::WindowUpdate, stream_id, buf.freeze())
    }

    pub fn parse_window_update(payload: &[u8]) -> Option<u32> {
        payload.try_into().ok().map(u32::from_be_bytes)
    }

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(HEADER_LEN + self.payload.len());
        buf.put_u8(self.frame_type as u8);
        buf.put_u32(self.stream_id);
        buf.put_u32(self.payload.len() as u32);
        buf.put_slice(&self.payload);
        buf.freeze()
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, frame: &Frame) -> Result<()> {
    let mut hdr = [0u8; HEADER_LEN];
    hdr[0] = frame.frame_type as u8;
    hdr[1..5].copy_from_slice(&frame.stream_id.to_be_bytes());
    hdr[5..9].copy_from_slice(&(frame.payload.len() as u32).to_be_bytes());
    w.write_all(&hdr).await?;
    if !frame.payload.is_empty() {
        w.write_all(&frame.payload).await?;
    }
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Frame> {
    let mut hdr = [0u8; HEADER_LEN];
    r.read_exact(&mut hdr).await?;
    let frame_type = FrameType::from_u8(hdr[0])?;
    let stream_id = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
    let len = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(anyhow!("frame payload too large: {len} > {MAX_FRAME_LEN}"));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload).await?;
    }
    Ok(Frame {
        frame_type,
        stream_id,
        payload: Bytes::from(payload),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn open_frame_roundtrip() {
        let f = Frame::open(42, "example.com", 443);
        let (h, p) = Frame::parse_open(&f.payload).unwrap();
        assert_eq!(h, "example.com");
        assert_eq!(p, 443);
    }

    #[tokio::test]
    async fn codec_roundtrip_and_invalid_frames() {
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        let frames = vec![
            Frame::open(7, "api.example.com", 443),
            Frame::new(FrameType::Data, 7, Bytes::from_static(b"hello satellite")),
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
            Frame::new(FrameType::Fin, 7, Bytes::new()),
        ];
        for f in &frames {
            write_frame(&mut a, f).await.unwrap();
        }
        drop(a);
        for expected in &frames {
            let got = read_frame(&mut b).await.unwrap();
            assert_eq!(got.frame_type, expected.frame_type);
            assert_eq!(got.stream_id, expected.stream_id);
            assert_eq!(got.payload, expected.payload);
        }
        assert!(read_frame(&mut b).await.is_err());

        // Invalid frame type must error cleanly
        let (mut c, mut d) = tokio::io::duplex(64);
        c.write_all(&[0xFF, 0, 0, 0, 1, 0, 0, 0, 0]).await.unwrap();
        drop(c);
        assert!(read_frame(&mut d).await.is_err());

        // Truncated payload must error cleanly
        let (mut e, mut f) = tokio::io::duplex(64);
        e.write_all(&[FrameType::Data as u8, 0, 0, 0, 1, 0, 0, 0, 10, 1, 2])
            .await
            .unwrap();
        drop(e);
        assert!(read_frame(&mut f).await.is_err());
    }
}
