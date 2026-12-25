//! The way back to a reader, and what goes there instead of a page.

use anyhow::Result;
use bytes::Bytes;
use skymux_proto::express::{ExpressReply, REPLY};
use skymux_proto::session::SendHalf;
use std::future::Future;

/// The way back to a reader.
pub(crate) trait Answer: Send {
    /// Waits until there is room for more.
    fn ready(&mut self) -> impl Future<Output = ()> + Send;
    /// Waits until at most `left` bytes have not been sent.
    fn nearly_sent(&mut self, left: usize) -> impl Future<Output = ()> + Send;
    fn write(&mut self, bytes: Bytes) -> impl Future<Output = Result<()>> + Send;
}

impl<A: Answer> Answer for &mut A {
    async fn ready(&mut self) {
        (**self).ready().await;
    }

    async fn nearly_sent(&mut self, left: usize) {
        (**self).nearly_sent(left).await;
    }

    async fn write(&mut self, bytes: Bytes) -> Result<()> {
        (**self).write(bytes).await
    }
}

impl Answer for &SendHalf {
    async fn ready(&mut self) {
        SendHalf::ready(self).await;
    }

    async fn nearly_sent(&mut self, left: usize) {
        SendHalf::nearly_sent(self, left).await;
    }

    async fn write(&mut self, bytes: Bytes) -> Result<()> {
        SendHalf::write(self, bytes)
    }
}

pub(super) async fn send_reply(out: &mut impl Answer, reply: &ExpressReply) -> Result<()> {
    let mut answer = vec![REPLY];
    serde_json::to_writer(&mut answer, reply)?;
    out.write(answer.into()).await
}

pub(super) fn too_busy() -> ExpressReply {
    ExpressReply::Failed {
        reason: "The SkyMux server is busy with other pages. Try again in a minute.".to_string(),
    }
}
