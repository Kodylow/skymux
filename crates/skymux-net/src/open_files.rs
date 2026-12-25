//! The system's limit on open files, which every connection counts toward.

/// Raises this program's limit on open files as far as the system lets it, and returns the limit
/// that now holds. `None` if there is none, or if it is unknown.
///
/// For whole programs only. In a library inside someone's app, the limit is the app's to choose.
#[cfg(unix)]
#[allow(
    clippy::unnecessary_cast,
    reason = "`rlim_t` is narrower on 32-bit Android"
)]
pub fn raise_open_file_limit() -> Option<u64> {
    let mut limit = read_limit()?;
    let now = limit.rlim_cur;
    raise(now, &highest_limits(limit.rlim_max), |wanted| {
        limit.rlim_cur = wanted;
        // SAFETY: the pointer is to a live `rlimit`, which the call only reads.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 }
    });
    let now = read_limit()?.rlim_cur;
    (now != libc::RLIM_INFINITY).then_some(now as u64)
}

#[cfg(not(unix))]
pub fn raise_open_file_limit() -> Option<u64> {
    None
}

#[cfg(unix)]
fn read_limit() -> Option<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer is to a live `rlimit`, which the call fills in.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    (rc == 0).then_some(limit)
}

/// Sets the first of `wanted` that is more than `now` and that the system takes.
#[cfg(unix)]
fn raise(now: libc::rlim_t, wanted: &[libc::rlim_t], mut set: impl FnMut(libc::rlim_t) -> bool) {
    let _ = wanted.iter().any(|&limit| limit > now && set(limit));
}

/// What to ask for, best first.
#[cfg(all(unix, not(target_vendor = "apple")))]
fn highest_limits(maximum: libc::rlim_t) -> [libc::rlim_t; 1] {
    [maximum]
}

/// The maximum is usually "unlimited" here, but the kernel refuses more than its own limit for one
/// program, and some versions more than `OPEN_MAX`.
#[cfg(target_vendor = "apple")]
fn highest_limits(maximum: libc::rlim_t) -> [libc::rlim_t; 2] {
    const OPEN_MAX: libc::rlim_t = 10_240;
    let mut per_program: libc::c_int = 0;
    let mut len = std::mem::size_of_val(&per_program);
    // SAFETY: the name ends in a zero byte, and the kernel writes one int, whose size is in `len`.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut per_program).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let kernel = libc::rlim_t::try_from(per_program)
        .ok()
        .filter(|&limit| rc == 0 && limit > 0)
        .unwrap_or(OPEN_MAX);
    [maximum.min(kernel), maximum.min(OPEN_MAX)]
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The limit after asking a system that refuses more than `most`.
    fn raised(now: libc::rlim_t, wanted: &[libc::rlim_t], most: libc::rlim_t) -> libc::rlim_t {
        let mut limit = now;
        raise(now, wanted, |wanted| {
            let taken = wanted <= most;
            if taken {
                limit = wanted;
            }
            taken
        });
        limit
    }

    #[test]
    fn a_refused_limit_leads_to_the_next_lower_one_and_never_below_the_current() {
        assert_eq!(raised(256, &[61_440, 10_240], 100_000), 61_440);
        assert_eq!(raised(256, &[61_440, 10_240], 20_000), 10_240);
        assert_eq!(raised(256, &[61_440, 10_240], 1_000), 256);
        assert_eq!(raised(30_000, &[61_440, 10_240], 50_000), 30_000);
    }
}
