//! Stands in for `player` where the kernel offers no jail for it: anywhere but Linux.

use super::reply::send_reply;
use crate::config::RelayConfig;
use crate::edge::OriginFetcher;
use crate::owner::Owner;
use anyhow::Result;
use skymux_proto::express::{ExpressReply, ExpressRequest};
use skymux_proto::session::SendHalf;

/// Take `express_video_encoder` out of the settings, because it cannot be used here.
pub(super) async fn prepare(mut config: RelayConfig) -> RelayConfig {
    if config.express_video_encoder.take().is_some() {
        tracing::warn!("Express plays videos only on Linux");
    }
    config
}

pub(super) async fn play(
    out: &SendHalf,
    _: ExpressRequest,
    _: OriginFetcher,
    _: Owner,
) -> Result<()> {
    send_reply(&mut &*out, &ExpressReply::TurnedOff).await
}
