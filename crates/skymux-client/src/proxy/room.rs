//! How many app connections the proxies take at once.

use tokio::sync::Semaphore;

/// Direct Mode inside someone's app, whose limit on open files is not ours to use up.
const MAX_DIRECT_IN_APP: usize = 512;
/// Direct Mode in a program of its own. Bounds memory where the system allows any number of files.
const MAX_DIRECT: u64 = 4096;
/// Files for everything but app connections: the dashboard, relay connections, lookups, the extra
/// attempts of a race and answers to apps that find no room. A quarter of a low limit, but enough
/// for the dashboard.
const MIN_KEPT_FILES: u64 = 64;
const MAX_KEPT_FILES: u64 = 256;

/// `open_files` is how many files the program may open, if they are all for SkyMux. `steps_aside` says
/// whether some sites go directly beside a relay.
pub(crate) fn most_connections(
    open_files: Option<u64>,
    is_direct: bool,
    steps_aside: bool,
) -> usize {
    let Some(files) = open_files else {
        return if is_direct {
            MAX_DIRECT_IN_APP
        } else {
            Semaphore::MAX_PERMITS
        };
    };
    let kept = (files / 4).clamp(MIN_KEPT_FILES, MAX_KEPT_FILES);
    // One for the app and one for the site. Through a relay, sites share a few connections.
    let each = if is_direct || steps_aside { 2 } else { 1 };
    let mut most = (files.saturating_sub(kept) / each).max(1);
    if is_direct {
        most = most.min(MAX_DIRECT);
    }
    usize::try_from(most).map_or(Semaphore::MAX_PERMITS, |n| n.min(Semaphore::MAX_PERMITS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_leave_files_for_the_dashboard() {
        assert_eq!(most_connections(Some(256), true, false), 96);
        assert_eq!(most_connections(Some(1024), true, false), 384);
        assert_eq!(most_connections(Some(1_048_576), true, false), 4096);
        assert_eq!(most_connections(Some(256), false, false), 192);
        assert_eq!(most_connections(Some(256), false, true), 96);
        assert_eq!(most_connections(Some(0), true, false), 1);
        let unlimited = most_connections(Some(u64::MAX), false, false);
        assert_eq!(unlimited, Semaphore::MAX_PERMITS);
    }
}
