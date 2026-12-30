//! When something happened on this host, in an order all its processes share.
use std::{ops::Add, time::Duration};

/// A reading of the monotonic clock. Unlike an `Instant` it can be written down
/// for another process, and unlike the wall clock nobody can set it. It is never
/// converted to or from either: two clocks are read a moment apart, and a pause
/// in between would move it past the events around it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Moment(u64);

impl Moment {
    pub fn now() -> Self {
        Self(clock())
    }

    /// For another process on this host, until the next restart.
    pub fn nanos(self) -> u64 {
        self.0
    }

    pub fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Zero when `earlier` is the later one.
    pub fn since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    /// None from before the clock started.
    pub fn checked_sub(self, by: Duration) -> Option<Self> {
        let by = u64::try_from(by.as_nanos()).ok()?;
        self.0.checked_sub(by).map(Self)
    }
}

impl Add<Duration> for Moment {
    type Output = Self;

    fn add(self, by: Duration) -> Self {
        Self(self.0 + by.as_nanos() as u64)
    }
}

#[cfg(unix)]
fn clock() -> u64 {
    #[cfg(target_vendor = "apple")]
    const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_vendor = "apple"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: it only fills in the struct it is given.
    unsafe { libc::clock_gettime(CLOCK, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

#[cfg(windows)]
fn clock() -> u64 {
    #[link(name = "kernel32")]
    extern "system" {
        fn QueryPerformanceCounter(count: *mut i64) -> i32;
        fn QueryPerformanceFrequency(per_second: *mut i64) -> i32;
    }
    let (mut count, mut per_second) = (0, 0);
    // SAFETY: each only fills in the integer it is given.
    unsafe {
        QueryPerformanceCounter(&mut count);
        QueryPerformanceFrequency(&mut per_second);
    }
    (count as u128 * 1_000_000_000 / per_second.max(1) as u128) as u64
}
