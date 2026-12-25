//! Steps out of the way of browsers where the internet is far away.
//!
//! Chrome loads a page more gently on a slow network, so that a clicked link needn't wait behind
//! the old page. It judges the network by its own connections to sites. Behind a proxy on this
//! device it has none, takes every network for a fast one, and fills the link. On recorded
//! satellite Wi-Fi that made clicked links a quarter slower. So the port in the automatic setup
//! file closes there, and browsers go straight to the sites, as the file tells them to.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpSocket};
use tracing::{debug, info};

use super::accelerator::DirectAccelerator;

/// Only a high satellite takes this long for every site.
const FAR: Duration = Duration::from_millis(300);
/// How many sites have to answer before that counts.
const ENOUGH_ANSWERS: u32 = 3;
/// How long to wait before trying to open the port again.
const RETRY: Duration = Duration::from_secs(5);
const BACKLOG: u32 = 1024;

/// How long sites took to answer the start of encryption on one network.
#[derive(Default)]
pub(super) struct Answers {
    count: u32,
    fastest: Option<Duration>,
}

impl Answers {
    pub(super) fn add(&mut self, took: Duration) {
        self.count = self.count.saturating_add(1);
        self.fastest = Some(self.fastest.map_or(took, |fastest| fastest.min(took)));
    }

    /// Goes by the fastest answer, because any site can be slow.
    fn are_far(&self) -> bool {
        self.count >= ENOUGH_ANSWERS && self.fastest.is_some_and(|fastest| fastest >= FAR)
    }
}

impl DirectAccelerator {
    /// Tells [`serve_while_near`](Self::serve_while_near) what the answers so far say. Fast names
    /// are a reason of their own to stay in use.
    pub(super) fn judge_distance(&self) {
        let is_far = self.network().answers.are_far() && !self.uses_public_names();
        if self.is_far.send_replace(is_far) != is_far {
            info!(is_far, "how far away the internet is");
        }
    }

    /// Runs `serve` on `listener`, except while the internet is far away. The port then refuses
    /// connections at once, and open ones carry on.
    pub(crate) async fn serve_while_near<F: Future<Output = ()>>(
        self: Arc<Self>,
        listener: TcpListener,
        at: SocketAddr,
        serve: impl Fn(TcpListener) -> F,
    ) {
        let mut is_far = self.is_far.subscribe();
        let mut listener = listener;
        loop {
            tokio::select! {
                () = serve(listener) => return,
                // The sender lives as long as `self`.
                _ = is_far.wait_for(|far| *far) => {}
            }
            // Keeps the system from giving this port to a program that asks for any free one.
            let held = hold(at);
            let _ = is_far.wait_for(|far| !*far).await;
            listener = reopen(held, at).await;
        }
    }
}

/// A socket that has the port but doesn't listen on it.
fn hold(at: SocketAddr) -> io::Result<TcpSocket> {
    let socket = if at.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.bind(at)?;
    Ok(socket)
}

async fn reopen(mut held: io::Result<TcpSocket>, at: SocketAddr) -> TcpListener {
    loop {
        match held.and_then(|socket| socket.listen(BACKLOG)) {
            Ok(listener) => return listener,
            Err(e) => debug!(error = %e, "can't open the browsers' port again"),
        }
        tokio::time::sleep(RETRY).await;
        held = hold(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream;

    fn answers(ms: &[u64]) -> Answers {
        let mut answers = Answers::default();
        for ms in ms {
            answers.add(Duration::from_millis(*ms));
        }
        answers
    }

    #[test]
    fn one_quick_answer_shows_that_the_internet_is_near() {
        assert!(answers(&[610, 580, 900]).are_far());
        assert!(!answers(&[610, 40, 900]).are_far());
        assert!(!answers(&[610, 580]).are_far());
    }

    #[tokio::test]
    async fn the_port_refuses_browsers_only_while_the_internet_is_far() {
        let accel = Arc::new(DirectAccelerator::new());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let serving = tokio::spawn(accel.clone().serve_while_near(
            listener,
            at,
            |listener| async move {
                loop {
                    let _ = listener.accept().await;
                }
            },
        ));
        let reaches = |wanted: bool| async move {
            while TcpStream::connect(at).await.is_ok() != wanted {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let within = |what| tokio::time::timeout(Duration::from_secs(5), what);
        within(reaches(true)).await.unwrap();
        for _ in 0..2 {
            let generation = accel.network().generation;
            for _ in 0..ENOUGH_ANSWERS {
                accel.learn_round_trip(Duration::from_millis(600), generation);
            }
            within(reaches(false)).await.unwrap();
            accel.network_changed();
            within(reaches(true)).await.unwrap();
        }
        serving.abort();
    }
}
