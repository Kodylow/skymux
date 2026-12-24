//! How much of a site's answer the relay's kernel may collect before the link wants it.
//!
//! A site sends what a page needs most first: a late style sheet overtakes a script that is still
//! being sent, and nothing more comes of a page that was left. It can only do that with bytes it has
//! not sent yet. The relay is close to the site, so the kernel would accept megabytes that then wait
//! here for a slow link, in the order they came. A small receive buffer leaves them with the site.

use std::time::Duration;

use skymux_net::{min_round_trip, set_receive_buffer, ReceiveBuffer};
use tokio::net::TcpStream;
use tokio::time::Instant;

/// Enough for 25 Mbps from a site 20 ms away.
const LEAST: usize = 64 * 1024;
/// From here on the kernel decides, as it does without this module.
const MOST: usize = 4 * 1024 * 1024;
/// How long to watch before changing the size, at least. A burst into an empty link is over by then.
const ROUND: Duration = Duration::from_millis(100);

/// Sizes the receive buffer of one connection to a site to twice what the link takes in one round
/// trip to that site. Twice, so that a buffer that holds the site back soon grows.
pub(crate) struct ReadAhead {
    size: usize,
    /// `None` where the size can't be changed.
    round_trip: Option<Duration>,
    round_start: Instant,
    round_bytes: usize,
}

impl ReadAhead {
    pub(crate) fn new(target: &TcpStream) -> Self {
        let mut this = Self {
            size: 0,
            round_trip: min_round_trip(target),
            round_start: Instant::now(),
            round_bytes: 0,
        };
        this.resize(target, LEAST);
        this
    }

    /// Call after every read.
    pub(crate) fn read(&mut self, target: &TcpStream, len: usize) {
        let Some(round_trip) = self.round_trip else {
            return;
        };
        if self.round_bytes == 0 {
            self.round_start = Instant::now();
        }
        self.round_bytes += len;
        // A smaller round says nothing: the site may have had no more to send.
        if self.round_bytes < LEAST {
            return;
        }
        let elapsed = self.round_start.elapsed();
        if elapsed < ROUND.max(2 * round_trip) {
            return;
        }
        let per_round_trip =
            self.round_bytes as f64 * round_trip.as_secs_f64() / elapsed.as_secs_f64();
        self.round_bytes = 0;
        self.resize(target, size_for(per_round_trip));
    }

    fn resize(&mut self, target: &TcpStream, size: usize) {
        if self.round_trip.is_none() || size == self.size {
            return;
        }
        self.size = size;
        let wanted = if size == MOST {
            ReceiveBuffer::Automatic
        } else {
            ReceiveBuffer::Bytes(size)
        };
        if !set_receive_buffer(target, wanted) {
            self.round_trip = None;
        }
    }
}

/// A power of two, so that small changes in speed change nothing.
fn size_for(per_round_trip: f64) -> usize {
    ((2.0 * per_round_trip) as usize)
        .next_power_of_two()
        .clamp(LEAST, MOST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_follows_what_the_link_takes_per_round_trip() {
        // 6 Mbps from a site 20 ms away, 85 Mbps from one 100 ms away, and a local network.
        assert_eq!(size_for(750_000.0 * 0.02), LEAST);
        assert_eq!(size_for(10_600_000.0 * 0.1), MOST);
        assert_eq!(size_for(100_000_000.0 * 0.0002), LEAST);
        assert_eq!(size_for(10_600_000.0 * 0.02), 512 * 1024);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn site_keeps_what_nobody_reads_yet() {
        let site = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = TcpStream::connect(site.local_addr().unwrap())
            .await
            .unwrap();
        let (sender, _) = site.accept().await.unwrap();
        let ahead = ReadAhead::new(&target);
        if ahead.round_trip.is_none() {
            eprintln!("skipped: this kernel can't hold a site back");
            return;
        }
        let chunk = [0; 16 * 1024];
        let stalled = Duration::from_millis(300);
        while tokio::time::timeout(stalled, sender.writable())
            .await
            .is_ok()
        {
            let _ = sender.try_write(&chunk);
        }
        let mut buf = vec![0; 8 * 1024 * 1024];
        let waiting = target.peek(&mut buf).await.unwrap();
        assert!(waiting <= 2 * LEAST, "{waiting} bytes waited in the relay");
    }
}
