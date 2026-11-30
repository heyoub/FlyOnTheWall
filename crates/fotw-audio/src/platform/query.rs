use crate::error::TapError;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

#[derive(Clone, Copy)]
pub(super) enum QueryPurpose {
    Meter,
    CaptureRoute,
    RenderRoute,
    Enumeration,
}

pub(super) fn run_query<T: Send + 'static>(
    purpose: QueryPurpose,
    timeout: Duration,
    query: impl FnOnce() -> Result<T, TapError> + Send + 'static,
) -> Result<T, TapError> {
    // Each route can replace one wedged lookup. The meter and enumeration
    // each have only one slot, so they cannot exhaust a route's workers.
    static METER: QueryGate = QueryGate::new(1);
    static CAPTURE_ROUTE: QueryGate = QueryGate::new(2);
    static RENDER_ROUTE: QueryGate = QueryGate::new(2);
    static ENUMERATION: QueryGate = QueryGate::new(1);
    let gate = match purpose {
        QueryPurpose::Meter => &METER,
        QueryPurpose::CaptureRoute => &CAPTURE_ROUTE,
        QueryPurpose::RenderRoute => &RENDER_ROUTE,
        QueryPurpose::Enumeration => &ENUMERATION,
    };
    gate.run(timeout, query)
}

/// A slot belongs to its worker until the operation returns or unwinds.
pub(super) struct QueryGate {
    capacity: usize,
    active: AtomicUsize,
}

struct Slot(&'static QueryGate);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn not_answering() -> TapError {
    TapError::platform("the Windows audio service did not answer in time")
}

impl QueryGate {
    pub(super) const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            active: AtomicUsize::new(0),
        }
    }

    #[cfg(all(windows, test))]
    pub(super) fn outstanding(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    pub(super) fn run<T: Send + 'static>(
        &'static self,
        timeout: Duration,
        query: impl FnOnce() -> Result<T, TapError> + Send + 'static,
    ) -> Result<T, TapError> {
        self.active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < self.capacity).then_some(active + 1)
            })
            .map_err(|_| not_answering())?;
        let slot = Slot(self);
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("fotw-wasapi-query".into())
            .spawn(move || {
                let result = query();
                drop(slot);
                let _ = tx.send(result);
            })
            .map_err(|e| TapError::io("spawning an audio query thread", e))?;
        match rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(not_answering()),
            Err(RecvTimeoutError::Disconnected) => Err(TapError::platform(
                "an audio query thread ended without an answer",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review8_meter_and_one_stuck_route_cannot_block_reconciliation() {
        let short = Duration::from_millis(10);
        let generous = Duration::from_secs(2);
        let (release_meter, stalled_meter) = mpsc::channel::<()>();
        let (release_route, stalled_route) = mpsc::channel::<()>();
        assert!(
            run_query(QueryPurpose::Meter, short, move || {
                let _ = stalled_meter.recv();
                Ok(())
            })
            .is_err()
        );
        // Keep both stalled workers alive until after all assertions.
        let _release = (release_meter, release_route);
        assert_eq!(
            run_query(QueryPurpose::RenderRoute, generous, || Ok(10)).ok(),
            Some(10),
            "a stuck meter masked the current render endpoint"
        );
        assert!(
            run_query(QueryPurpose::RenderRoute, short, move || {
                let _ = stalled_route.recv();
                Ok(())
            })
            .is_err()
        );
        assert_eq!(
            run_query(QueryPurpose::RenderRoute, generous, || Ok(20)).ok(),
            Some(20),
            "one stuck render query prevented retry"
        );
        let (release_second, stalled_second) = mpsc::channel::<()>();
        assert!(
            run_query(QueryPurpose::RenderRoute, short, move || {
                let _ = stalled_second.recv();
                Ok(())
            })
            .is_err()
        );
        assert!(run_query(QueryPurpose::RenderRoute, generous, || Ok(21)).is_err());
        assert_eq!(
            run_query(QueryPurpose::CaptureRoute, generous, || Ok(30)).ok(),
            Some(30)
        );
        assert_eq!(
            run_query(QueryPurpose::Enumeration, generous, || Ok(40)).ok(),
            Some(40)
        );
        drop(release_second);
    }
}
