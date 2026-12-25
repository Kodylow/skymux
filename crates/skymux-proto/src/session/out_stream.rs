//! A stream with something to send, and how urgent it is.

use std::sync::Arc;

use smallvec::SmallVec;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::flow::ByteQueue;
use crate::frame::Frame;

/// Streams that sent less than each of these go ahead of those that sent more.
pub(super) const LEVELS: [u64; 4] = [5 * 1024, 64 * 1024, 256 * 1024, 1024 * 1024];
/// Levels that belong to pages rather than large transfers.
pub(super) const PAGE_LEVELS: usize = 3;
/// Where background streams wait, behind everything else.
pub(super) const BACKGROUND: usize = LEVELS.len() + 1;

/// Carriers that something was sent on, almost always one or two.
pub(super) type LaneSet = SmallVec<[u32; 4]>;

/// A request to open a stream, and the carriers it is on.
pub(super) struct Opening {
    pub(super) frame: Frame,
    pub(super) lanes: LaneSet,
}

/// What a stream is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// A page while it has sent little, and a large transfer after that.
    Ordinary,
    /// Always part of a page, however much it sends.
    Page,
    /// Nobody is waiting for it.
    Background,
}

pub(super) struct OutStream {
    pub(super) id: u32,
    /// Bytes not sent yet.
    pub(super) queue: ByteQueue,
    pub(super) limit: u64,
    /// Until it is acknowledged. No other frame of the stream may reach the other end before it.
    /// Boxed because a stream needs it for its first round trip only.
    pub(super) open: Option<Box<Opening>>,
    pub(super) finished: bool,
    /// Frames sent and not acknowledged.
    pub(super) in_flight: usize,
    pub(super) closed: bool,
    /// Bytes sent since the stream was last quiet.
    pub(super) recent: u64,
    /// Bytes still to come of what the stream was sending when it was last asked for more.
    pub(super) old: u64,
    /// Goes ahead of the others in line, because someone probably waits for just this answer.
    pub(super) first: bool,
    /// When it was last asked for more.
    pub(super) asked: Option<Instant>,
    pub(super) kind: Kind,
    pub(super) last_sent: Instant,
    pub(super) scheduled: bool,
    pub(super) changed: Arc<Notify>,
}

impl OutStream {
    pub(super) fn has_work(&self) -> bool {
        self.queue.len() > 0 || self.finished
    }

    pub(super) fn level(&self) -> usize {
        let last = match self.kind {
            Kind::Background => return BACKGROUND,
            Kind::Page => PAGE_LEVELS - 1,
            Kind::Ordinary => LEVELS.len(),
        };
        let level = LEVELS.iter().position(|limit| self.recent < *limit);
        level.map_or(last, |level| level.min(last))
    }
}
