use fotw_audio::DeviceId;
use fotw_audio::clock::CaptureStop;
use fotw_audio::supervisor::{CaptureSupervisor, SupervisorConfig};
use fotw_audio::testing::ManualClock;
use fotw_audio::{AudioTap, TapError, TapId};
use fotw_audio::{CaptureTimestamp, FrameFlags, FrameSink};
use fotw_audio::{SampleFormat, StreamFormat};
use fotw_pipeline::wal::SessionState;
use std::cell::RefCell;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const RATE: u32 = 16_000;
pub const FORMAT: StreamFormat = StreamFormat::new(RATE, 1, SampleFormat::F32);
pub const RING: usize = 480;
const MS: u64 = 1_000_000;
pub const SAMPLES_PER_MS: usize = RATE as usize / 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopAt {
    BeforeFirst,
    Startup,
    InsideReopen,
    AdmittedDuringReopen,
    BeforeRecovered,
    AfterRecovery,
    AfterPause,
    FutureFirst,
    FutureCommitted,
    DrainDeadline,
    DeadlineAnchor,
    DeadlineMarker,
    MidPublish,
    AtStop,
}

#[derive(Clone, Copy, Debug)]
pub struct Case {
    pub stop_at: StopAt,
    pub first_ms: u64,
    pub bad_first: bool,
    pub bad_next: bool,
    pub silent_next: bool,
    pub bad_replacement: bool,
    pub reject_first: bool,
    pub race_first: bool,
    pub pause_ms: u64,
}
impl Case {
    pub fn at(stop_at: StopAt) -> Self {
        Self {
            stop_at,
            first_ms: 100,
            bad_first: false,
            bad_next: false,
            silent_next: false,
            bad_replacement: false,
            reject_first: false,
            race_first: false,
            pause_ms: 200,
        }
    }
    fn first(self) -> u64 {
        if self.bad_first { 0 } else { self.first_ms }
    }
    fn first_len(self) -> u64 {
        if self.reject_first { 40 } else { 10 }
    }
    fn reopen(self) -> u64 {
        self.first_ms + self.first_len() + 30
    }
    fn replacement(self) -> u64 {
        if self.bad_replacement {
            self.first() + self.first_len() + 10
        } else {
            self.reopen()
        }
    }
    fn stop(self) -> u64 {
        match self.stop_at {
            StopAt::BeforeFirst => 5,
            StopAt::DrainDeadline | StopAt::DeadlineAnchor | StopAt::DeadlineMarker => 30_000,
            StopAt::MidPublish => 30,
            StopAt::AtStop => 10,
            StopAt::Startup => self.first_ms + self.first_len() + 10,
            StopAt::InsideReopen
            | StopAt::AdmittedDuringReopen
            | StopAt::BeforeRecovered
            | StopAt::AfterRecovery => self.reopen() + 10,
            StopAt::AfterPause => self.reopen() + 10 + self.pause_ms,
            StopAt::FutureFirst | StopAt::FutureCommitted => self.first_ms / 2,
        }
    }
    pub fn expected_pcm(self, leg: usize) -> Vec<Option<i16>> {
        let stop = self.stop() as usize;
        let mut expected = vec![None; stop];
        match self.stop_at {
            StopAt::DeadlineAnchor | StopAt::DeadlineMarker => {
                place(&mut expected, 29_000, 10, 24575);
                if self.stop_at == StopAt::DeadlineMarker {
                    place(&mut expected, 0, 10, 8191);
                }
            }
            StopAt::MidPublish if leg == 0 => place(&mut expected, 10, 10, 8191),
            StopAt::AtStop => place(&mut expected, 0, 10, 8191),
            _ => {}
        }
        if !matches!(
            self.stop_at,
            StopAt::BeforeFirst
                | StopAt::FutureFirst
                | StopAt::FutureCommitted
                | StopAt::DrainDeadline
                | StopAt::DeadlineAnchor
                | StopAt::DeadlineMarker
                | StopAt::MidPublish
                | StopAt::AtStop
        ) {
            if !self.reject_first {
                place(&mut expected, self.first(), self.first_len(), 8191);
            }
            place(
                &mut expected,
                self.first() + self.first_len(),
                10,
                if self.silent_next { 0 } else { 16383 },
            );
            if (leg == 0
                && matches!(
                    self.stop_at,
                    StopAt::AdmittedDuringReopen | StopAt::BeforeRecovered
                ))
                || matches!(self.stop_at, StopAt::AfterRecovery | StopAt::AfterPause)
            {
                place(&mut expected, self.replacement(), 10, 24575);
            }
        }
        expected
    }

    pub fn check(self, dir: &Path) -> Result<(), String> {
        let state = SessionState::read(dir).map_err(|e| e.to_string())?;
        for (leg, name) in ["system", "mic"].into_iter().enumerate() {
            let bytes =
                std::fs::read(dir.join(format!("{name}.pcm"))).map_err(|e| e.to_string())?;
            let stop = self.stop() as usize;
            if bytes.len() != stop * SAMPLES_PER_MS * 2 {
                return Err(format!(
                    "{name}: {} bytes, expected {}",
                    bytes.len(),
                    stop * SAMPLES_PER_MS * 2
                ));
            }
            let expected = self.expected_pcm(leg);
            let mut gaps = vec![0u8; stop];
            for gap in &state.manifest.gaps {
                if gap
                    .reason
                    .split_once(':')
                    .is_some_and(|(source, _)| source == name)
                {
                    if gap.end_ms > stop as u64 {
                        return Err(format!(
                            "{name}: gap ends at {} after Stop {stop}",
                            gap.end_ms
                        ));
                    }
                    for count in &mut gaps[gap.start_ms as usize..gap.end_ms as usize] {
                        *count += 1;
                    }
                }
            }
            for (ms, ((pcm, value), gap)) in bytes
                .chunks_exact(SAMPLES_PER_MS * 2)
                .zip(expected)
                .zip(gaps)
                .enumerate()
            {
                if !pcm
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .all(|s| i16::from_le_bytes(s) == value.unwrap_or(0))
                    || gap != u8::from(value.is_none())
                {
                    return Err(format!(
                        "{name} at {ms} ms: PCM {:?}, {gap} gaps, expected {value:?}",
                        pcm.get(..2)
                    ));
                }
            }
        }
        Ok(())
    }
}
fn place(pcm: &mut [Option<i16>], at: u64, len: u64, sample: i16) {
    let stop = pcm.len() as u64;
    pcm[at.min(stop) as usize..(at + len).min(stop) as usize].fill(Some(sample));
}
type Sink = Arc<Mutex<Option<Box<dyn FrameSink>>>>;
struct EndpointTap {
    id: TapId,
    endpoint: DeviceId,
    sink: Sink,
    replacement: Option<(Case, CaptureStop)>,
}
impl AudioTap for EndpointTap {
    fn id(&self) -> &TapId {
        &self.id
    }
    fn format(&self) -> StreamFormat {
        FORMAT
    }
    fn format_is_authoritative(&self) -> bool {
        true
    }
    fn endpoint_id(&self) -> Option<&DeviceId> {
        Some(&self.endpoint)
    }
    fn start(&mut self, mut sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
        sink.on_missing_audio(0);
        if let Some((case, stop)) = &self.replacement {
            if case.stop_at == StopAt::InsideReopen {
                stop.request_at(case.stop() * MS);
            }
            packet(&mut *sink, 0, case.reopen(), 10, 0.75, case.bad_replacement);
            if case.stop_at == StopAt::AdmittedDuringReopen {
                stop.request_at(case.stop() * MS);
            }
        }
        *self
            .sink
            .lock()
            .map_err(|_| TapError::platform("fixture sink lock"))? = Some(sink);
        Ok(FORMAT)
    }
    fn stop(&mut self) -> Result<(), TapError> {
        Ok(())
    }
}
fn packet(sink: &mut dyn FrameSink, position: u64, ms: u64, len: u64, value: f32, bad: bool) {
    let mut flags = if bad {
        FrameFlags::TIMESTAMP_ERROR
    } else {
        FrameFlags::empty()
    };
    if value == 0.0 {
        flags |= FrameFlags::SILENT;
    }
    sink.on_frames(
        &vec![value; len as usize * SAMPLES_PER_MS],
        CaptureTimestamp::new(position * SAMPLES_PER_MS as u64, ms * MS),
        flags,
    );
}
struct PausingSink {
    inner: Box<dyn FrameSink>,
    entered: std::sync::mpsc::SyncSender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}
impl FrameSink for PausingSink {
    fn on_frames(&mut self, pcm: &[f32], stamp: CaptureTimestamp, flags: FrameFlags) {
        if self.entered.send(()).is_ok() && self.resume.recv().is_ok() {
            self.inner.on_frames(pcm, stamp, flags);
        }
    }
    fn on_error(&mut self, error: TapError) {
        self.inner.on_error(error);
    }
}
struct Publisher {
    ready: std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Publisher {
    fn finish(&mut self) {
        let _ = self.release.send(());
        if let Some(worker) = self.worker.take() {
            assert!(worker.join().is_ok(), "capture callback panicked");
        }
    }
}
impl Drop for Publisher {
    fn drop(&mut self) {
        self.finish();
    }
}
pub struct Fixture {
    pub clock: Arc<ManualClock>,
    pub stop: CaptureStop,
    case: Case,
    sinks: [Sink; 2],
    turns: usize,
    publisher: Option<Publisher>,
    drain_started: Option<Instant>,
}
impl Fixture {
    pub fn new(case: Case) -> Self {
        Self {
            clock: ManualClock::new(),
            stop: CaptureStop::default(),
            case,
            sinks: std::array::from_fn(|_| Arc::default()),
            turns: 0,
            publisher: None,
            drain_started: None,
        }
    }
    pub fn supervisor(
        &mut self,
        leg: usize,
        mut sink_factory: impl FnMut() -> Box<dyn FrameSink> + Send + 'static,
    ) -> CaptureSupervisor {
        let pause = if leg == 0 && self.case.stop_at == StopAt::MidPublish {
            let (entered, ready) = std::sync::mpsc::sync_channel(0);
            let (release, resume) = std::sync::mpsc::channel();
            self.publisher = Some(Publisher {
                ready,
                release,
                worker: None,
            });
            Some((entered, resume))
        } else {
            None
        };
        let mut pause = pause;
        let (sink, stop, case) = (self.sinks[leg].clone(), self.stop.clone(), self.case);
        let id = if leg == 0 {
            TapId::system_default()
        } else {
            TapId::mic("default")
        };
        let open_id = id.clone();
        let mut reopening = false;
        let mut supervisor = CaptureSupervisor::new(
            SupervisorConfig {
                id,
                ..SupervisorConfig::default()
            },
            self.clock.clone(),
            move || {
                let replacement =
                    std::mem::replace(&mut reopening, true).then(|| (case, stop.clone()));
                Ok(Box::new(EndpointTap {
                    id: open_id.clone(),
                    endpoint: DeviceId::new("fixture"),
                    sink: sink.clone(),
                    replacement,
                }))
            },
            move || {
                let inner = sink_factory();
                match pause.take() {
                    Some((entered, resume)) => Box::new(PausingSink {
                        inner,
                        entered,
                        resume,
                    }),
                    None => inner,
                }
            },
        );
        supervisor.set_stop(self.stop.clone());
        supervisor
    }
    fn publish(&self, leg: usize) {
        let case = self.case;
        if let Ok(mut slot) = self.sinks[leg].lock()
            && let Some(sink) = slot.as_deref_mut()
        {
            packet(
                sink,
                0,
                case.first_ms,
                case.first_len(),
                0.25,
                case.bad_first
                    && !matches!(case.stop_at, StopAt::FutureFirst | StopAt::FutureCommitted),
            );
            if !matches!(case.stop_at, StopAt::FutureFirst | StopAt::FutureCommitted) {
                packet(
                    sink,
                    case.first_len(),
                    case.first_ms + case.first_len(),
                    10,
                    if case.silent_next { 0.0 } else { 0.5 },
                    case.bad_next,
                );
            }
        }
    }
    fn request(&self) {
        self.stop.request_at(self.case.stop() * MS);
    }
    fn advance_to(&self, target: u64) {
        self.clock.advance(Duration::from_nanos(
            (target * MS).saturating_sub(self.clock.now_ns()),
        ));
    }
    pub fn run<T>(self, pump: impl FnOnce() -> T) -> T {
        SCRIPT.with(|script| script.replace(Some(self)));
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                SCRIPT.with(|script| script.replace(None));
            }
        }
        let _reset = Reset;
        pump()
    }
}
thread_local! { static SCRIPT: RefCell<Option<Fixture>> = const { RefCell::new(None) }; }
pub fn begin() {
    SCRIPT.with_borrow_mut(|script| {
        let Some(f) = script else { return };
        f.turns += 1;
        let case = f.case;
        assert!(f.turns <= 48, "edge fixture stuck: {case:?}");
        if case.stop_at == StopAt::AtStop {
            f.advance_to(case.stop());
            if f.turns == 1 {
                for sink in &f.sinks {
                    if let Ok(mut slot) = sink.lock()
                        && let Some(sink) = slot.as_deref_mut()
                    {
                        packet(sink, 0, 0, 10, 0.25, false);
                        packet(sink, 10, case.stop(), 10, 0.75, false);
                    }
                }
            } else {
                f.request();
            }
            return;
        }
        if case.stop_at == StopAt::MidPublish {
            if f.turns == 1 {
                let mut sink = f.sinks[0].lock().ok().and_then(|mut slot| slot.take());
                if let Some(publisher) = f.publisher.as_mut() {
                    publisher.worker = Some(std::thread::spawn(move || {
                        if let Some(sink) = sink.as_deref_mut() {
                            packet(sink, 0, 10, 10, 0.25, false);
                        }
                    }));
                    assert!(publisher.ready.recv_timeout(Duration::from_secs(1)).is_ok());
                }
                f.request();
            } else if let Some(publisher) = f.publisher.as_mut() {
                publisher.finish();
            }
            return;
        }
        if matches!(
            case.stop_at,
            StopAt::DeadlineAnchor | StopAt::DeadlineMarker
        ) {
            assert!(f.turns <= 4, "deadline still materialized a long gap");
            if f.turns == 1 {
                for sink in &f.sinks {
                    if let Ok(mut slot) = sink.lock()
                        && let Some(sink) = slot.as_deref_mut()
                    {
                        if case.stop_at == StopAt::DeadlineMarker {
                            packet(sink, 0, 0, 10, 0.25, false);
                            sink.on_missing_audio(28_990 * SAMPLES_PER_MS as u64);
                        }
                        packet(sink, 29_000, 29_000, 10, 0.75, false);
                    }
                }
                f.request();
            }
            return;
        }
        if case.stop_at == StopAt::DrainDeadline {
            assert!(f.turns <= 4, "deadline still materialized a long gap");
            if f.turns > 1 {
                return;
            }
            for sink in &f.sinks {
                if let Ok(mut slot) = sink.lock()
                    && let Some(sink) = slot.as_deref_mut()
                {
                    sink.on_missing_audio(u64::from(RATE) * 45);
                }
            }
            f.request();
            return;
        }
        match f.turns {
            1 => {
                let now = if case.stop_at == StopAt::FutureCommitted {
                    case.stop()
                } else {
                    (case.first_ms + case.first_len() + 10).min(case.stop())
                };
                f.advance_to(now);
                if case.stop_at == StopAt::BeforeFirst {
                    f.request();
                } else if !case.race_first {
                    for leg in 0..2 {
                        f.publish(leg);
                    }
                }
                if case.stop_at == StopAt::FutureFirst {
                    f.request();
                }
            }
            2 if case.stop_at == StopAt::FutureCommitted => f.request(),
            3 if case.stop_at == StopAt::Startup => f.request(),
            3 if !matches!(
                case.stop_at,
                StopAt::BeforeFirst
                    | StopAt::FutureFirst
                    | StopAt::FutureCommitted
                    | StopAt::DrainDeadline
                    | StopAt::DeadlineAnchor
                    | StopAt::DeadlineMarker
                    | StopAt::MidPublish
                    | StopAt::AtStop
            ) =>
            {
                f.advance_to(case.reopen());
                for sink in &f.sinks {
                    if let Ok(mut slot) = sink.lock()
                        && let Some(sink) = slot.as_deref_mut()
                    {
                        sink.on_error(TapError::StreamFormatChanged);
                    }
                }
            }
            4 if matches!(case.stop_at, StopAt::AfterRecovery | StopAt::AfterPause) => {
                f.advance_to(case.reopen() + 10);
            }
            10 if matches!(case.stop_at, StopAt::AfterRecovery | StopAt::AfterPause) => {
                f.advance_to(case.stop());
                f.request();
            }
            _ => {}
        }
    });
}
pub fn before_drain(leg: usize) {
    SCRIPT.with_borrow(|s| {
        if let Some(f) = s
            && f.turns == 1
            && f.case.race_first
        {
            f.publish(leg);
        }
    });
}
pub fn after_poll(rebuilt: bool) {
    SCRIPT.with_borrow(|s| {
        if let Some(f) = s
            && rebuilt
            && f.case.stop_at == StopAt::BeforeRecovered
        {
            f.request();
        }
    });
}
pub fn active() -> bool {
    SCRIPT.with_borrow(Option::is_some)
}
pub fn cases() -> impl proptest::strategy::Strategy<Value = Case> {
    use proptest::prelude::*;
    (
        5..110u64,
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        4_000..15_000u64,
    )
        .prop_map(
            |(
                first_ms,
                bad_first,
                bad_next,
                silent_next,
                bad_replacement,
                reject_first,
                race_first,
                pause_ms,
            )| Case {
                stop_at: StopAt::Startup,
                first_ms,
                bad_first,
                bad_next,
                silent_next,
                bad_replacement,
                reject_first,
                race_first,
                pause_ms,
            },
        )
}

impl Case {
    pub fn at_each_stop(self) -> impl Iterator<Item = Self> {
        [
            StopAt::BeforeFirst,
            StopAt::Startup,
            StopAt::InsideReopen,
            StopAt::AdmittedDuringReopen,
            StopAt::BeforeRecovered,
            StopAt::AfterRecovery,
            StopAt::AfterPause,
            StopAt::FutureFirst,
            StopAt::FutureCommitted,
            StopAt::DrainDeadline,
            StopAt::DeadlineAnchor,
            StopAt::DeadlineMarker,
            StopAt::MidPublish,
            StopAt::AtStop,
        ]
        .into_iter()
        .map(move |stop_at| Self {
            stop_at,
            race_first: self.race_first
                && !matches!(
                    stop_at,
                    StopAt::BeforeFirst
                        | StopAt::FutureFirst
                        | StopAt::FutureCommitted
                        | StopAt::DrainDeadline
                        | StopAt::DeadlineAnchor
                        | StopAt::DeadlineMarker
                        | StopAt::MidPublish
                        | StopAt::AtStop
                ),
            ..self
        })
    }
}

pub fn drain_time(now: Instant) -> Instant {
    SCRIPT.with_borrow_mut(|script| {
        let Some(f) = script else { return now };
        if !matches!(
            f.case.stop_at,
            StopAt::DrainDeadline | StopAt::DeadlineAnchor | StopAt::DeadlineMarker
        ) {
            return now;
        }
        if let Some(started) = f.drain_started {
            started + Duration::from_secs(10)
        } else {
            f.drain_started = Some(now);
            now
        }
    })
}

pub fn assert_write(end: u64) {
    SCRIPT.with_borrow(|script| {
        if let Some(f) = script {
            assert!(
                end <= f.case.stop() * SAMPLES_PER_MS as u64,
                "capture wrote {end} samples, beyond Stop in {:?}",
                f.case
            );
        }
    });
}
