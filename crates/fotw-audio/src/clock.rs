//! The one host clock every tap stamps from (seam rule 3).
//!
//! macOS capture uses a process-relative continuous clock that includes sleep.
//! Other platforms retain their monotonic `Instant` clock. Native clock types
//! stay below the platform boundary; taps and supervisors use [`host_ns`].
//!
//! # Why there is a trait as well as a function
//!
//! The stall watchdog's thresholds are 5 and 8 seconds. Testing it against
//! [`host_ns`] would mean a test suite that sleeps, and a 13-second test is a
//! test nobody runs. [`Clock`] is the injection point: production passes
//! [`HostClock`], tests pass `testing::ManualClock`, and the detection logic
//! itself never reads a clock at all — it takes `now_ns` as an argument.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

/// The recording owner's one-way Stop boundary, shared with capture workers.
#[derive(Clone, Debug)]
pub struct CaptureStop(Arc<StopState>);

#[derive(Debug)]
struct StopState {
    requested: AtomicU64,
    callbacks: AtomicUsize,
}

pub(crate) struct CaptureAdmission<'a>(&'a AtomicUsize);

impl Drop for CaptureAdmission<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Default for CaptureStop {
    fn default() -> Self {
        Self(Arc::new(StopState {
            requested: AtomicU64::new(u64::MAX),
            callbacks: AtomicUsize::new(0),
        }))
    }
}

const NO_STOP: u64 = u64::MAX;
const STOP_CLAIMED: u64 = u64::MAX - 1;

impl CaptureStop {
    /// Claim Stop before sampling the clock, so a concurrent writer cannot
    /// advance past a timestamp that is still being sampled.
    pub fn request(&self, clock: &dyn Clock) {
        if self
            .0
            .requested
            .compare_exchange(NO_STOP, STOP_CLAIMED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.0
                .requested
                .store(clock.now_ns().min(STOP_CLAIMED - 1), Ordering::SeqCst);
        }
    }

    /// Whether the first Stop has claimed this recording.
    #[must_use]
    pub fn is_requested(&self) -> bool {
        self.0.requested.load(Ordering::SeqCst) != NO_STOP
    }

    /// Freeze the boundary at the first accepted request on the capture clock.
    pub fn request_at(&self, host_ns: u64) {
        let _ = self.0.requested.compare_exchange(
            u64::MAX,
            host_ns.min(STOP_CLAIMED - 1),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    /// The frozen stop instant, if Stop has been requested.
    #[must_use]
    pub fn requested_at(&self) -> Option<u64> {
        let now = self.0.requested.load(Ordering::SeqCst);
        (now < STOP_CLAIMED).then_some(now)
    }

    pub(crate) fn admit_callback(&self) -> Option<CaptureAdmission<'_>> {
        let callbacks = &self.0.callbacks;
        // Begin before checking Stop. Once it is requested, a pump that sees
        // zero knows no further admitted callback can publish to the rings.
        callbacks.fetch_add(1, Ordering::SeqCst);
        let admitted = CaptureAdmission(callbacks);
        (!self.is_requested()).then_some(admitted)
    }

    /// An admitted callback may still be publishing its samples.
    #[must_use]
    pub fn callbacks_pending(&self) -> bool {
        self.0.callbacks.load(Ordering::SeqCst) != 0
    }
}

/// A source of monotonic nanoseconds.
///
/// `Send + Sync` because the supervisor holds one behind an `Arc` and is
/// driven from a different thread than the one that built it.
pub trait Clock: Send + Sync {
    /// Nanoseconds on this clock. Must be monotonically non-decreasing.
    fn now_ns(&self) -> u64;
}

/// The real clock: the process-wide monotonic host clock of [`host_ns`].
#[derive(Debug, Clone, Copy, Default)]
pub struct HostClock;

impl Clock for HostClock {
    fn now_ns(&self) -> u64 {
        host_ns()
    }
}

/// The legacy Instant stopwatch epoch. On macOS this is not the capture
/// epoch; it remains available for callers measuring awake-time intervals.
static EPOCH: OnceLock<Instant> = OnceLock::new();

/// Nanoseconds on the process-wide monotonic host clock.
///
/// Monotonically non-decreasing for the life of the process. The absolute
/// value is meaningless on its own; only differences between two readings are.
#[must_use]
pub fn host_ns() -> u64 {
    #[cfg(target_os = "macos")]
    {
        crate::platform::macos::capture_clock::host_ns()
    }
    #[cfg(not(target_os = "macos"))]
    {
        ns_since(*EPOCH.get_or_init(Instant::now))
    }
}

/// Nanoseconds elapsed on an Instant stopwatch since `origin`, saturating.
/// This compatibility helper excludes macOS sleep. For capture elapsed time,
/// subtract two [`host_ns`] readings instead.
#[must_use]
pub fn ns_since(origin: Instant) -> u64 {
    u64::try_from(Instant::now().saturating_duration_since(origin).as_nanos()).unwrap_or(u64::MAX)
}

/// The legacy Instant stopwatch epoch, initialized on first use.
/// This is not the macOS capture epoch and must not convert native capture
/// timestamps. Use [`host_ns`] for the shared capture timeline.
#[must_use]
pub fn epoch() -> Instant {
    *EPOCH.get_or_init(Instant::now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_claim_fences_writers_even_before_timestamp_publication() {
        struct CheckCaptureStop(CaptureStop);
        impl Clock for CheckCaptureStop {
            fn now_ns(&self) -> u64 {
                assert!(self.0.is_requested());
                assert!(self.0.requested_at().is_none());
                assert!(self.0.admit_callback().is_none());
                25
            }
        }
        let stop = CaptureStop::default();
        stop.request(&CheckCaptureStop(stop.clone()));
        assert_eq!(stop.requested_at(), Some(25));
    }

    #[test]
    fn stop_waits_for_admitted_callbacks_and_rejects_new_ones() {
        let stop = CaptureStop::default();
        let admitted = stop.admit_callback();
        assert!(admitted.is_some());
        stop.request_at(123);
        assert!(stop.admit_callback().is_none());
        assert!(stop.callbacks_pending());
        drop(admitted);
        assert!(!stop.callbacks_pending());
        assert_eq!(stop.requested_at(), Some(123));
    }

    #[test]
    fn host_ns_is_monotonic() {
        let mut last = host_ns();
        for _ in 0..1_000 {
            let now = host_ns();
            assert!(now >= last, "{now} < {last}");
            last = now;
        }
    }

    #[test]
    fn the_epoch_is_stable_across_calls() {
        assert_eq!(epoch(), epoch());
    }
}
