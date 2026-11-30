//! `fotw record` — capture system audio to a crash-safe session on disk.
//!
//! This is the first end-to-end path in the project, and it is wired the way
//! the architecture requires rather than the way that would be easiest:
//!
//! ```text
//!   Core Audio IOProc  ->  lock-free ring  ->  pump thread  ->  WAL on disk
//!   (real-time thread)     (no alloc)          (normal prio)    (fsync'd)
//! ```
//!
//! The audio callback **never** touches the filesystem. Writing to disk from a
//! real-time thread is exactly the CAP-04 violation the allocator detector
//! exists to catch: a single blocking `write` on that thread produces a
//! dropout, and dropouts in a meeting recorder are silent data loss.
//!
//! # Surviving a tap that dies mid-meeting (CAP-05, CAP-06)
//!
//! A [`CaptureSupervisor`] watches each leg and rebuilds it when it stalls or
//! when the hardware moves. Three things about the wiring are load-bearing:
//!
//! **The supervisor is polled from the pump thread, not from a thread of its
//! own.** A rebuild produces a gap, and the silence that fills that gap has to
//! land in the PCM file *between* the samples either side of it. Only the
//! thread that owns the WAL can guarantee that ordering; a rebuild driven from
//! anywhere else races the pump and lands the padding in the wrong place.
//! Native operations still run synchronously and can delay the other leg;
//! bounded recovery workers remain required.
//!
//! **Each tap generation has its own ring.** A new tap can deliver during
//! start(), before the pump handles its recovery event. Separate rings keep
//! that PCM after the old tail and gap. The pump then converts the new native
//! format into the track's unchanged archive format.
//!
//! **An unwritten gap is padded with real silence, in that leg's own shape.**
//! The manifest's gap list records that those samples are synthetic, but the
//! samples themselves have to exist, or the byte offset of everything after
//! the gap no longer equals its session time and every later timestamp is
//! wrong. A second of a mono mic is half as many samples as a second of the
//! stereo system tap, so the two legs are padded from their own formats and
//! never from one session-wide count (#82).

use fotw_pipeline::resample::CaptureArchive;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fotw_audio::clock::{CaptureStop, Clock, HostClock};
use fotw_audio::supervisor::{
    CaptureGap, CaptureSupervisor, GapKind, HealthEvent, SupervisorConfig,
};
use fotw_audio::watchdog::{ActivityCounters, OutputActivity, TapActivity};
use fotw_audio::{
    AudioPlatform, CaptureTimestamp, DeviceId, FormatRequest, FrameFlags, FrameSink, PlatformProbe,
    StreamFormat, SystemScope, TapError, TapId, platform,
};
use fotw_pipeline::ring::{AudioRing, CaptureAnchor, RingConsumer, RingProducer};
use fotw_pipeline::wal::{CAPTURE_DRAIN_DEADLINE, SessionFormats, SessionWal, TrackFormat};

/// Ring capacity. Ten seconds is generous — the pump drains every 100 ms —
/// but the cost is 1.3 MB and the benefit is surviving a stalled disk.
const RING_SECONDS: usize = 10;

/// How often the supervisor is asked to look at the tap.
///
/// Fast enough that the debounce window and the gap boundaries are accurate to
/// a fraction of a second, slow enough that a healthy meeting spends no
/// measurable time on it.
const SUPERVISE_INTERVAL: Duration = Duration::from_millis(100);

/// Silence is written in blocks of this many samples so a long gap does not
/// need a single allocation proportional to its length.
const PAD_CHUNK_SAMPLES: usize = 48_000;

/// Allocate a separate bounded ring for each tap attempt. The pump retains
/// the old consumer through its final drain and gap padding, then switches to
/// the replacement consumer. No lock or allocation occurs on the audio thread.
#[derive(Clone)]
struct ProducerSlot(fotw_pipeline::ring::GenerationRing);

impl ProducerSlot {
    fn holding(producer: RingProducer) -> Self {
        Self(fotw_pipeline::ring::GenerationRing::new(producer))
    }
    fn take(&self) -> Option<RingProducer> {
        Some(self.0.producer())
    }
    fn replacement(&self) -> Result<RingConsumer, String> {
        self.0
            .take_replacement()
            .ok_or_else(|| "missing replacement capture generation".into())
    }

    /// A sink drawing on this slot.
    fn sink(&self, counters: Arc<ActivityCounters>, channels: u16) -> Box<dyn FrameSink> {
        Box::new(RingSink {
            producer: self.take(),
            counters,
            channels: channels.max(1),
        })
    }
}

/// A sink that copies into the ring and does nothing else.
struct RingSink {
    /// This attempt owns its ring; no producer is reused across generations.
    producer: Option<RingProducer>,
    counters: Arc<ActivityCounters>,
    channels: u16,
}

impl FrameSink for RingSink {
    fn accepts_missing_audio(&self) -> bool {
        true
    }

    fn on_missing_audio(&mut self, samples: u64) {
        if let Some(producer) = self.producer.as_mut() {
            producer.push_missing_audio(samples);
        }
    }

    fn on_frames(&mut self, pcm: &[f32], ts: CaptureTimestamp, flags: FrameFlags) {
        // Three relaxed atomic adds. This is the whole of the watchdog's
        // real-time footprint.
        self.counters.record(
            pcm.len() as u64 / u64::from(self.channels),
            flags.contains(FrameFlags::SILENT),
        );
        // Drop/count a whole callback on overrun; partial samples could split
        // an interleaved frame. Never retry on the audio thread.
        if let Some(producer) = self.producer.as_mut() {
            let _ = producer.push_capture_block(pcm, ts.device_frames, ts.host_ns, flags.bits());
        }
    }

    fn on_silence_gap(&mut self, samples: u64) -> bool {
        if let Some(producer) = self.producer.as_mut() {
            producer.push_silence_gap(samples);
        }
        true
    }

    fn on_error(&mut self, _e: TapError) {}
}

fn archive_converter(format: StreamFormat, archive: TrackFormat) -> Result<CaptureArchive, String> {
    CaptureArchive::new(
        format.sample_rate_hz,
        format.channels,
        archive.sample_rate_hz,
        archive.channels,
    )
    .map_err(|e| format!("archive converter: {e}"))
}

/// One supervised capture leg and everything the pump needs to service it.
struct Leg {
    slot: ProducerSlot,
    converter: CaptureArchive,
    retired_drops: u64,
    startup_padded_until: Option<u64>,
    boundary_samples: u64,
    recovery: Option<(StreamFormat, Vec<CaptureGap>)>,
    awaiting_packet: Option<CaptureGap>,
    recovery_padding: u64,
    label: &'static str,
    supervisor: CaptureSupervisor,
    counters: Arc<ActivityCounters>,
    consumer: RingConsumer,
    /// The shape **this leg's** PCM is being written in, which is fixed for
    /// the session and is not necessarily the other leg's — a mono mic
    /// alongside a stereo system tap is the ordinary case. Padding a gap from
    /// the wrong one fills it with the wrong amount of silence (#82).
    wal_format: TrackFormat,
}

/// Where a leg's samples go in the WAL.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Channel {
    System,
    Mic,
}

impl Channel {
    fn source(self) -> fotw_pipeline::replay::ReplaySource {
        match self {
            Self::System => fotw_pipeline::replay::ReplaySource::System,
            Self::Mic => fotw_pipeline::replay::ReplaySource::Mic,
        }
    }

    fn write(self, wal: &mut SessionWal, pcm: &[f32]) -> std::io::Result<()> {
        match self {
            Self::System => wal.write_system(pcm)?,
            Self::Mic => wal.write_mic(pcm)?,
        }
        #[cfg(test)]
        recording_edges::assert_write(wal.track_samples(self.source()));
        Ok(())
    }
}

/// Record system audio for `seconds` into a session under `root`.
pub fn record(root: PathBuf, seconds: u64, system_scope: SystemScope) -> Result<PathBuf, String> {
    std::fs::create_dir_all(&root)
        .map_err(|e| format!("could not create recording directory: {e}"))?;
    let plat = Arc::new(platform::host());
    let clock: Arc<dyn Clock> = Arc::new(HostClock);
    let stop = CaptureStop::default();
    let endpoint_epoch = plat
        .caps()
        .endpoint_bound_system_mix
        .then(|| fotw_pipeline::wal::CaptureEpoch::sample(|| clock.now_ns()));
    let capacity = 48_000 * 2 * RING_SECONDS;

    // Every allocation happens here, on this thread, before anything
    // real-time is running.
    let (sys_producer, sys_consumer) = AudioRing::with_capacity_frames(capacity);
    let sys_slot = ProducerSlot::holding(sys_producer);
    let sys_counters = Arc::new(ActivityCounters::new());

    let mut system = {
        let plat = Arc::clone(&plat);
        let slot = sys_slot.clone();
        let counters = Arc::clone(&sys_counters);
        // Channels are not known until start() reports the authoritative
        // format, and the sink needs them to count frames. Stereo is the
        // documented macOS tap shape and is only ever used for the counter's
        // frame total, which nothing branches on.
        let caps = plat.caps();
        CaptureSupervisor::new(
            SupervisorConfig::system_mix(&caps),
            Arc::clone(&clock),
            move || plat.open_system(system_scope.clone(), FormatRequest::any()),
            move || slot.sink(Arc::clone(&counters), 2),
        )
        .with_endpoint_binding(&caps)
    };
    // The listeners for CAP-06. The guard must outlive the recording: dropping
    // it unregisters them with no diagnostic anywhere.
    let _system_watch = match system.watch_devices(&*plat) {
        Ok(guard) => Some(guard),
        Err(e) => {
            eprintln!("  ! device-change notifications unavailable: {e}");
            eprintln!("    (the stall watchdog is still active)");
            None
        }
    };
    system.set_stop(stop.clone());
    let sys_format = system
        .start()
        .map_err(|e| format!("could not start the system tap: {e}"))?;

    // The mic leg: a separate device, a separate IOProc and a separate ring.
    // Never fused into one aggregate — see fotw_audio::platform::macos::mic.
    let (mic_producer, mut mic_consumer) = AudioRing::with_capacity_frames(capacity);
    let mic_slot = ProducerSlot::holding(mic_producer);
    let mic_counters = Arc::new(ActivityCounters::new());
    let mut mic = {
        let plat = Arc::clone(&plat);
        let slot = mic_slot.clone();
        let counters = Arc::clone(&mic_counters);
        CaptureSupervisor::new(
            SupervisorConfig {
                id: TapId::mic("default"),
                ..SupervisorConfig::default()
            },
            Arc::clone(&clock),
            move || plat.open_mic(&DeviceId::new("default"), FormatRequest::any()),
            move || slot.sink(Arc::clone(&counters), 1),
        )
    };
    let _mic_watch = mic
        .watch_devices(&*plat)
        .inspect_err(|error| {
            eprintln!("  ! [mic] device-change notifications unavailable: {error}")
        })
        .ok();
    mic.set_stop(stop.clone());
    let mic_format = mic
        .start_recovering()
        .map_err(|e| eprintln!("  ! mic unavailable; recovery scheduled: {e}"))
        .ok();
    if mic_format.is_none() {
        mic_consumer = mic_slot.0.discard_initial_attempt();
    }
    let discarded_mic_activity = if mic_format.is_none() {
        mic_counters.snapshot()
    } else {
        TapActivity::default()
    };
    // Reserve an archive format even when the device's native format is unknown.
    let mic_archive =
        mic_format.unwrap_or(StreamFormat::new(16_000, 1, fotw_audio::SampleFormat::F32));

    println!("  system   : {sys_format}");
    match mic_format {
        Some(f) => println!("  mic      : {f}"),
        None => println!("  mic      : (unavailable; retrying)"),
    }
    println!("  session  : {}", root.display());

    // The session epoch on the same clock every tap stamps from, so a gap's
    // host-clock bounds convert to session-relative milliseconds by
    // subtraction. `SessionWal` does not record one itself.
    let session_epoch_ns = endpoint_epoch.map_or_else(|| clock.now_ns(), |epoch| epoch.host_ns);
    // A format per leg: the mic is its own device and usually mono where the
    // system tap is stereo, and one count applied to both is #80 — the
    // encoder reads the mono mic WAL as stereo and archives it at half its
    // real length.
    let wal = SessionWal::create_with_epoch(
        &root,
        TrackFormat::new(sys_format.sample_rate_hz, sys_format.channels),
        Some(TrackFormat::new(
            mic_archive.sample_rate_hz,
            mic_archive.channels,
        )),
        endpoint_epoch,
    )
    .map_err(|e| format!("could not create the session: {e}"))?;
    let dir = wal.dir().to_path_buf();
    let formats = wal_formats(&wal);

    let pump_stop = stop.clone();
    let pump_plat = Arc::clone(&plat);

    let mut legs = vec![(
        Channel::System,
        Leg {
            slot: sys_slot,
            converter: archive_converter(sys_format, formats.system)?,
            retired_drops: 0,
            startup_padded_until: None,
            boundary_samples: 0,
            recovery: None,
            awaiting_packet: None,
            recovery_padding: 0,
            label: "system",
            supervisor: system,
            counters: Arc::clone(&sys_counters),
            consumer: sys_consumer,
            wal_format: formats.system,
        },
    )];
    legs.push((
        Channel::Mic,
        Leg {
            slot: mic_slot,
            converter: archive_converter(mic_archive, formats.mic)?,
            retired_drops: 0,
            startup_padded_until: mic_format.is_none().then_some(session_epoch_ns),
            boundary_samples: 0,
            recovery: None,
            awaiting_packet: None,
            recovery_padding: 0,
            label: "mic",
            supervisor: mic,
            counters: Arc::clone(&mic_counters),
            consumer: mic_consumer,
            wal_format: formats.mic,
        },
    ));

    // The pump: normal priority, does the I/O, drains on a 100 ms cadence, and
    // owns the supervisors so a rebuild's padding lands in the right place in
    // the stream. One pump drains BOTH rings; a thread per leg would double
    // the wakeups and buy nothing, since the writes go to one session anyway.
    let pump = std::thread::spawn(move || {
        pump_recording(wal, legs, &*pump_plat, session_epoch_ns, &pump_stop)
    });

    let began = Instant::now();
    let target = Duration::from_secs(seconds);
    while began.elapsed() < target {
        std::thread::sleep(Duration::from_millis(100));
    }

    // Ask the pump to stop, then let it drain what is still buffered. The
    // supervisors live on that thread now, so it stops the taps itself.
    stop.request(&*clock);
    let legs = pump
        .join()
        .map_err(|_| "pump thread panicked".to_string())??;

    let mut system_total = 0u64;
    let mut system_silent = 0u64;
    for (channel, mut leg, written) in legs {
        let _ = leg.supervisor.stop();
        let mut activity = leg.counters.snapshot();
        if channel == Channel::Mic {
            activity.buffers = activity
                .buffers
                .saturating_sub(discarded_mic_activity.buffers);
            activity.silent_buffers = activity
                .silent_buffers
                .saturating_sub(discarded_mic_activity.silent_buffers);
        }
        let secs = written as f64
            / f64::from(leg.wal_format.sample_rate_hz)
            / f64::from(leg.wal_format.channels.max(1));
        println!(
            "\n  {:<9}: {written} samples ({secs:.2}s), {} buffers ({} silent), {} rebuild(s)",
            leg.label,
            activity.buffers,
            activity.silent_buffers,
            leg.supervisor.rebuilds()
        );
        if channel == Channel::System {
            system_total = activity.buffers;
            system_silent = activity.silent_buffers;
        }
    }

    if system_total == 0 && cfg!(windows) {
        return Err("loopback capture delivered no buffers from the default output".into());
    }
    if system_total == 0 {
        return Err("the IOProc never fired — the tap was not registered".into());
    }
    if system_silent == system_total && cfg!(windows) {
        return Err(format!(
            "every one of {system_total} buffers was digitally silent.\n  \
             Nothing was playing on the default output; Windows needs no \
             permission for system audio."
        ));
    }
    if system_silent == system_total {
        return Err(format!(
            "every one of {system_total} buffers was digitally silent.\n  \
             Either nothing was playing, or the system-audio permission was \
             denied — a denial delivers silence, not an error.\n  \
             Grant it under System Settings > Privacy & Security > Screen & \
             System Audio Recording, then:\n    \
             tccutil reset AudioCapture com.flyonthewall.fotw"
        ));
    }
    Ok(dir)
}

/// Drain and finalize the CLI's recording, including after recoverable driver
/// corruption. Kept separate from native device setup for deterministic WAL tests.
fn pump_recording(
    mut wal: SessionWal,
    mut legs: Vec<(Channel, Leg)>,
    plat: &(impl AudioPlatform + ?Sized),
    session_epoch_ns: u64,
    stop: &CaptureStop,
) -> Result<Vec<(Channel, Leg, u64)>, String> {
    let mut scratch = vec![0.0f32; 48_000];
    let mut written = vec![0u64; legs.len()];
    let mut last_supervise = Instant::now();
    let mut drain_by = None;
    let mut stop_ns = None;
    for (_, leg) in &mut legs {
        leg.supervisor.set_stop(stop.clone());
    }

    loop {
        // Stop capture the moment the caller asks, then keep draining what
        // is already in the rings. Supervising a tap the user deliberately
        // ended would read its silence as a fault and rebuild it.
        #[cfg(test)]
        recording_edges::begin();
        let live_now = legs
            .iter()
            .find_map(|(_, leg)| leg.supervisor.endpoint_time());
        let requested_at = stop.requested_at();
        if requested_at.is_none() && stop.is_requested() {
            std::thread::yield_now();
            continue;
        }
        if let Some(now) = live_now {
            wal.set_capture_horizon(session_epoch_ns, now);
        }
        if drain_by.is_none()
            && let Some(requested_at) = requested_at
        {
            let now = Instant::now();
            #[cfg(test)]
            let now = recording_edges::drain_time(now);
            drain_by = Some(now + CAPTURE_DRAIN_DEADLINE);
            stop_ns = legs
                .iter()
                .find_map(|(_, leg)| leg.supervisor.endpoint_time().map(|_| requested_at));
            if let Some(end_ns) = stop_ns {
                wal.freeze_capture_end(session_epoch_ns, end_ns);
            }
            for (_, leg) in &mut legs {
                let startup_gap = leg.supervisor.pending_startup_gap().map(|mut gap| {
                    gap.start_ns = gap
                        .start_ns
                        .max(leg.startup_padded_until.unwrap_or(session_epoch_ns));
                    gap
                });
                if let Some(mut tap) = leg.supervisor.take_running_tap() {
                    std::thread::spawn(move || {
                        let _ = tap.stop();
                    });
                }
                if let Some(gap) = startup_gap.filter(|_| stop_ns.is_none()) {
                    let gap = CaptureGap {
                        start_ns: gap.start_ns.max(session_epoch_ns),
                        ..gap
                    };
                    queue_gap(&mut wal, leg, &gap, session_epoch_ns)?;
                }
            }
        }

        let stopping = drain_by.is_some();
        let callbacks_pending = stopping && stop.callbacks_pending();
        let mut moved = false;
        for (i, (channel, leg)) in legs.iter_mut().enumerate() {
            moved |= advance_recovery(
                &mut wal,
                *channel,
                leg,
                session_epoch_ns,
                stopping && !callbacks_pending,
                &mut scratch,
            )?;
            #[cfg(test)]
            recording_edges::before_drain(i);
            if leg.awaiting_packet.is_some() || leg.recovery_padding > 0 {
                continue;
            }
            let n = pop_capture(&mut wal, *channel, leg, &mut scratch)?;
            if n > 0 {
                let pcm = leg.converter.process(&mut scratch[..n]);
                let pcm = wal.capture_pcm(channel.source(), leg.wal_format, &pcm);
                channel
                    .write(&mut wal, pcm)
                    .map_err(|e| format!("{} write failed: {e}", leg.label))?;
                written[i] += pcm.len() as u64;
                moved = true;
            }
        }

        let due = last_supervise.elapsed() >= SUPERVISE_INTERVAL;
        #[cfg(test)]
        let due = due || recording_edges::active();
        if !stopping && due {
            last_supervise = Instant::now();
            for (channel, leg) in &mut legs {
                if stop.requested_at().is_some() {
                    break;
                }
                supervise(&mut wal, *channel, leg, plat, session_epoch_ns)?;
            }
        }

        if !wal.compacts_capture_gaps()
            && drain_by.is_some_and(|by| {
                let now = Instant::now();
                #[cfg(test)]
                let now = recording_edges::drain_time(now);
                now >= by
            })
        {
            if stop_ns.is_none() {
                break;
            }
            wal.compact_capture_gaps();
            continue;
        }
        if !moved {
            if stopping && !callbacks_pending {
                break;
            }
            #[cfg(test)]
            if recording_edges::active() {
                continue;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    for (i, (channel, leg)) in legs.iter_mut().enumerate() {
        let tail = leg.converter.finish();
        let tail = wal.capture_pcm(channel.source(), leg.wal_format, &tail);
        channel.write(&mut wal, tail).map_err(|e| e.to_string())?;
        written[i] += tail.len() as u64 + leg.boundary_samples;
        if let Some(stop_ns) = stop_ns {
            wal.finish_capture_track(channel.source(), leg.wal_format, session_epoch_ns, stop_ns)
                .map_err(|e| e.to_string())?;
            written[i] = wal.track_samples(channel.source());
        } else {
            wal.write_silence_tail(channel.source(), leg.recovery_padding)
                .map_err(|e| e.to_string())?;
            written[i] += leg.recovery_padding;
        }
        for warning in leg.converter.warnings() {
            println!("  ! [{}] {warning}", leg.label);
        }
    }
    wal.flush().map_err(|e| format!("flush failed: {e}"))?;
    let gaps = wal.manifest().gaps.len();
    wal.finalize()
        .map_err(|e| format!("finalize failed: {e}"))?;
    if gaps > 0 {
        println!("\n  ! {gaps} gap(s) recorded in the manifest");
    }
    Ok(legs
        .into_iter()
        .zip(written)
        .map(|((c, l), w)| (c, l, w))
        .collect())
}

/// The shape each of the session's two PCM legs is written in.
///
/// Resolved through [`fotw_pipeline::wal::Manifest::track_formats`] rather
/// than read off the manifest's top-level `sample_rate_hz`/`channels`, which
/// are the *system* tap's (#80). There has to be exactly one answer to "what
/// shape is this leg", and this is the one the encoder, `SessionState` and
/// every other reader already use. A session being recorded is one this
/// process just wrote, so the resolver's pre-schema-4 inference never fires
/// here — the point is that the padder and the encoder cannot disagree, not
/// that this call site needs the legacy path.
fn wal_formats(wal: &SessionWal) -> SessionFormats {
    wal.manifest().track_formats(wal.dir())
}

/// Poll one leg's supervisor and apply whatever it decided to the WAL.
///
/// Runs on the pump thread, between drains, which is the only place a gap's
/// padding can be inserted in the right position in the stream.
fn supervise(
    wal: &mut SessionWal,
    channel: Channel,
    leg: &mut Leg,
    plat: &(impl AudioPlatform + ?Sized),
    epoch_ns: u64,
) -> Result<(), String> {
    if leg.recovery.is_some() || leg.recovery_padding > 0 {
        return Ok(());
    }
    let activity: TapActivity = leg.counters.snapshot();
    // The mic leg gets no corroboration at all. "Is anything rendering
    // output?" is evidence about the *system* mixdown and says nothing about
    // an input device, so feeding it here would corroborate the mic's silence
    // with a fact about the speakers. `Unknown` disables the silence rule for
    // this leg and leaves starvation — which is the real mic failure — armed.
    let _outcome = match channel {
        Channel::System => leg.supervisor.poll(activity, &PlatformProbe(plat)),
        Channel::Mic => leg.supervisor.poll(activity, &OutputActivity::Unknown),
    };
    #[cfg(test)]
    recording_edges::after_poll(matches!(
        _outcome,
        fotw_audio::supervisor::PollOutcome::Rebuilt
    ));

    for event in leg.supervisor.drain_events() {
        if event.is_user_visible()
            && !(matches!(event, HealthEvent::Recovered { .. })
                && leg.supervisor.uses_endpoint_timeline())
        {
            println!("  ! [{}] {}", leg.label, event.user_message());
        }
        if let HealthEvent::Recovered { gaps, format, .. } = event {
            leg.recovery = Some((format, gaps));
        }
    }
    if leg.supervisor.stop_requested_at().is_some() {
        return Ok(());
    }
    if let (Some(until), Some(mut gap)) = (
        leg.startup_padded_until,
        leg.supervisor.pending_startup_gap(),
    ) {
        gap.start_ns = until;
        gap.end_ns = until + gap.end_ns.saturating_sub(until) / 1_000_000_000 * 1_000_000_000;
        if gap.end_ns > until {
            queue_gap(wal, leg, &gap, epoch_ns)?;
            leg.startup_padded_until = Some(gap.end_ns);
        }
    }
    Ok(())
}

fn pop_capture(
    wal: &mut SessionWal,
    channel: Channel,
    leg: &mut Leg,
    scratch: &mut [f32],
) -> Result<usize, String> {
    let source = channel.source();
    loop {
        if let Some(samples) = leg.consumer.take_missing_audio() {
            let (start, end) = wal
                .mark_missing_audio(channel.source(), leg.wal_format, &leg.converter, samples)
                .map_err(|e| e.to_string())?;
            println!(
                "  ! [{}] {:.3} s missing audio",
                leg.label,
                (end - start) as f64 / 1_000.0
            );
        }
        if !wal.compacts_capture_gaps() {
            break;
        }
        let Some(samples) = leg.consumer.skip_silence() else {
            break;
        };
        let (tail, silent_frames) = leg
            .converter
            .skip_silence(samples)
            .map_err(|e| e.to_string())?;
        let pcm = wal.capture_pcm(source, leg.wal_format, &tail);
        channel.write(wal, pcm).map_err(|e| e.to_string())?;
        let samples = silent_frames.saturating_mul(u64::from(leg.wal_format.channels));
        let samples = wal.capture_padding(source, leg.wal_format, samples);
        wal.write_sparse_silence(source, samples)
            .map_err(|e| e.to_string())?;
        #[cfg(test)]
        recording_edges::assert_write(wal.track_samples(source));
    }
    if leg.consumer.has_silence_gap() && leg.consumer.slots() > scratch.len() {
        leg.consumer
            .stage_pcm(wal.dir(), scratch)
            .map_err(|e| e.to_string())?;
    }
    let limit = wal
        .capture_input_budget(source, leg.wal_format, &leg.converter)
        .min(scratch.len());
    let limit = if wal.compacts_capture_gaps() {
        limit.min(leg.consumer.capture_before_silence())
    } else {
        limit
    };
    leg.consumer
        .pop_capture_into(&mut scratch[..limit])
        .map_err(|e| e.to_string())
}

// Recovery keeps the retired consumer in place while the normal pump
// drains a long silence marker in turns with the other leg.
fn advance_recovery(
    wal: &mut SessionWal,
    channel: Channel,
    leg: &mut Leg,
    epoch_ns: u64,
    stopping: bool,
    scratch: &mut [f32],
) -> Result<bool, String> {
    if leg.awaiting_packet.is_none()
        && leg.recovery_padding == 0
        && leg.supervisor.endpoint_time().is_some()
        && wal.track_samples(channel.source()) == 0
    {
        // Establish the gate before checking the producer's publication.
        // A packet racing this turn stays queued until its anchor is handled.
        leg.awaiting_packet = Some(CaptureGap {
            start_ns: epoch_ns,
            end_ns: epoch_ns,
            kind: GapKind::Unwritten,
            reason: fotw_audio::supervisor::GapReason::InitiallyUnavailable,
        });
    }
    if let Some(mut gap) = leg.awaiting_packet {
        let anchor = leg.consumer.capture_anchor();
        if anchor.is_some() || stopping || leg.recovery.is_some() {
            match anchor {
                Some(CaptureAnchor::Qualified(host)) => gap.end_ns = wal.cap_capture_host(host),
                Some(CaptureAnchor::Uncertain) => gap.end_ns = epoch_ns,
                None => gap.end_ns = wal.cap_capture_host(gap.end_ns),
            }
            (gap.start_ns, leg.recovery_padding) =
                wal.samples_before_host(channel.source(), leg.wal_format, epoch_ns, gap.end_ns);
            mark_gap(wal, leg.label, &gap, epoch_ns)?;
            println!(
                "  ! [{}] capture handoff, {:.3} s missing audio",
                leg.label,
                gap.duration_ns() as f64 / 1_000_000_000.0,
            );
            leg.awaiting_packet = None;
        }
    }
    if leg.recovery_padding > 0 {
        leg.consumer
            .stage_pcm(wal.dir(), scratch)
            .map_err(|e| e.to_string())?;
        let allowed = wal.capture_padding(channel.source(), leg.wal_format, leg.recovery_padding);
        if wal.compacts_capture_gaps() {
            wal.write_sparse_silence(channel.source(), allowed)
                .map_err(|e| e.to_string())?;
            leg.recovery_padding = 0;
            #[cfg(test)]
            recording_edges::assert_write(wal.track_samples(channel.source()));
            return Ok(true);
        }
        if allowed == 0 && !stopping {
            return Ok(false);
        }
        let n = usize::try_from(allowed)
            .unwrap_or(usize::MAX)
            .min(PAD_CHUNK_SAMPLES)
            .min(scratch.len());
        scratch[..n].fill(0.0);
        let pcm = wal.capture_pcm(channel.source(), leg.wal_format, &scratch[..n]);
        channel.write(wal, pcm).map_err(|e| e.to_string())?;
        leg.recovery_padding = if n != 0 && pcm.len() == n {
            leg.recovery_padding - n as u64
        } else {
            0
        };
        leg.boundary_samples += pcm.len() as u64;
        return Ok(true);
    }
    let Some((format, gaps)) = leg.recovery.take() else {
        return Ok(false);
    };
    if !wal.compacts_capture_gaps()
        && (leg.supervisor.uses_endpoint_timeline() || leg.consumer.has_silence_gap())
        && leg.consumer.slots() > scratch.len()
    {
        leg.slot
            .0
            .stage_replacement(wal.dir(), scratch)
            .map_err(|e| e.to_string())?;
        leg.recovery = Some((format, gaps));
        return Ok(false);
    }

    // A separate ring holds the replacement, including callbacks fired
    // inside start(). Drain only the retired generation before the gap.
    let mut remaining = leg.consumer.slots();
    while remaining > 0 {
        let limit = remaining.min(scratch.len());
        let n = pop_capture(wal, channel, leg, &mut scratch[..limit])?;
        if n == 0 {
            if !stopping && leg.consumer.slots() > 0 {
                leg.recovery = Some((format, gaps));
                return Ok(false);
            }
            break;
        }
        remaining -= n;
        let pcm = leg.converter.process(&mut scratch[..n]);
        let pcm = wal.capture_pcm(channel.source(), leg.wal_format, &pcm);
        channel.write(wal, pcm).map_err(|e| e.to_string())?;
        leg.boundary_samples += pcm.len() as u64;
    }
    let tail = leg.converter.finish();
    let tail = wal.capture_pcm(channel.source(), leg.wal_format, &tail);
    channel.write(wal, tail).map_err(|e| e.to_string())?;
    leg.boundary_samples += tail.len() as u64;
    for warning in leg.converter.warnings() {
        println!("  ! [{}] {warning}", leg.label);
    }
    leg.retired_drops += leg.consumer.dropped_frames();
    leg.consumer = leg.slot.replacement()?;
    leg.converter = archive_converter(format, leg.wal_format)?;

    for mut gap in gaps {
        if gap.kind == GapKind::Unwritten && leg.supervisor.uses_endpoint_timeline() {
            leg.awaiting_packet.get_or_insert(gap);
            continue;
        }
        if gap.reason == fotw_audio::supervisor::GapReason::InitiallyUnavailable {
            gap.start_ns = gap
                .start_ns
                .max(leg.startup_padded_until.take().unwrap_or(epoch_ns));
        }
        let gap = CaptureGap {
            start_ns: gap.start_ns.max(epoch_ns),
            ..gap
        };
        queue_gap(wal, leg, &gap, epoch_ns)?;
    }
    Ok(true)
}

fn queue_gap(
    wal: &mut SessionWal,
    leg: &mut Leg,
    gap: &CaptureGap,
    epoch_ns: u64,
) -> Result<(), String> {
    mark_gap(wal, leg.label, gap, epoch_ns)?;
    leg.recovery_padding +=
        gap.frames_to_pad(leg.wal_format.sample_rate_hz) * u64::from(leg.wal_format.channels);
    Ok(())
}

fn mark_gap(
    wal: &mut SessionWal,
    label: &str,
    gap: &CaptureGap,
    epoch_ns: u64,
) -> Result<(), String> {
    if gap.duration_ns() > 0 {
        let start_ms = gap.start_ns.saturating_sub(epoch_ns) / 1_000_000;
        let end_ms = gap.end_ns.saturating_sub(epoch_ns) / 1_000_000;
        wal.mark_gap(start_ms, end_ms, format!("{label}: {}", gap.reason))
            .map_err(|e| format!("could not record the gap: {e}"))?;
    }
    Ok(())
}

/// Record a gap in the manifest and, if nothing was captured for it, put the
/// missing time back into the stream as silence.
#[cfg(test)]
fn apply_gap(
    wal: &mut SessionWal,
    channel: Channel,
    label: &str,
    gap: &CaptureGap,
    format: TrackFormat,
    epoch_ns: u64,
    scratch: &mut [f32],
) -> Result<(), String> {
    let gap = CaptureGap {
        start_ns: gap.start_ns.max(epoch_ns),
        ..*gap
    };
    if gap.duration_ns() == 0 {
        return Ok(());
    }
    mark_gap(wal, label, &gap, epoch_ns)?;

    // A Silent gap's samples are already in the file. Padding it too would
    // push everything after the stall later by the length of the stall — the
    // same corruption as not padding an Unwritten one, in the other direction.
    if gap.kind == GapKind::Silent {
        return Ok(());
    }

    // Counted in *this* leg's interleaved samples. The gap's duration is the
    // same on both legs, but the samples that duration is worth are not: a
    // mono mic needs half what the stereo system tap does, and padding it with
    // the system tap's count doubles the silence and shifts everything after
    // it in that leg (#82).
    let mut remaining = gap
        .frames_to_pad(format.sample_rate_hz)
        .saturating_mul(u64::from(format.channels)) as usize;
    let chunk = PAD_CHUNK_SAMPLES.min(scratch.len());
    scratch[..chunk].fill(0.0);
    while remaining > 0 {
        let n = remaining.min(chunk);
        channel
            .write(wal, &scratch[..n])
            .map_err(|e| format!("could not pad the gap: {e}"))?;
        remaining -= n;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn capture_sink_preserves_timing_and_raw_pcm_through_overflow() {
        let (producer, mut consumer) = AudioRing::with_capacity_frames(2);
        let mut sink = RingSink {
            producer: Some(producer),
            counters: Arc::new(ActivityCounters::new()),
            channels: 2,
        };
        sink.on_frames(
            &[0.5, -0.5],
            CaptureTimestamp::new(0, 0),
            FrameFlags::empty(),
        );
        sink.on_frames(
            &[0.75, -0.75],
            CaptureTimestamp::new(1, 100),
            FrameFlags::DISCONTINUITY,
        );
        let observed = consumer.capture_observation().unwrap();
        assert_eq!(
            (
                observed.sample_start,
                observed.sample_count,
                observed.dropped_samples
            ),
            (2, 0, 2)
        );
        assert_eq!(
            (observed.device_frames, observed.host_ns, observed.flags),
            (1, 100, FrameFlags::DISCONTINUITY.bits())
        );
        let mut pcm = [0.0; 2];
        assert_eq!(consumer.pop_into(&mut pcm), 2);
        assert_eq!(pcm, [0.5, -0.5]);
    }
    use super::*;
    use fotw_audio::AudioTap;
    use fotw_audio::supervisor::GapReason;
    use fotw_audio::testing::{FakeTap, ManualClock, MockPlatform, SinkHandle};

    fn run_recording_edge(case: recording_edges::Case) -> Result<(), String> {
        use recording_edges::{Fixture, RATE, RING};
        let mut fixture = Fixture::new(case);
        let archive = TrackFormat::new(RATE, 1);
        static NEXT_EDGE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let case_id = NEXT_EDGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = scratch_dir(&format!("recording-edge-{case_id}"));
        let wal = SessionWal::create_with_formats(&root, archive, Some(archive))
            .map_err(|e| e.to_string())?;
        let dir = wal.dir().to_owned();
        let mut legs = Vec::new();
        for (i, channel, id, label) in [
            (0, Channel::System, TapId::system_default(), "system"),
            (1, Channel::Mic, TapId::mic("default"), "mic"),
        ] {
            let mut leg = fake_leg(label, id, archive, &fixture.clock);
            let (producer, consumer) = AudioRing::with_capacity_frames(RING);
            leg.slot = ProducerSlot::holding(producer);
            leg.consumer = consumer;
            let slot = leg.slot.clone();
            let counters = leg.counters.clone();
            leg.supervisor = fixture.supervisor(i, move || slot.sink(counters.clone(), 1));
            leg.supervisor.start().map_err(|e| e.to_string())?;
            legs.push((channel, leg));
        }
        let stop = fixture.stop.clone();
        let result =
            fixture.run(|| pump_recording(wal, legs, &MockPlatform::macos_taps(), 0, &stop));
        let result = result.and_then(|_| case.check(&dir));
        std::fs::remove_dir_all(root).map_err(|e| e.to_string())?;
        result
    }

    #[test]
    fn recording_edge_deadline_preserves_pcm_after_the_anchor() -> Result<(), String> {
        run_recording_edge(recording_edges::Case::at(
            recording_edges::StopAt::DeadlineAnchor,
        ))
    }

    #[test]
    fn recording_edge_deadline_preserves_pcm_after_a_ring_marker() -> Result<(), String> {
        run_recording_edge(recording_edges::Case::at(
            recording_edges::StopAt::DeadlineMarker,
        ))
    }

    #[test]
    fn recording_edge_stop_waits_for_an_admitted_callback_to_publish() -> Result<(), String> {
        run_recording_edge(recording_edges::Case::at(
            recording_edges::StopAt::MidPublish,
        ))
    }

    #[test]
    fn recording_edge_stop_has_a_drain_deadline() -> Result<(), String> {
        run_recording_edge(recording_edges::Case::at(
            recording_edges::StopAt::DrainDeadline,
        ))
    }

    #[test]
    fn recording_edge_first_packet_cannot_bypass_startup_gap() -> Result<(), String> {
        run_recording_edge(recording_edges::Case {
            race_first: true,
            ..recording_edges::Case::at(recording_edges::StopAt::Startup)
        })
    }

    #[test]
    fn recording_edge_first_packet_timestamp_error_cannot_set_anchor() -> Result<(), String> {
        run_recording_edge(recording_edges::Case {
            bad_first: true,
            ..recording_edges::Case::at(recording_edges::StopAt::Startup)
        })
    }

    #[test]
    fn recording_edge_stop_after_admission_preserves_pcm_while_start_returns() -> Result<(), String>
    {
        run_recording_edge(recording_edges::Case::at(
            recording_edges::StopAt::AdmittedDuringReopen,
        ))
    }

    #[test]
    fn recording_edge_stop_before_handoff_keeps_accepted_pcm() -> Result<(), String> {
        run_recording_edge(recording_edges::Case::at(
            recording_edges::StopAt::BeforeRecovered,
        ))
    }

    #[test]
    fn recording_edge_finalization_trims_a_previously_written_overhang() -> Result<(), String> {
        run_recording_edge(recording_edges::Case::at(
            recording_edges::StopAt::FutureCommitted,
        ))
    }

    #[test]
    fn recording_edge_stop_clips_a_queued_future_packet_and_gap() -> Result<(), String> {
        run_recording_edge(recording_edges::Case::at(
            recording_edges::StopAt::FutureFirst,
        ))
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(64))]
        #[test]
        fn recording_edge_property(case in recording_edges::cases()) {
            for case in case.at_each_stop() {
                let result = run_recording_edge(case);
                proptest::prop_assert!(result.is_ok(), "case {case:?}: {result:?}");
            }
        }
    }

    fn supervise_and_drain(
        wal: &mut SessionWal,
        channel: Channel,
        leg: &mut Leg,
        plat: &dyn AudioPlatform,
        epoch_ns: u64,
        scratch: &mut [f32],
    ) -> Result<(), String> {
        supervise(wal, channel, leg, plat, epoch_ns)?;
        advance_recovery(wal, channel, leg, epoch_ns, false, scratch)?;
        while leg.recovery_padding > 0 {
            advance_recovery(wal, channel, leg, epoch_ns, false, scratch)?;
        }
        Ok(())
    }

    fn stopped_capture() -> CaptureStop {
        let stop = CaptureStop::default();
        stop.request_at(0);
        stop
    }

    use fotw_pipeline::wal::SessionState;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("fotw-record-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The shape a stereo system leg's PCM is written in.
    fn stereo48() -> TrackFormat {
        TrackFormat::new(48_000, 2)
    }

    /// One supervised leg over a scriptable tap, wired the way [`record`]
    /// wires a real one: its own ring, its own counters, its own supervisor —
    /// on a clock the test moves by hand, so a five-second stall costs no
    /// wall-clock time.
    fn fake_leg(
        label: &'static str,
        id: TapId,
        wal_format: TrackFormat,
        clock: &Arc<ManualClock>,
    ) -> Leg {
        let channels = wal_format.channels;
        let format = StreamFormat::new(
            wal_format.sample_rate_hz,
            channels,
            fotw_audio::SampleFormat::F32,
        );
        let (producer, consumer) = AudioRing::with_capacity_frames(48_000);
        let slot = ProducerSlot::holding(producer);
        let counters = Arc::new(ActivityCounters::new());
        let open_id = id.clone();
        let sink_slot = slot.clone();
        let sink_counters = Arc::clone(&counters);
        let mut supervisor = CaptureSupervisor::new(
            SupervisorConfig {
                id,
                ..SupervisorConfig::default()
            },
            Arc::clone(clock) as Arc<dyn Clock>,
            move || Ok(Box::new(FakeTap::new(open_id.clone(), format)) as Box<dyn AudioTap>),
            move || sink_slot.sink(Arc::clone(&sink_counters), channels),
        );
        supervisor.start().unwrap();
        Leg {
            slot,
            converter: archive_converter(format, wal_format).unwrap(),
            retired_drops: 0,
            startup_padded_until: None,
            boundary_samples: 0,
            recovery: None,
            awaiting_packet: None,
            recovery_padding: 0,
            label,
            supervisor,
            counters,
            consumer,
            wal_format,
        }
    }

    #[test]
    fn cli_invalid_capture_finalizes_both_current_and_retired_generations() {
        for retired in [false, true] {
            for (name, pcm, expected) in [
                (
                    "nonfinite",
                    vec![0.25, f32::NAN, f32::INFINITY, -0.25],
                    vec![8191i16, 0, 0, -8191],
                ),
                ("partial", vec![0.25, -0.25, 0.75], vec![8191i16, -8191]),
            ] {
                let root = scratch_dir(&format!("invalid-{name}-{retired}"));
                let clock = ManualClock::new();
                let mut leg = fake_leg("system", TapId::system_default(), stereo48(), &clock);
                let (mut producer, consumer) = AudioRing::with_capacity_frames(16);
                producer.push_block(&pcm);
                leg.consumer = consumer;
                let mut wal = SessionWal::create_with_formats(&root, stereo48(), None).unwrap();
                let dir = wal.dir().to_owned();
                let plat = MockPlatform::macos_taps();
                if retired {
                    let mut scratch = vec![0.0; 48_000];
                    supervise_and_drain(
                        &mut wal,
                        Channel::System,
                        &mut leg,
                        &plat,
                        0,
                        &mut scratch,
                    )
                    .unwrap();
                    clock.advance(Duration::from_secs(6));
                    supervise_and_drain(
                        &mut wal,
                        Channel::System,
                        &mut leg,
                        &plat,
                        0,
                        &mut scratch,
                    )
                    .unwrap();
                }
                let result = pump_recording(
                    wal,
                    vec![(Channel::System, leg)],
                    &plat,
                    0,
                    &stopped_capture(),
                )
                .unwrap_or_else(|error| panic!("{name} must finalize: {error}"));
                assert_eq!(
                    result[0].2 as usize,
                    expected.len() + if retired { 6 * 48_000 * 2 } else { 0 }
                );
                let state = SessionState::read(&dir).unwrap();
                assert!(state.manifest.ended_at_ms.is_some());
                let samples: Vec<_> = std::fs::read(dir.join("system.pcm"))
                    .unwrap()
                    .chunks_exact(2)
                    .map(|x| i16::from_le_bytes([x[0], x[1]]))
                    .collect();
                assert_eq!(&samples[..expected.len()], &expected);
                assert_eq!(samples.len(), result[0].2 as usize);
                assert!(samples[expected.len()..].iter().all(|sample| *sample == 0));
                drop(result);
                std::fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn cli_initial_mic_outage_is_clipped_to_epoch_and_recovery_uses_a_new_ring() {
        let root = scratch_dir("initial-mic-outage");
        let clock = ManualClock::new();
        let archive = TrackFormat::new(16_000, 1);
        let mut leg = fake_leg("mic", TapId::mic("default"), archive, &clock);
        leg.supervisor.stop().unwrap();
        let (producer, consumer) = AudioRing::with_capacity_frames(48_000);
        leg.consumer = consumer;
        leg.slot = ProducerSlot::holding(producer);
        let slot = leg.slot.clone();
        let counters = leg.counters.clone();
        let mut opened = false;
        leg.supervisor = CaptureSupervisor::new(
            SupervisorConfig::default(),
            clock.clone(),
            move || {
                if !std::mem::replace(&mut opened, true) {
                    return Err(TapError::platform("fixture initial open failure"));
                }
                Ok(Box::new(FakeTap::new(
                    TapId::mic("default"),
                    StreamFormat::new(48_000, 2, fotw_audio::SampleFormat::F32),
                )))
            },
            move || slot.sink(counters.clone(), 1),
        );
        assert!(leg.supervisor.start_recovering().is_err());
        leg.consumer = leg.slot.0.discard_initial_attempt();
        leg.startup_padded_until = Some(2_000_000_000);
        clock.advance(Duration::from_secs(10));
        let mut wal = SessionWal::create_with_formats(&root, archive, Some(archive)).unwrap();
        // The WAL began two seconds after the initial attempt.
        supervise_and_drain(
            &mut wal,
            Channel::Mic,
            &mut leg,
            &MockPlatform::macos_taps(),
            2_000_000_000,
            &mut vec![0.0; 48_000],
        )
        .unwrap();
        assert_eq!(leg.boundary_samples, 8 * 16_000);
        clock.advance(Duration::from_secs(5));
        supervise_and_drain(
            &mut wal,
            Channel::Mic,
            &mut leg,
            &MockPlatform::macos_taps(),
            2_000_000_000,
            &mut vec![0.0; 48_000],
        )
        .unwrap();
        assert_eq!(leg.boundary_samples, 13 * 16_000);
        assert_eq!(leg.consumer.slots(), 0);
        assert_eq!(wal.manifest().gaps[0].start_ms, 0);
        assert_eq!(wal.manifest().gaps[0].end_ms, 13_000);
        // The new native format is active before its first drain.
        let mut converted = leg.converter.process(&mut vec![0.75; 960]);
        converted.extend(leg.converter.finish());
        assert_eq!(converted.len(), 160);
        wal.write_mic(&converted).unwrap();
        wal.flush().unwrap();
        let bytes = std::fs::read(wal.dir().join("mic.pcm")).unwrap();
        assert_eq!(bytes.len(), (13 * 16_000 + 160) * 2);
        assert!(bytes[..13 * 16_000 * 2].iter().all(|v| *v == 0));
        drop(wal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stop_during_reopen_admits_no_replacement_pcm() -> Result<(), Box<dyn std::error::Error>> {
        struct ReopeningTap(FakeTap, CaptureStop, bool);
        impl AudioTap for ReopeningTap {
            fn id(&self) -> &TapId {
                self.0.id()
            }
            fn format(&self) -> StreamFormat {
                self.0.format()
            }
            fn format_is_authoritative(&self) -> bool {
                true
            }
            fn start(&mut self, mut sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
                if self.2 {
                    self.1.request_at(0);
                    sink.on_frames(
                        &[0.75; 960],
                        CaptureTimestamp::new(0, 20_000_000),
                        FrameFlags::empty(),
                    );
                } else {
                    sink.on_error(TapError::StreamFormatChanged);
                }
                self.0.start(sink)
            }
            fn stop(&mut self) -> Result<(), TapError> {
                self.0.stop()
            }
        }
        let root = scratch_dir("stop-during-reopen");
        let clock = ManualClock::new();
        let archive = stereo48();
        let mut leg = fake_leg("system", TapId::system_default(), archive, &clock);
        let (producer, consumer) = AudioRing::with_capacity_frames(960);
        leg.consumer = consumer;
        leg.slot = ProducerSlot::holding(producer);
        let slot = leg.slot.clone();
        let counters = leg.counters.clone();
        let stop = CaptureStop::default();
        let request = stop.clone();
        let mut reopening = false;
        leg.supervisor = CaptureSupervisor::new(
            SupervisorConfig::default(),
            clock.clone(),
            move || {
                let tap = FakeTap::new(
                    TapId::system_default(),
                    StreamFormat::new(48_000, 2, fotw_audio::SampleFormat::F32),
                );
                Ok(Box::new(ReopeningTap(
                    tap,
                    request.clone(),
                    std::mem::replace(&mut reopening, true),
                )))
            },
            move || slot.sink(counters.clone(), 2),
        );
        leg.supervisor.start()?;
        let wal = SessionWal::create_with_formats(&root, archive, None)?;
        let dir = wal.dir().to_owned();
        pump_recording(
            wal,
            vec![(Channel::System, leg)],
            &MockPlatform::macos_taps(),
            0,
            &stop,
        )?;
        let len = std::fs::metadata(dir.join("system.pcm"))?.len();
        std::fs::remove_dir_all(root)?;
        assert_eq!(len, 0);
        Ok(())
    }

    #[test]
    fn rejected_generation_prefix_is_owned_by_the_ring() -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch_dir("rejected-handoff-prefix");
        let clock = ManualClock::new();
        let archive = stereo48();
        let mut leg = fake_leg("system", TapId::system_default(), archive, &clock);
        let (mut producer, consumer) = AudioRing::with_capacity_frames(960);
        leg.consumer = consumer;
        leg.awaiting_packet = Some(CaptureGap {
            start_ns: 0,
            end_ns: 0,
            kind: GapKind::Unwritten,
            reason: fotw_audio::supervisor::GapReason::RebuildWindow,
        });
        producer.push_missing_audio(0);
        assert_eq!(producer.push_capture_block(&[0.25; 1920], 0, 0, 0), 0);
        assert_eq!(
            producer.push_capture_block(&[0.75; 960], 960, 20_000_000, 0),
            960
        );
        drop(producer);
        let wal = SessionWal::create_with_formats(&root, archive, None)?;
        let dir = wal.dir().to_owned();
        pump_recording(
            wal,
            vec![(Channel::System, leg)],
            &MockPlatform::macos_taps(),
            0,
            &stopped_capture(),
        )?;
        let len = std::fs::metadata(dir.join("system.pcm"))?.len();
        let gaps = SessionState::read(&dir)?.manifest.gaps;
        std::fs::remove_dir_all(root)?;
        assert_eq!(len, 2_880 * 2);
        assert_eq!(gaps.len(), 1);
        Ok(())
    }

    #[test]
    fn startup_gap_uses_at_most_one_chunk_per_turn() -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch_dir("startup-gap-budget");
        let clock = ManualClock::new();
        let archive = TrackFormat::new(16_000, 1);
        let mut leg = fake_leg("mic", TapId::mic("default"), archive, &clock);
        leg.supervisor = CaptureSupervisor::new(
            SupervisorConfig::default(),
            clock.clone(),
            || Err(TapError::platform("fixture unavailable")),
            || SinkHandle::new().sink(),
        );
        assert!(leg.supervisor.start_recovering().is_err());
        leg.startup_padded_until = Some(0);
        clock.advance(Duration::from_secs(300));
        let mut wal = SessionWal::create_with_formats(&root, archive, Some(archive))?;
        let mut scratch = vec![0.0; 48_000];
        supervise(
            &mut wal,
            Channel::Mic,
            &mut leg,
            &MockPlatform::macos_taps(),
            0,
        )?;
        advance_recovery(&mut wal, Channel::Mic, &mut leg, 0, false, &mut scratch)?;
        let written = wal.track_samples(Channel::Mic.source());
        assert_eq!(written, 48_000);
        while leg.recovery_padding > 0 {
            advance_recovery(&mut wal, Channel::Mic, &mut leg, 0, false, &mut scratch)?;
        }
        assert_eq!(wal.track_samples(Channel::Mic.source()), 4_800_000);
        assert_eq!(wal.manifest().gaps[0].duration_ms(), 300_000);
        drop(wal);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn review3_cli_recovery_gap_ends_at_the_delayed_first_packet()
    -> Result<(), Box<dyn std::error::Error>> {
        struct DelayedTap(FakeTap, std::sync::mpsc::Sender<Box<dyn FrameSink>>);
        impl AudioTap for DelayedTap {
            fn id(&self) -> &TapId {
                self.0.id()
            }
            fn format(&self) -> StreamFormat {
                self.0.format()
            }
            fn format_is_authoritative(&self) -> bool {
                self.0.format_is_authoritative()
            }
            fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
                self.1
                    .send(sink)
                    .map_err(|_| TapError::platform("lost fixture sink"))?;
                Ok(self.format())
            }
            fn stop(&mut self) -> Result<(), TapError> {
                Ok(())
            }
        }
        let root = scratch_dir("review3-first-packet");
        let clock = ManualClock::new();
        let archive = stereo48();
        let mut leg = fake_leg("system", TapId::system_default(), archive, &clock);
        leg.supervisor.stop()?;
        let (producer, consumer) = AudioRing::with_capacity_frames(48_000);
        leg.consumer = consumer;
        leg.slot = ProducerSlot::holding(producer);
        let slot = leg.slot.clone();
        let counters = leg.counters.clone();
        let plat = MockPlatform::windows_loopback();
        let (tx, rx) = std::sync::mpsc::channel();
        let open_clock = clock.clone();
        let mut first = true;
        leg.supervisor = CaptureSupervisor::new(
            SupervisorConfig::system_mix(&plat.caps()),
            clock.clone(),
            move || {
                if !std::mem::take(&mut first) {
                    open_clock.advance(Duration::from_secs(2));
                }
                Ok(Box::new(DelayedTap(
                    FakeTap::new(
                        TapId::system_default(),
                        StreamFormat::new(48_000, 2, fotw_audio::SampleFormat::F32),
                    ),
                    tx.clone(),
                )))
            },
            move || slot.sink(counters.clone(), 2),
        )
        .with_endpoint_binding(&plat.caps());
        leg.supervisor.start()?;
        let mut original = rx.recv()?;
        let mut wal = SessionWal::create_with_formats(&root, archive, None)?;
        let dir = wal.dir().to_owned();
        let mut scratch = vec![0.0; 48_000];

        // Four hundred ms of original audio end exactly where the switch is processed.
        original.on_frames(
            &vec![0.25; 38_400],
            CaptureTimestamp::new(0, 0),
            FrameFlags::empty(),
        );
        leg.supervisor
            .signal()
            .raise(fotw_audio::DeviceChangeKind::DefaultOutput);
        clock.advance(Duration::from_millis(100));
        supervise_and_drain(&mut wal, Channel::System, &mut leg, &plat, 0, &mut scratch)?;
        clock.advance(Duration::from_millis(300));
        supervise_and_drain(&mut wal, Channel::System, &mut leg, &plat, 0, &mut scratch)?;
        let mut replacement = rx.recv()?;
        assert_eq!(clock.now_ns(), 2_400_000_000);

        // Startup has returned. A packet is captured another second later and polled late.
        clock.advance(Duration::from_secs(2));
        replacement.on_frames(
            &[0.75; 960],
            CaptureTimestamp::new(0, 3_400_000_000),
            FrameFlags::empty(),
        );
        drop(original);
        drop(replacement);
        supervise_and_drain(&mut wal, Channel::System, &mut leg, &plat, 0, &mut scratch)?;
        let stop = CaptureStop::default();
        stop.request_at(3_410_000_000);
        pump_recording(wal, vec![(Channel::System, leg)], &plat, 0, &stop)?;

        let state = SessionState::read(&dir)?;
        let gap = state.manifest.gaps.first().ok_or("missing recovered gap")?;
        assert_eq!((gap.start_ms, gap.end_ms), (400, 3_400));
        let pcm = std::fs::read(dir.join("system.pcm"))?;
        let first_recovered = 3_400 * 48 * 2 * 2;
        assert_eq!(pcm.len(), first_recovered + 960 * 2);
        assert!(
            pcm.get(38_400 * 2..first_recovered)
                .is_some_and(|silence| silence.iter().all(|b| *b == 0))
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn replacement_ring_drains_while_recovery_padding_is_pending()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch_dir("replacement-backpressure");
        let clock = ManualClock::new();
        let archive = stereo48();
        let mut leg = fake_leg("system", TapId::system_default(), archive, &clock);
        let (mut producer, consumer) = AudioRing::with_capacity_frames(960);
        leg.consumer = consumer;
        leg.recovery_padding = 30 * 48_000 * 2;
        let mut wal = SessionWal::create_with_formats(&root, archive, None)?;
        let mut scratch = vec![0.0; 48_000];
        for _ in 0..3 {
            assert_eq!(producer.push_complete_block(&[0.25; 960]), 960);
            advance_recovery(&mut wal, Channel::System, &mut leg, 0, false, &mut scratch)?;
        }
        assert_eq!(producer.dropped_frames(), 0);
        let dir = wal.dir().to_owned();
        drop(producer);
        pump_recording(
            wal,
            vec![(Channel::System, leg)],
            &MockPlatform::macos_taps(),
            0,
            &stopped_capture(),
        )?;
        let pcm = std::fs::read(dir.join("system.pcm"))?;
        let padding_bytes = 30 * 48_000 * 2 * 2;
        assert_eq!(pcm.len(), padding_bytes + 3 * 960 * 2);
        assert!(pcm[..padding_bytes].iter().all(|byte| *byte == 0));
        assert!(
            pcm[padding_bytes..]
                .chunks_exact(2)
                .all(|sample| sample == 8191i16.to_le_bytes())
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn native_packet_gap_is_written_and_reported_for_all_thirty_seconds()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch_dir("packet-gap");
        let clock = ManualClock::new();
        let archive = stereo48();
        let mut leg = fake_leg("system", TapId::system_default(), archive, &clock);
        let (mut producer, consumer) = AudioRing::with_capacity_frames(1920);
        leg.consumer = consumer;
        producer.push_capture_block(&[0.25; 960], 0, 0, 0);
        producer.push_missing_audio(30 * 48_000 * 2);
        producer.push_capture_block(&[0.75; 960], 1_440_480, 30_010_000_000, 2);
        drop(producer);
        let wal = SessionWal::create_with_formats(&root, archive, None)?;
        let dir = wal.dir().to_owned();
        pump_recording(
            wal,
            vec![(Channel::System, leg)],
            &MockPlatform::windows_loopback(),
            0,
            &stopped_capture(),
        )?;
        let state = SessionState::read(&dir)?;
        let gap = state.manifest.gaps.first().ok_or("missing packet gap")?;
        assert_eq!((gap.start_ms, gap.end_ms), (10, 30_010));
        let pcm = std::fs::read(dir.join("system.pcm"))?;
        let next = 30_010 * 48 * 2 * 2;
        assert_eq!(pcm.len(), next + 960 * 2);
        assert_eq!(
            pcm.get(next..next + 2),
            Some(24575i16.to_le_bytes().as_slice())
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn review3_cli_recovery_yields_while_retired_silence_is_queued()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch_dir("review3-retired-silence");
        let clock = ManualClock::new();
        let archive = stereo48();
        let mut leg = fake_leg("system", TapId::system_default(), archive, &clock);
        let (mut producer, consumer) = AudioRing::with_capacity_frames(16);
        producer.push_silence_gap(10 * 48_000 * 2);
        leg.consumer = consumer;
        let mut wal = SessionWal::create_with_formats(&root, archive, None)?;
        let dir = wal.dir().to_owned();
        let mut scratch = vec![0.0; 48_000];
        let plat = MockPlatform::macos_taps();
        supervise_and_drain(&mut wal, Channel::System, &mut leg, &plat, 0, &mut scratch)?;
        clock.advance(Duration::from_secs(6));
        supervise_and_drain(&mut wal, Channel::System, &mut leg, &plat, 0, &mut scratch)?;
        assert!(
            leg.consumer.slots() > 0,
            "retired silence monopolized the pump"
        );
        let _ = pump_recording(
            wal,
            vec![(Channel::System, leg)],
            &plat,
            0,
            &stopped_capture(),
        )?;
        assert_eq!(
            std::fs::metadata(dir.join("system.pcm"))?.len(),
            (10 + 6) * 48_000 * 2 * 2
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn cli_recovery_keeps_new_format_after_gap_and_preserves_archive_duration() {
        struct EmittingTap(FakeTap, Vec<f32>);
        impl AudioTap for EmittingTap {
            fn id(&self) -> &TapId {
                self.0.id()
            }
            fn format(&self) -> StreamFormat {
                self.0.format()
            }
            fn format_is_authoritative(&self) -> bool {
                self.0.format_is_authoritative()
            }
            fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
                let format = self.0.start(sink)?;
                self.0.emit(&self.1);
                Ok(format)
            }
            fn stop(&mut self) -> Result<(), TapError> {
                self.0.stop()
            }
        }
        let root = scratch_dir("format-switch");
        let clock = ManualClock::new();
        let archive = TrackFormat::new(48_000, 2);
        let mut leg = fake_leg("system", TapId::system_default(), archive, &clock);
        leg.supervisor.stop().unwrap();
        let (producer, consumer) = AudioRing::with_capacity_frames(48_000);
        leg.consumer = consumer;
        leg.slot = ProducerSlot::holding(producer);
        let slot = leg.slot.clone();
        let counters = leg.counters.clone();
        let mut generation = 0;
        leg.supervisor = CaptureSupervisor::new(
            SupervisorConfig::default(),
            clock.clone(),
            move || {
                let (rate, channels, pcm) = if generation == 0 {
                    (48_000, 2, vec![0.25; 960])
                } else {
                    (16_000, 1, vec![0.75; 160])
                };
                generation += 1;
                Ok(Box::new(EmittingTap(
                    FakeTap::new(
                        TapId::system_default(),
                        StreamFormat::new(rate, channels, fotw_audio::SampleFormat::F32),
                    ),
                    pcm,
                )))
            },
            move || slot.sink(counters.clone(), 2),
        );
        leg.supervisor.start().unwrap();
        let mut wal = SessionWal::create_with_formats(&root, archive, None).unwrap();
        let mut scratch = vec![0.0; 48_000];
        let plat = MockPlatform::macos_taps();
        supervise_and_drain(&mut wal, Channel::System, &mut leg, &plat, 0, &mut scratch).unwrap();
        clock.advance(Duration::from_secs(6));
        supervise_and_drain(&mut wal, Channel::System, &mut leg, &plat, 0, &mut scratch).unwrap();
        assert_eq!(leg.consumer.slots(), 160);
        assert_eq!(leg.boundary_samples, 960 + 6 * 48_000 * 2);
        let n = pop_capture(&mut wal, Channel::System, &mut leg, &mut scratch).unwrap();
        let mut converted = leg.converter.process(&mut scratch[..n]);
        converted.extend(leg.converter.finish());
        assert_eq!(converted.len(), 960);
        wal.write_system(&converted).unwrap();
        wal.flush().unwrap();
        let bytes = std::fs::read(wal.dir().join("system.pcm")).unwrap();
        assert_eq!(bytes.len() / 2, 960 + 6 * 48_000 * 2 + 960);
        assert!(
            bytes[960 * 2..bytes.len() - 960 * 2]
                .iter()
                .all(|b| *b == 0)
        );
        drop(wal);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Issue #82: the gap padder ran on **both** legs with the system tap's
    /// format, so a mono mic's hole was filled with twice the silence it
    /// needed and everything after it in that leg sat at double its real
    /// offset.
    ///
    /// Asserted per leg, deliberately, and never on the total: a 2× overshoot
    /// on one leg is invisible in a sum across the two, which is exactly how
    /// this shipped.
    #[test]
    fn each_leg_pads_its_gap_with_its_own_channel_count() {
        let root = scratch_dir("per-leg-gap");
        let clock = ManualClock::new();
        let plat = MockPlatform::macos_taps();
        let mut scratch = vec![0.0f32; 48_000];

        // The ordinary macOS shape: a stereo system tap and a mono mic.
        let mut wal = SessionWal::create_with_formats(
            &root,
            TrackFormat::new(48_000, 2),
            Some(TrackFormat::new(48_000, 1)),
        )
        .unwrap();
        // Resolved the way `record` resolves them, and the way every reader
        // does: one answer per leg, not one answer for the session.
        let formats = wal_formats(&wal);
        assert_eq!(formats.system.channels, 2);
        assert_eq!(formats.mic.channels, 1, "the mic leg really is mono");

        let mut system = fake_leg("system", TapId::system_default(), formats.system, &clock);
        let mut mic = fake_leg("mic", TapId::mic("default"), formats.mic, &clock);

        // One second of audible audio down each leg, each at its own shape.
        Channel::System
            .write(&mut wal, &vec![0.5f32; 48_000 * 2])
            .unwrap();
        Channel::Mic.write(&mut wal, &vec![0.5f32; 48_000]).unwrap();

        // Five seconds in which neither tap delivered a buffer: both starve,
        // both rebuild, and both owe the stream five seconds of silence.
        clock.advance(Duration::from_secs(5));
        supervise_and_drain(
            &mut wal,
            Channel::System,
            &mut system,
            &plat,
            0,
            &mut scratch,
        )
        .unwrap();
        supervise_and_drain(&mut wal, Channel::Mic, &mut mic, &plat, 0, &mut scratch).unwrap();

        assert_eq!(system.supervisor.rebuilds(), 1, "the system tap rebuilt");
        assert_eq!(mic.supervisor.rebuilds(), 1, "and so did the mic");

        let dir = wal.finalize().unwrap();
        let state = SessionState::read(&dir).unwrap();

        // Bytes, per leg, because that is where the error lives: the mic's
        // padding is counted in samples and a mono second is half a stereo
        // one.
        let bytes = |name: &str| std::fs::metadata(dir.join(name)).unwrap().len();
        assert_eq!(
            bytes("system.pcm"),
            6 * 48_000 * 2 * 2,
            "1 s + 5 s of stereo silence"
        );
        assert_eq!(
            bytes("mic.pcm"),
            6 * 48_000 * 2,
            "1 s + 5 s of MONO silence, not the system tap's stereo"
        );

        // And therefore the acceptance criterion: the two legs cover the same
        // stretch of the meeting and end at the same moment.
        assert_eq!(state.system_frames, 6 * 48_000);
        assert_eq!(
            state.mic_frames, state.system_frames,
            "the legs must come out at equal duration"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Issue #25's acceptance criterion, at the only layer where it can be
    /// checked: after a recovery the recording is **one continuous artifact**
    /// whose byte offsets still line up with session time.
    ///
    /// The outage produced no samples at all. If the audio either side of it
    /// were simply concatenated, everything after the gap would sit five
    /// seconds early in the file, and nothing downstream — note anchors, STT
    /// offsets, the two-stream alignment — could detect it.
    #[test]
    fn an_unwritten_gap_is_padded_so_the_timeline_survives_it() {
        let root = scratch_dir("unwritten");
        let mut wal = SessionWal::create(&root, 48_000, 2).unwrap();
        let mut scratch = vec![0.0f32; 48_000];
        let epoch = 1_000_000_000u64;

        // One second of audible audio.
        let one_second = vec![0.5f32; 48_000 * 2];
        Channel::System.write(&mut wal, &one_second).unwrap();

        // Five seconds during which the tap was dead and nothing was written.
        let gap = CaptureGap {
            start_ns: epoch + 1_000_000_000,
            end_ns: epoch + 6_000_000_000,
            kind: GapKind::Unwritten,
            reason: GapReason::TapStalledNoBuffers,
        };
        apply_gap(
            &mut wal,
            Channel::System,
            "system",
            &gap,
            stereo48(),
            epoch,
            &mut scratch,
        )
        .unwrap();

        // One second more, from the rebuilt tap, into the same file.
        Channel::System.write(&mut wal, &one_second).unwrap();

        let manifest_gaps = wal.manifest().gaps.clone();
        let dir = wal.finalize().unwrap();

        let state = SessionState::read(&dir).unwrap();
        assert!(
            (state.system_seconds() - 7.0).abs() < 0.001,
            "expected 1 s + 5 s of padding + 1 s, got {} s",
            state.system_seconds()
        );

        // The gap is recorded as a gap, not merely filled in.
        assert_eq!(manifest_gaps.len(), 1);
        assert_eq!(manifest_gaps[0].start_ms, 1_000);
        assert_eq!(manifest_gaps[0].end_ms, 6_000);
        assert_eq!(manifest_gaps[0].duration_ms(), 5_000);
        assert!(manifest_gaps[0].reason.contains("tap-stall-no-buffers"));

        // And the padding really is silence sitting in the right place: the
        // audio either side of it is intact and was not rewritten.
        let pcm = std::fs::read(dir.join("system.pcm")).unwrap();
        let frame_bytes = 2 * 2; // i16, stereo
        let at = |sec: f64| -> i16 {
            let off = (sec * 48_000.0) as usize * frame_bytes;
            i16::from_le_bytes([pcm[off], pcm[off + 1]])
        };
        assert_ne!(at(0.5), 0, "the audio before the gap is still there");
        assert_eq!(at(1.5), 0, "the gap is silence");
        assert_eq!(at(5.5), 0, "all of it");
        assert_ne!(at(6.5), 0, "and the audio after it starts at 6 s, not 1 s");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The other kind, and the corruption it would cause in the other
    /// direction. A silence stall's samples were captured — as zeros — so they
    /// are already in the file. Padding them again would push everything after
    /// the stall *later* by the length of the stall.
    #[test]
    fn a_silent_gap_is_recorded_but_never_padded() {
        let root = scratch_dir("silent");
        let mut wal = SessionWal::create(&root, 48_000, 2).unwrap();
        let mut scratch = vec![0.0f32; 48_000];

        // Eight seconds of digital silence that the tap really did deliver.
        let eight_seconds = vec![0.0f32; 48_000 * 2 * 8];
        Channel::System.write(&mut wal, &eight_seconds).unwrap();

        let gap = CaptureGap {
            start_ns: 0,
            end_ns: 8_000_000_000,
            kind: GapKind::Silent,
            reason: GapReason::TapStalledSilent,
        };
        apply_gap(
            &mut wal,
            Channel::System,
            "system",
            &gap,
            stereo48(),
            0,
            &mut scratch,
        )
        .unwrap();

        let gaps = wal.manifest().gaps.clone();
        let dir = wal.finalize().unwrap();
        let state = SessionState::read(&dir).unwrap();

        assert!(
            (state.system_seconds() - 8.0).abs() < 0.001,
            "the captured silence must not be duplicated: got {} s",
            state.system_seconds()
        );
        assert_eq!(gaps.len(), 1, "it is still recorded as lost content");
        assert!(gaps[0].reason.contains("tap-stall-silent"));

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod recording_edges {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../fotw-audio/tests/support/recording_edges.rs"
    ));
}
