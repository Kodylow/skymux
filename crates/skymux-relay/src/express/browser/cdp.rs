//! The browser's command channel: JSON messages, each ended by a zero byte, over a pair of pipes.

use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::io::{PipeReader, PipeWriter};
use std::os::fd::OwnedFd;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::pipe;

/// Holds a large page or a file it uploads, and bounds what a hostile one can make the relay hold.
const MAX_MESSAGE_BYTES: u64 = 24 * 1024 * 1024;

pub(super) struct Commands {
    pipe: pipe::Sender,
    /// The page that commands go to, once there is one.
    pub(super) session: Option<String>,
    last_id: u64,
}

impl Commands {
    pub(super) fn new(pipe: PipeWriter) -> Result<Self> {
        Ok(Self {
            pipe: pipe::Sender::from_owned_fd(OwnedFd::from(pipe))?,
            session: None,
            last_id: 0,
        })
    }

    /// Send a command and return the id that its answer will carry.
    pub(super) async fn send(&mut self, method: &str, params: Value) -> Result<u64> {
        self.last_id += 1;
        let mut message = json!({ "id": self.last_id, "method": method, "params": params });
        if let Some(session) = &self.session {
            message["sessionId"] = json!(session);
        }
        let mut message = serde_json::to_vec(&message)?;
        message.push(0);
        self.pipe.write_all(&message).await?;
        Ok(self.last_id)
    }
}

pub(super) struct Messages {
    pipe: BufReader<pipe::Receiver>,
    /// Kept between calls, so that a call given up halfway loses nothing.
    partial: Vec<u8>,
}

impl Messages {
    pub(super) fn new(pipe: PipeReader) -> Result<Self> {
        Ok(Self {
            pipe: BufReader::new(pipe::Receiver::from_owned_fd(OwnedFd::from(pipe))?),
            partial: Vec::new(),
        })
    }

    /// The next answer or event.
    pub(super) async fn next(&mut self) -> Result<Value> {
        let room = MAX_MESSAGE_BYTES - self.partial.len() as u64;
        let mut limited = (&mut self.pipe).take(room);
        limited.read_until(0, &mut self.partial).await?;
        if self.partial.pop() != Some(0) {
            bail!("the browser stopped or sent too much");
        }
        let message = parse(&mut self.partial);
        self.partial.clear();
        message
    }

    /// The result of command `id`, passing over events.
    pub(super) async fn answer(&mut self, id: u64) -> Result<Value> {
        loop {
            let mut message = self.next().await?;
            if message["id"] == id {
                if let Some(error) = message.get("error") {
                    bail!("the browser refused a command: {error}");
                }
                return Ok(message["result"].take());
            }
        }
    }
}

/// JavaScript text may hold half of a two-part character, which the browser passes on and JSON in
/// Rust refuses. Such halves become the replacement character.
fn parse(message: &mut [u8]) -> Result<Value> {
    if let Ok(value) = serde_json::from_slice(message) {
        return Ok(value);
    }
    let half = |text: &[u8]| -> Option<bool> {
        let digits = std::str::from_utf8(text.strip_prefix(b"\\u")?.get(..4)?).ok()?;
        match u16::from_str_radix(digits, 16).ok()? {
            0xd800..=0xdbff => Some(true),
            0xdc00..=0xdfff => Some(false),
            _ => None,
        }
    };
    let mut at = 0;
    while at < message.len() {
        let rest = &message[at..];
        at += match (half(rest), rest.first()) {
            (Some(true), _) if half(&rest[6..]) == Some(false) => 12,
            (Some(_), _) => {
                message[at + 2..at + 6].copy_from_slice(b"fffd");
                6
            }
            (None, Some(b'\\')) => 2,
            _ => 1,
        };
    }
    Ok(serde_json::from_slice(message)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_characters_are_replaced() {
        let mut message =
            br#"{"a":"\ud83d\ude00 \ud83d \ude00 \\ud83d \u0041","b":"\ud83d"}"#.to_vec();
        let value = parse(&mut message).unwrap();
        assert_eq!(value["a"], "\u{1f600} \u{fffd} \u{fffd} \\ud83d A");
        assert_eq!(value["b"], "\u{fffd}");
        assert!(parse(&mut br#"{"a":"\ud83"#.to_vec()).is_err());
    }
}
