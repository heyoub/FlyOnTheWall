use super::*;
use fotw_audio::testing::{FakeTap, ManualClock, MockPlatform};
use fotw_audio::{
    AppInfo, BoxFuture, DeviceInfo, Permission, PermissionState, PlatformCaps, PlatformEvent,
    SampleFormat, TapId,
};
use fotw_pipeline::wal::SessionState;
use std::sync::{Mutex, atomic::AtomicBool, mpsc};
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryCall {
    Stop,
    Open,
    Start,
}

struct Gate {
    entered: oneshot::Sender<()>,
    release: mpsc::Receiver<()>,
}

impl Gate {
    fn hold(self) {
        let _ = self.entered.send(());
        // Dropping the sender also releases the fake during unwinding.
        let _ = self.release.recv();
    }
}

struct FixtureTap {
    tap: FakeTap,
    stop: Option<Gate>,
    start: Option<Gate>,
    initial_system: bool,
    replacement_emitted: Option<Arc<AtomicBool>>,
    _finished: Arc<oneshot::Sender<()>>,
}

const INITIAL: [f32; 8] = [0.25; 8];
const REPLACEMENT: [f32; 8] = [0.75; 8];

impl AudioTap for FixtureTap {
    fn id(&self) -> &TapId {
        self.tap.id()
    }

    fn format(&self) -> StreamFormat {
        self.tap.format()
    }

    fn format_is_authoritative(&self) -> bool {
        self.tap.format_is_authoritative()
    }

    fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
        let format = self.tap.start(sink)?;
        if let Some(gate) = self.start.take() {
            gate.hold();
        }
        if self.initial_system {
            self.tap.emit(&INITIAL);
            self.tap.emit_error(TapError::StreamFormatChanged);
        }
        if let Some(emitted) = &self.replacement_emitted {
            emitted.store(true, Ordering::Release);
            self.tap.emit(&REPLACEMENT);
        }
        Ok(format)
    }

    fn stop(&mut self) -> Result<(), TapError> {
        if let Some(gate) = self.stop.take() {
            gate.hold();
        }
        self.tap.stop()
    }
}

struct FixturePlatform {
    base: MockPlatform,
    call: RecoveryCall,
    gate: Mutex<Option<Gate>>,
    system_opened: AtomicBool,
    replacement_emitted: Arc<AtomicBool>,
    finished: Arc<oneshot::Sender<()>>,
}

impl AudioPlatform for FixturePlatform {
    fn caps(&self) -> PlatformCaps {
        self.base.caps()
    }

    fn permission(&self, permission: Permission) -> PermissionState {
        self.base.permission(permission)
    }

    fn request_permission(&self, permission: Permission) -> BoxFuture<'static, PermissionState> {
        self.base.request_permission(permission)
    }

    fn mics(&self) -> Vec<DeviceInfo> {
        self.base.mics()
    }

    fn capturable_apps(&self) -> Vec<AppInfo> {
        self.base.capturable_apps()
    }

    fn events(&self) -> mpsc::Receiver<PlatformEvent> {
        self.base.events()
    }

    fn open_system(&self, _: SystemScope, _: FormatRequest) -> Result<Box<dyn AudioTap>, TapError> {
        let initial = !self.system_opened.swap(true, Ordering::AcqRel);
        let mut gate = (!initial || self.call == RecoveryCall::Stop)
            .then(|| {
                self.gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            })
            .flatten();
        if !initial
            && self.call == RecoveryCall::Open
            && let Some(gate) = gate.take()
        {
            gate.hold();
        }
        Ok(Box::new(FixtureTap {
            tap: FakeTap::new(
                TapId::system_default(),
                StreamFormat::new(48_000, 2, SampleFormat::F32),
            ),
            stop: if initial { gate.take() } else { None },
            start: gate,
            initial_system: initial,
            replacement_emitted: (!initial).then(|| Arc::clone(&self.replacement_emitted)),
            _finished: Arc::clone(&self.finished),
        }))
    }

    fn open_mic(&self, device: &DeviceId, _: FormatRequest) -> Result<Box<dyn AudioTap>, TapError> {
        Ok(Box::new(FixtureTap {
            tap: FakeTap::new(
                TapId::mic(device.as_str()),
                StreamFormat::new(48_000, 1, SampleFormat::F32),
            ),
            stop: None,
            start: None,
            initial_system: false,
            replacement_emitted: None,
            _finished: Arc::clone(&self.finished),
        }))
    }
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn stop_during_recovery(call: RecoveryCall) -> TestResult {
    let root = tempfile::tempdir()?;
    let sessions = root.path().join("sessions");
    let (began, entered) = oneshot::channel();
    let (release, held) = mpsc::channel();
    let (finished, closed) = oneshot::channel();
    let replacement_emitted = Arc::new(AtomicBool::new(false));
    let platform = Arc::new(FixturePlatform {
        base: MockPlatform::macos_taps(),
        call,
        gate: Mutex::new(Some(Gate {
            entered: began,
            release: held,
        })),
        system_opened: AtomicBool::new(false),
        replacement_emitted: Arc::clone(&replacement_emitted),
        finished: Arc::new(finished),
    });
    let mut control = SessionControl::new();
    control.deadlines.join = Duration::from_secs(1);
    let driver = async {
        let reached = tokio::time::timeout(Duration::from_secs(5), entered).await;
        control.stop.stop();
        reached
    };
    let (outcome, reached) = tokio::join!(
        run_supervised(
            &sessions,
            platform,
            ManualClock::new(),
            Transcription::Disabled,
            Duration::from_secs(60),
            control.clone(),
        ),
        driver
    );
    reached??;
    let id = control
        .ready
        .session_id()
        .ok_or("missing fixture session ID")?;
    let dir = sessions.join(id);
    let at_stop = SessionState::read(&dir)?;
    let pcm = std::fs::read(dir.join("system.pcm"))?;

    // Let native work return only after observing Stop and its on-disk result.
    // The last fake owner closes this channel once the pump and taps let go.
    drop(release);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), closed)
            .await?
            .is_err()
    );
    let after_release = SessionState::read(&dir)?;
    let late_pcm = std::fs::read(dir.join("system.pcm"))?;
    let late_emission = replacement_emitted.load(Ordering::Acquire);
    let late_sample = late_pcm
        .chunks_exact(2)
        .any(|sample| sample == 24_575_i16.to_le_bytes());
    eprintln!(
        "{call:?} at Stop: ended_at_ms={:?}, claim={}, PCM={} B. After release: finalized={}, PCM={} B, replacement emitted={late_emission}, replacement sample archived={late_sample}",
        at_stop.manifest.ended_at_ms,
        at_stop.manifest.claim.is_some(),
        pcm.len(),
        after_release.is_finalized(),
        late_pcm.len(),
    );

    let expected_pcm = 8191_i16.to_le_bytes().repeat(INITIAL.len());
    assert!(
        outcome.is_ok() && at_stop.is_finalized() && pcm == expected_pcm,
        "Stop must succeed and finalize the original PCM while recovery {call:?} is held. Session error: {:?}. Finalized: {}. Original PCM bytes present: {}/{}",
        outcome.err(),
        at_stop.is_finalized(),
        pcm.len(),
        expected_pcm.len(),
    );
    assert_eq!(late_pcm, pcm, "late recovery changed the finalized PCM");
    if call != RecoveryCall::Start {
        assert!(!late_emission, "a replacement started after recording Stop");
    }
    Ok(())
}

#[tokio::test]
async fn recovery_stop_cannot_hold_wal_finalization() -> TestResult {
    stop_during_recovery(RecoveryCall::Stop).await
}

#[tokio::test]
async fn recovery_open_cannot_hold_wal_finalization() -> TestResult {
    stop_during_recovery(RecoveryCall::Open).await
}

#[tokio::test]
async fn recovery_start_cannot_hold_wal_finalization() -> TestResult {
    stop_during_recovery(RecoveryCall::Start).await
}
