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

/// The size to begin with, enough for 25 Mbps from a site 20 ms away.
const FIRST: usize = 64 * 1024;
/// A round needs this much to say something. The site may have had no more to send.
const TELLING: usize = 32 * 1024;
/// From here on the kernel decides, as it does without this module.
const MOST: usize = 4 * 1024 * 1024;
/// How long to watch before changing the size, at least. A burst into an empty link is over by then.
const ROUND: Duration = Duration::from_millis(100);

/// Sizes the receive buffer of one connection to a site to twice what the link takes in one round
/// trip to that site. It never gets smaller: the site may already have sent what the old size allowed, and
/// the kernel would throw that away.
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
        this.resize(target, FIRST);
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
        if self.round_bytes < TELLING {
            return;
        }
        let elapsed = self.round_start.elapsed();
        if elapsed < ROUND.max(round_trip) {
            return;
        }
        let per_round_trip =
            self.round_bytes as f64 * round_trip.as_secs_f64() / elapsed.as_secs_f64();
        self.round_bytes = 0;
        self.resize(target, size_for(per_round_trip, self.size));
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

/// The size to use after one of `size` let this much through per round trip. A power of two, so that
/// small changes in speed change nothing. Never less than before.
fn size_for(per_round_trip: f64, size: usize) -> usize {
    // A buffer that was used up held the site back, so the link may be far faster than measured.
    let held_back = per_round_trip > 0.7 * size as f64;
    let room = if held_back { 4.0 } else { 2.0 };
    ((room * per_round_trip) as usize)
        .next_power_of_two()
        .clamp(size, MOST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_follows_what_the_link_takes_per_round_trip() {
        // 6 Mbps from a site 20 ms away, 85 Mbps from one 100 ms away, and a local network.
        assert_eq!(size_for(750_000.0 * 0.02, FIRST), FIRST);
        assert_eq!(size_for(10_600_000.0 * 0.1, 2 << 20), MOST);
        assert_eq!(size_for(100_000_000.0 * 0.0002, FIRST), FIRST);
        assert_eq!(size_for(10_600_000.0 * 0.02, 512 * 1024), 512 * 1024);
        assert_eq!(
            size_for(100_000.0 * 0.02, 1 << 20),
            1 << 20,
            "never smaller"
        );
    }

    #[test]
    fn a_buffer_that_held_the_site_back_grows_fourfold() {
        assert_eq!(size_for(FIRST as f64, FIRST), 4 * FIRST);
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
        assert!(waiting <= 2 * FIRST, "{waiting} bytes waited in the relay");
    }
}
