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
        let message = serde_json::from_slice(&self.partial);
        self.partial.clear();
        Ok(message?)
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
