use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll, Waker};

use quinn::SendStream;
use tokio::io::AsyncWrite;

/// Bytes a stream sends ahead of bulk traffic: TLS ServerHello, headers and small responses.
const INTERACTIVE_BYTES: usize = 32 * 1024;
const BULK_PRIORITY: i32 = -1;

/// Lets interactive streams into a connection's send buffer before bulk streams.
///
/// QUIC stream priority only orders data that is already buffered. Once downloads fill the
/// buffer, every acknowledgement wakes all blocked writers, and without this the downloads win
/// nearly every time and a small response waits for seconds.
#[derive(Clone, Default)]
pub struct SendQueue(Arc<Mutex<QueueState>>);

#[derive(Default)]
struct QueueState {
    interactive_waiting: usize,
    parked_bulk: Vec<Waker>,
}

impl SendQueue {
    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Park a bulk writer if an interactive one is waiting for space.
    fn park_bulk(&self, cx: &Context<'_>) -> bool {
        let mut state = self.lock();
        let park = state.interactive_waiting > 0;
        if park && !state.parked_bulk.iter().any(|w| w.will_wake(cx.waker())) {
            state.parked_bulk.push(cx.waker().clone());
        }
        park
    }

    fn interactive_blocked(&self) {
        self.lock().interactive_waiting += 1;
    }

    fn interactive_unblocked(&self) {
        let mut state = self.lock();
        state.interactive_waiting -= 1;
        if state.interactive_waiting == 0 {
            state.parked_bulk.drain(..).for_each(Waker::wake);
        }
    }
}

/// Sends a stream's first bytes ahead of other streams' bulk data, then joins the bulk class.
pub struct PrioritySend {
    inner: SendStream,
    queue: SendQueue,
    interactive_left: usize,
    waiting: bool,
}

impl PrioritySend {
    /// `queue` must be shared by all streams of one connection.
    pub fn new(inner: SendStream, queue: SendQueue) -> Self {
        Self {
            inner,
            queue,
            interactive_left: INTERACTIVE_BYTES,
            waiting: false,
        }
    }

    pub fn reset(&mut self) {
        // An error only means the stream is already closed.
        let _ = self.inner.reset(0u32.into());
    }

    fn set_waiting(&mut self, waiting: bool) {
        if self.waiting != waiting {
            self.waiting = waiting;
            if waiting {
                self.queue.interactive_blocked();
            } else {
                self.queue.interactive_unblocked();
            }
        }
    }
}

impl Drop for PrioritySend {
    fn drop(&mut self) {
        self.set_waiting(false);
    }
}

impl AsyncWrite for PrioritySend {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let interactive = this.interactive_left > 0;
        if !interactive && this.queue.park_bulk(cx) {
            return Poll::Pending;
        }
        let written = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.set_waiting(interactive && written.is_pending());
        let n = ready!(written)?;
        if interactive {
            this.interactive_left = this.interactive_left.saturating_sub(n);
            if this.interactive_left == 0 {
                let _ = this.inner.set_priority(BULK_PRIORITY);
            }
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}
