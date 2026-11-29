//! Carry model-setup exclusion through the real platform/tap owner lifetimes.
use crate::model_setup::WorkLease;
use fotw_audio::*;
use std::sync::Arc;

pub(crate) fn lease_tap(tap: Box<dyn AudioTap>, lease: Arc<WorkLease>) -> Box<dyn AudioTap> {
    Box::new(LeasedTap {
        worker_owns_sink: tap.owns_sink_through_cleanup(),
        tap: Some(tap),
        lease,
        started: false,
        stop_attempted: false,
        stopped: false,
    })
}
struct LeasedTap {
    tap: Option<Box<dyn AudioTap>>,
    worker_owns_sink: bool,
    lease: Arc<WorkLease>,
    started: bool,
    stop_attempted: bool,
    stopped: bool,
}
impl LeasedTap {
    fn observe(&mut self, result: &Result<(), TapError>) {
        self.stopped |= result.is_ok()
            || result
                .as_ref()
                .err()
                .and_then(TapError::cleanup_state)
                .is_some_and(|s| s.capture_stopped());
    }
}
impl AudioTap for LeasedTap {
    fn id(&self) -> &TapId {
        self.tap.as_ref().unwrap().id()
    }
    fn format(&self) -> StreamFormat {
        self.tap.as_ref().unwrap().format()
    }
    fn format_is_authoritative(&self) -> bool {
        self.tap.as_ref().unwrap().format_is_authoritative()
    }
    fn endpoint_id(&self) -> Option<&DeviceId> {
        self.tap.as_ref()?.endpoint_id()
    }
    fn resolve_default_endpoint(&self) -> Result<Option<DeviceId>, TapError> {
        self.tap
            .as_ref()
            .map_or(Ok(None), |tap| tap.resolve_default_endpoint())
    }
    fn poll_cleanup(&mut self) -> Option<bool> {
        let done = self.tap.as_mut()?.poll_cleanup();
        self.stopped |= done == Some(true);
        done
    }
    fn owns_sink_through_cleanup(&self) -> bool {
        self.worker_owns_sink
    }
    fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
        let sink = if self.worker_owns_sink {
            Box::new(LeasedSink {
                sink,
                _lease: self.lease.clone(),
            })
        } else {
            sink
        };
        self.started = true;
        self.stopped = false;
        self.stop_attempted = false;
        let result = self.tap.as_mut().unwrap().start(sink);
        if let Err(error) = &result {
            self.stopped = error.cleanup_state().is_some_and(|s| s.capture_stopped());
        }
        result
    }
    fn stop(&mut self) -> Result<(), TapError> {
        self.stop_attempted = true;
        let result = self.tap.as_mut().unwrap().stop();
        self.observe(&result);
        result
    }
    fn request_stop(&mut self) -> Result<(), TapError> {
        self.stop_attempted = true;
        let result = self.tap.as_mut().unwrap().request_stop();
        self.observe(&result);
        result
    }
    fn stop_observed(&mut self, stopped: &mut dyn FnMut()) -> Result<(), TapError> {
        self.stop_attempted = true;
        let mut positive = false;
        let result = self.tap.as_mut().unwrap().stop_observed(&mut || {
            positive = true;
            stopped();
        });
        self.stopped |= positive;
        self.observe(&result);
        result
    }
}
struct UnconfirmedCapture {
    lease: Arc<WorkLease>,
    possible: bool,
}
impl Drop for UnconfirmedCapture {
    fn drop(&mut self) {
        if self.possible {
            WorkLease::quarantine(self.lease.clone());
        }
    }
}
impl Drop for LeasedTap {
    fn drop(&mut self) {
        // Keep the fallback guard alive across both Stop and native destruction,
        // including unwinding. A panic cannot serve as positive Stop evidence.
        let mut capture = UnconfirmedCapture {
            lease: self.lease.clone(),
            possible: self.started && !self.stopped && !self.worker_owns_sink,
        };
        if self.started && !self.stop_attempted {
            let _ = self.stop();
        }
        capture.possible &= !self.stopped;
        drop(self.tap.take());
    }
}

// The native worker owns this guard through stream and apartment destruction.
struct LeasedSink {
    sink: Box<dyn FrameSink>,
    _lease: Arc<WorkLease>,
}
impl FrameSink for LeasedSink {
    fn is_cancelled(&self) -> bool {
        self.sink.is_cancelled()
    }

    fn on_frames(&mut self, pcm: &[f32], ts: CaptureTimestamp, flags: FrameFlags) {
        self.sink.on_frames(pcm, ts, flags);
    }
    fn on_silence_gap(&mut self, samples: u64) -> bool {
        self.sink.on_silence_gap(samples)
    }
    fn accepts_missing_audio(&self) -> bool {
        self.sink.accepts_missing_audio()
    }
    fn on_missing_audio(&mut self, samples: u64) {
        self.sink.on_missing_audio(samples);
    }
    fn on_error(&mut self, error: TapError) {
        self.sink.on_error(error);
    }
}

struct LeasedWatch {
    _watch: Box<dyn DeviceWatch>,
    _lease: Arc<WorkLease>,
}
impl DeviceWatch for LeasedWatch {}
struct LeasedPlatform {
    inner: Arc<dyn AudioPlatform>,
    lease: Arc<WorkLease>,
}
impl LeasedPlatform {
    fn keep_watch(&self, watch: Box<dyn DeviceWatch>) -> Box<dyn DeviceWatch> {
        Box::new(LeasedWatch {
            _watch: watch,
            _lease: self.lease.clone(),
        })
    }
}
pub(crate) fn lease_platform(
    inner: Arc<dyn AudioPlatform>,
    lease: Arc<WorkLease>,
) -> Arc<dyn AudioPlatform> {
    Arc::new(LeasedPlatform { inner, lease })
}
impl AudioPlatform for LeasedPlatform {
    fn caps(&self) -> PlatformCaps {
        self.inner.caps()
    }
    fn permission(&self, p: Permission) -> PermissionState {
        self.inner.permission(p)
    }
    fn request_permission(&self, p: Permission) -> BoxFuture<'static, PermissionState> {
        self.inner.request_permission(p)
    }
    fn mics(&self) -> Vec<DeviceInfo> {
        self.inner.mics()
    }
    fn capturable_apps(&self) -> Vec<AppInfo> {
        self.inner.capturable_apps()
    }
    fn open_mic(&self, id: &DeviceId, hint: FormatRequest) -> Result<Box<dyn AudioTap>, TapError> {
        self.inner
            .open_mic(id, hint)
            .map(|tap| lease_tap(tap, self.lease.clone()))
    }
    fn open_system(
        &self,
        scope: SystemScope,
        hint: FormatRequest,
    ) -> Result<Box<dyn AudioTap>, TapError> {
        self.inner
            .open_system(scope, hint)
            .map(|tap| lease_tap(tap, self.lease.clone()))
    }
    fn events(&self) -> std::sync::mpsc::Receiver<PlatformEvent> {
        self.inner.events()
    }
    fn watch_devices(
        &self,
        signal: Arc<DeviceChangeSignal>,
    ) -> Result<Box<dyn DeviceWatch>, TapError> {
        self.inner
            .watch_devices(signal)
            .map(|watch| self.keep_watch(watch))
    }
    fn watch_devices_for(
        &self,
        tap: &TapId,
        signal: Arc<DeviceChangeSignal>,
    ) -> Result<Box<dyn DeviceWatch>, TapError> {
        self.inner
            .watch_devices_for(tap, signal)
            .map(|watch| self.keep_watch(watch))
    }
    fn output_activity(&self) -> OutputActivity {
        self.inner.output_activity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn an_output_change_through_the_lease_only_reaches_the_system_watcher()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Mutex;

        #[derive(Default)]
        struct Routes(Mutex<Vec<Arc<DeviceChangeSignal>>>);
        impl AudioPlatform for Routes {
            fn caps(&self) -> PlatformCaps {
                PlatformCaps::default()
            }
            fn permission(&self, _: Permission) -> PermissionState {
                PermissionState::NotApplicable
            }
            fn request_permission(
                &self,
                permission: Permission,
            ) -> BoxFuture<'static, PermissionState> {
                let state = self.permission(permission);
                Box::pin(async move { state })
            }
            fn mics(&self) -> Vec<DeviceInfo> {
                Vec::new()
            }
            fn capturable_apps(&self) -> Vec<AppInfo> {
                Vec::new()
            }
            fn open_mic(
                &self,
                _: &DeviceId,
                _: FormatRequest,
            ) -> Result<Box<dyn AudioTap>, TapError> {
                Err(TapError::unsupported("fixture only watches routes"))
            }
            fn open_system(
                &self,
                _: SystemScope,
                _: FormatRequest,
            ) -> Result<Box<dyn AudioTap>, TapError> {
                Err(TapError::unsupported("fixture only watches routes"))
            }
            fn events(&self) -> mpsc::Receiver<PlatformEvent> {
                mpsc::channel().1
            }
            fn watch_devices(
                &self,
                signal: Arc<DeviceChangeSignal>,
            ) -> Result<Box<dyn DeviceWatch>, TapError> {
                self.0
                    .lock()
                    .map_err(|_| TapError::platform("fixture watcher lock poisoned"))?
                    .push(signal);
                Ok(Box::new(()))
            }
            fn watch_devices_for(
                &self,
                tap: &TapId,
                signal: Arc<DeviceChangeSignal>,
            ) -> Result<Box<dyn DeviceWatch>, TapError> {
                if tap.is_system() {
                    return self.watch_devices(signal);
                }
                Ok(Box::new(()))
            }
        }

        let root = tempfile::tempdir()?;
        let lease = Arc::new(WorkLease::capture(&root.path().join("sessions"))?);
        let routes = Arc::new(Routes::default());
        let platform = lease_platform(routes.clone(), lease);
        let mic = DeviceChangeSignal::new();
        let system = DeviceChangeSignal::new();
        let _mic_watch = platform.watch_devices_for(&TapId::mic("default"), mic.clone())?;
        let _system_watch = platform.watch_devices_for(&TapId::system_default(), system.clone())?;
        for listener in routes
            .0
            .lock()
            .map_err(|_| "fixture watcher lock poisoned")?
            .iter()
        {
            listener.raise(DeviceChangeKind::DefaultOutput);
        }
        assert!(system.take().contains(DeviceChangeKind::DefaultOutput));
        assert!(mic.take().is_empty());
        Ok(())
    }

    struct Sink;
    impl FrameSink for Sink {
        fn on_frames(&mut self, _: &[f32], _: CaptureTimestamp, _: FrameFlags) {}
        fn on_error(&mut self, _: TapError) {}
    }
    struct Tap {
        id: TapId,
        unknown: bool,
        drop_gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    }
    impl AudioTap for Tap {
        fn id(&self) -> &TapId {
            &self.id
        }
        fn format(&self) -> StreamFormat {
            StreamFormat::new(16000, 1, SampleFormat::F32)
        }
        fn format_is_authoritative(&self) -> bool {
            true
        }
        fn start(&mut self, _: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
            Ok(self.format())
        }
        fn stop(&mut self) -> Result<(), TapError> {
            if self.unknown {
                Err(TapError::Cleanup {
                    state: CleanupState::Unconfirmed,
                    message: "injected fixture".into(),
                })
            } else {
                Ok(())
            }
        }
    }
    impl Drop for Tap {
        fn drop(&mut self) {
            if let Some((began, release)) = self.drop_gate.take() {
                began.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(3)).unwrap();
            }
        }
    }
    #[test]
    fn positive_stop_does_not_release_exclusion_before_native_destructor_returns() {
        let root = tempfile::tempdir().unwrap();
        let lease = Arc::new(WorkLease::capture(&root.path().join("sessions")).unwrap());
        let (began, entered) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let mut tap = lease_tap(
            Box::new(Tap {
                id: TapId::system_default(),
                unknown: false,
                drop_gate: Some((began, gate)),
            }),
            lease.clone(),
        );
        drop(lease);
        tap.start(Box::new(Sink)).unwrap();
        let worker = std::thread::spawn(move || {
            tap.stop().unwrap();
            drop(tap);
        });
        entered.recv_timeout(Duration::from_secs(3)).unwrap();
        let file = OpenOptionsForTest::exclusive(root.path());
        let blocked = file.is_err();
        drop(file);
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(blocked);
        assert!(OpenOptionsForTest::exclusive(root.path()).is_ok());
    }
    struct OpenOptionsForTest;
    impl OpenOptionsForTest {
        fn exclusive(root: &std::path::Path) -> std::io::Result<std::fs::File> {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(root.join("model-work.lock"))?;
            file.try_lock().map_err(std::io::Error::from)?;
            Ok(file)
        }
    }
    #[test]
    fn review3_timed_out_start_releases_lease_after_worker_exit()
    -> Result<(), Box<dyn std::error::Error>> {
        struct WorkerTap {
            inner: Tap,
            gate: Option<mpsc::Receiver<()>>,
            worker: std::sync::Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>>,
        }
        impl AudioTap for WorkerTap {
            fn id(&self) -> &TapId {
                self.inner.id()
            }
            fn format(&self) -> StreamFormat {
                self.inner.format()
            }
            fn format_is_authoritative(&self) -> bool {
                false
            }
            fn owns_sink_through_cleanup(&self) -> bool {
                true
            }
            fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
                let gate = self
                    .gate
                    .take()
                    .ok_or_else(|| TapError::platform("missing worker gate"))?;
                let worker = std::thread::spawn(move || {
                    let _ = gate.recv();
                    drop(sink);
                });
                *self
                    .worker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(worker);
                Err(TapError::platform("injected startup timeout"))
            }
            fn stop(&mut self) -> Result<(), TapError> {
                self.inner.stop()
            }
        }
        let root = tempfile::tempdir()?;
        let lease = Arc::new(WorkLease::capture(&root.path().join("sessions"))?);
        let (release, gate) = mpsc::channel();
        let worker = Arc::new(std::sync::Mutex::new(None));
        let mut tap = lease_tap(
            Box::new(WorkerTap {
                inner: Tap {
                    id: TapId::system_default(),
                    unknown: true,
                    drop_gate: None,
                },
                gate: Some(gate),
                worker: worker.clone(),
            }),
            lease,
        );
        assert!(tap.start(Box::new(Sink)).is_err());
        drop(tap);
        let blocked = OpenOptionsForTest::exclusive(root.path()).is_err();
        release.send(())?;
        worker
            .lock()
            .map_err(|_| "fixture lock poisoned")?
            .take()
            .ok_or("missing worker")?
            .join()
            .map_err(|_| "fixture worker panicked")?;
        assert!(blocked);
        assert!(OpenOptionsForTest::exclusive(root.path()).is_ok());
        Ok(())
    }

    #[test]
    fn unconfirmed_stop_cannot_admit_model_setup_after_the_tap_is_dropped() {
        let root = tempfile::tempdir().unwrap();
        let lease = Arc::new(WorkLease::capture(&root.path().join("sessions")).unwrap());
        let mut tap = lease_tap(
            Box::new(Tap {
                id: TapId::system_default(),
                unknown: true,
                drop_gate: None,
            }),
            lease.clone(),
        );
        drop(lease);
        tap.start(Box::new(Sink)).unwrap();
        assert!(tap.stop().is_err());
        drop(tap);
        assert!(OpenOptionsForTest::exclusive(root.path()).is_err());
    }
    #[test]
    fn repeated_unconfirmed_cleanup_retains_one_guard_for_the_same_library() {
        let root = tempfile::tempdir().unwrap();
        let owner = Arc::new(WorkLease::capture(&root.path().join("sessions")).unwrap());
        for _ in 0..32 {
            let mut tap = lease_tap(
                Box::new(Tap {
                    id: TapId::system_default(),
                    unknown: true,
                    drop_gate: None,
                }),
                owner.clone(),
            );
            tap.start(Box::new(Sink)).unwrap();
            assert!(tap.stop().is_err());
            drop(tap);
        }
        assert_eq!(
            Arc::strong_count(&owner),
            2,
            "quarantine multiplied retained owners per failed Stop"
        );
        assert!(OpenOptionsForTest::exclusive(root.path()).is_err());
    }
    #[test]
    fn native_stop_or_destructor_panics_do_not_release_unknown_capture_admission() {
        struct PanickingTap {
            id: TapId,
            stop_panic: bool,
        }
        impl AudioTap for PanickingTap {
            fn id(&self) -> &TapId {
                &self.id
            }
            fn format(&self) -> StreamFormat {
                StreamFormat::new(16000, 1, SampleFormat::F32)
            }
            fn format_is_authoritative(&self) -> bool {
                true
            }
            fn start(&mut self, _: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
                Ok(self.format())
            }
            fn stop(&mut self) -> Result<(), TapError> {
                if self.stop_panic {
                    panic!("injected Stop panic")
                };
                Err(TapError::Cleanup {
                    state: CleanupState::Unconfirmed,
                    message: "fixture".into(),
                })
            }
        }
        impl Drop for PanickingTap {
            fn drop(&mut self) {
                if !self.stop_panic {
                    panic!("injected destructor panic")
                }
            }
        }
        for stop_panic in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let lease = Arc::new(WorkLease::capture(&root.path().join("sessions")).unwrap());
            let mut tap = lease_tap(
                Box::new(PanickingTap {
                    id: TapId::system_default(),
                    stop_panic,
                }),
                lease,
            );
            tap.start(Box::new(Sink)).unwrap();
            if !stop_panic {
                assert!(tap.stop().is_err());
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(tap)));
            assert!(result.is_err());
            assert!(
                OpenOptionsForTest::exclusive(root.path()).is_err(),
                "native unwind discarded unknown capture ownership"
            );
        }
    }
}
