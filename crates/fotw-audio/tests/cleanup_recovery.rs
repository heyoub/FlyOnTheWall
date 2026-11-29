//! Native cleanup evidence must survive recovery, Stop, and new sessions.
use fotw_audio::supervisor::{CaptureSupervisor, PollOutcome, SupervisorConfig};
use fotw_audio::testing::{ManualClock, SinkHandle};
use fotw_audio::watchdog::{OutputActivity, TapActivity};
use fotw_audio::{AudioTap, CleanupState, FrameSink, SampleFormat, StreamFormat, TapError, TapId};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Tap {
    id: TapId,
    sink: Arc<Mutex<Option<Box<dyn FrameSink>>>>,
    cleanup: CleanupState,
    fail_start: bool,
}
impl AudioTap for Tap {
    fn id(&self) -> &TapId {
        &self.id
    }
    fn format(&self) -> StreamFormat {
        StreamFormat::new(48000, 1, SampleFormat::F32)
    }
    fn format_is_authoritative(&self) -> bool {
        true
    }
    fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
        *self.sink.lock().unwrap() = Some(sink);
        if self.fail_start {
            Err(self.failure())
        } else {
            Ok(self.format())
        }
    }
    fn stop(&mut self) -> Result<(), TapError> {
        Err(self.failure())
    }
}
impl Tap {
    fn failure(&self) -> TapError {
        TapError::Cleanup {
            state: self.cleanup,
            message: "injected native failure".into(),
        }
    }
}
type Callback = Arc<Mutex<Option<Box<dyn FrameSink>>>>;
type Setup = (
    CaptureSupervisor,
    Arc<ManualClock>,
    Arc<Mutex<usize>>,
    Callback,
);
fn setup(cleanup: CleanupState, fail_start: bool) -> Setup {
    let clock = ManualClock::new();
    let opens = Arc::new(Mutex::new(0));
    let opened = opens.clone();
    let sink = Arc::new(Mutex::new(None));
    let callback = sink.clone();
    let downstream = SinkHandle::new();
    let supervisor = CaptureSupervisor::new(
        SupervisorConfig::default(),
        clock.clone(),
        move || {
            *opened.lock().unwrap() += 1;
            Ok(Box::new(Tap {
                id: TapId::system_default(),
                sink: callback.clone(),
                cleanup,
                fail_start,
            }))
        },
        move || downstream.sink(),
    );
    (supervisor, clock, opens, sink)
}
#[test]
fn retained_native_resources_block_automatic_manual_and_new_session_reopening() {
    for state in [CleanupState::Stopped, CleanupState::Unconfirmed] {
        let (mut supervisor, clock, opens, sink) = setup(state, false);
        supervisor.start().unwrap();
        sink.lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .on_error(TapError::StreamFormatChanged);
        assert_eq!(
            supervisor.poll(TapActivity::default(), &OutputActivity::Unknown),
            PollOutcome::Abandoned
        );
        assert!(!supervisor.request_retry());
        clock.advance(Duration::from_secs(60));
        supervisor.poll(TapActivity::default(), &OutputActivity::Unknown);
        assert_eq!(*opens.lock().unwrap(), 1);
        assert_eq!(supervisor.stop().unwrap_err().cleanup_state(), Some(state));
        assert!(supervisor.start().is_err());
        assert_eq!(*opens.lock().unwrap(), 1);
    }
}
#[test]
fn failed_start_cleanup_blocks_optional_source_retry() {
    let (mut supervisor, clock, opens, _) = setup(CleanupState::Unconfirmed, true);
    assert!(supervisor.start_recovering().is_err());
    clock.advance(Duration::from_secs(60));
    assert_eq!(
        supervisor.poll(TapActivity::default(), &OutputActivity::Unknown),
        PollOutcome::Abandoned
    );
    assert!(!supervisor.request_retry());
    assert_eq!(*opens.lock().unwrap(), 1);
}
#[test]
fn confirmed_release_allows_recovery_even_when_stop_reported_an_error() {
    let (mut supervisor, _, opens, sink) = setup(CleanupState::Released, false);
    supervisor.start().unwrap();
    sink.lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .on_error(TapError::StreamFormatChanged);
    assert_eq!(
        supervisor.poll(TapActivity::default(), &OutputActivity::Unknown),
        PollOutcome::Rebuilt
    );
    assert_eq!(*opens.lock().unwrap(), 2);
}

#[test]
fn repeated_stop_preserves_the_original_cleanup_diagnostic_without_growth() {
    let (mut supervisor, _, opens, _) = setup(CleanupState::Stopped, false);
    supervisor.start().unwrap();
    let original = supervisor.stop().unwrap_err().to_string();
    assert_eq!(original, "capture cleanup Stopped: injected native failure");
    for _ in 0..50 {
        assert_eq!(supervisor.stop().unwrap_err().to_string(), original);
        assert_eq!(supervisor.start().unwrap_err().to_string(), original);
    }
    assert_eq!(*opens.lock().unwrap(), 1);
}

#[test]
fn completed_cleanup_unblocks_a_later_recovery() {
    assert!(exercise_worker_cleanup(false, false, 15).is_ok());
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(256))]
    #[test]
    fn cancellation_and_late_cleanup_keep_one_worker(
        timed_out in proptest::bool::ANY,
        stopped in proptest::bool::ANY,
        blocked_seconds in 1..75u64,
    ) {
        exercise_worker_cleanup(timed_out, stopped, blocked_seconds)?;
    }
}

fn exercise_worker_cleanup(
    timed_out: bool,
    stopped: bool,
    blocked_seconds: u64,
) -> Result<(), proptest::test_runner::TestCaseError> {
    use fotw_audio::supervisor::DeliveryState;
    use fotw_audio::{CaptureTimestamp, FrameFlags};
    use proptest::{prop_assert, prop_assert_eq, prop_assert_ne};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Worker {
        inner: Tap,
        done: Arc<AtomicBool>,
    }

    impl AudioTap for Worker {
        fn id(&self) -> &TapId {
            self.inner.id()
        }
        fn format(&self) -> StreamFormat {
            self.inner.format()
        }
        fn format_is_authoritative(&self) -> bool {
            true
        }
        fn owns_sink_through_cleanup(&self) -> bool {
            true
        }
        fn poll_cleanup(&mut self) -> Option<bool> {
            Some(self.done.load(Ordering::Acquire))
        }
        fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
            self.inner.start(sink)
        }
        fn stop(&mut self) -> Result<(), TapError> {
            if self.done.load(Ordering::Acquire) {
                Ok(())
            } else {
                self.inner.stop()
            }
        }
    }

    let clock = ManualClock::new();
    let done = Arc::new(AtomicBool::new(false));
    let worker_done = done.clone();
    let callback: Callback = Arc::default();
    let worker_callback = callback.clone();
    let sink = SinkHandle::new();
    let downstream = sink.clone();
    let opens = Arc::new(AtomicUsize::new(0));
    let worker_opens = opens.clone();
    let mut supervisor = CaptureSupervisor::new(
        SupervisorConfig::default(),
        clock.clone(),
        move || {
            let attempt = worker_opens.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(Worker {
                inner: Tap {
                    id: TapId::system_default(),
                    sink: worker_callback.clone(),
                    cleanup: CleanupState::Unconfirmed,
                    fail_start: attempt == 0 && timed_out,
                },
                done: worker_done.clone(),
            }))
        },
        move || downstream.sink(),
    );
    prop_assert_eq!(supervisor.start_recovering().is_err(), timed_out);
    let stale = callback.lock().unwrap().take();
    let Some(mut stale) = stale else {
        return Err(proptest::test_runner::TestCaseError::fail(
            "no fixture sink",
        ));
    };
    if !timed_out {
        stale.on_error(TapError::StreamFormatChanged);
        prop_assert_ne!(supervisor.recovery_status().state, DeliveryState::Healthy);
    }
    supervisor.poll(TapActivity::default(), &OutputActivity::Unknown);
    stale.on_frames(&[0.25], CaptureTimestamp::new(0, 0), FrameFlags::empty());
    stale.on_error(TapError::StreamFormatChanged);
    prop_assert_eq!(sink.calls(), 0);
    if stopped {
        prop_assert!(supervisor.stop().is_err());
    }
    clock.advance(Duration::from_secs(blocked_seconds));
    supervisor.poll(TapActivity::default(), &OutputActivity::Unknown);
    prop_assert_eq!(opens.load(Ordering::Relaxed), 1);
    done.store(true, Ordering::Release);
    clock.advance(Duration::from_secs(15));
    let outcome = supervisor.poll(TapActivity::default(), &OutputActivity::Unknown);
    if stopped {
        prop_assert_eq!(outcome, PollOutcome::Stopped);
        prop_assert_eq!(opens.load(Ordering::Relaxed), 1);
        prop_assert!(supervisor.start().is_ok());
    } else {
        prop_assert_eq!(outcome, PollOutcome::Rebuilt);
    }
    prop_assert_eq!(opens.load(Ordering::Relaxed), 2);
    stale.on_frames(&[0.25], CaptureTimestamp::new(0, 0), FrameFlags::empty());
    stale.on_error(TapError::StreamFormatChanged);
    prop_assert_eq!(sink.calls(), 0);
    Ok(())
}
