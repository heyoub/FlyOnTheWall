//! Hardware smoke test for the Windows backend. Prints numbers only: it never
//! stores, copies or plays back captured audio.
//!
//! *tone-check*: prints the default output's negotiated mix format and the
//! tone's peak written in that format's own units, and plays nothing. The
//! tone itself (`smoke`, `tone`) plays only on a format it writes exactly
//! (32-bit float, 16-bit PCM, or 32-bit PCM with 32 or 24 valid bits),
//! through a hard limiter at -40 dBFS; anything else is refused and silent.
//!
//! *smoke*: reports whether the default input exists, opens both taps for
//! 20 s by default, and plays its own quiet synthetic tone (440 Hz at -40 dBFS) from 6 s
//! to 12 s on the default output. Reports per leg: sink calls, frames, flags,
//! timestamp monotonicity, the rate measured from timestamps, per-second RMS of
//! the system leg (tone window vs quiet windows), the backend counters, and how
//! long `stop()` took.
//!
//! *watch*: runs both legs under `CaptureSupervisor` and prints health events,
//! platform events and per-second counters. Run with `watch 120` and wait for
//! both legs to start. In system sound settings, switch the default output and
//! check that the system leg recovers and the mic counter keeps advancing.
//! Switch the default input and verify the reverse. Unplug a selected device
//! and check for a recovery on the replacement default. Change an active
//! endpoint's shared-mode format and check that its capture resumes at the
//! new format.
//!
//! After a rebuild, switch that default again within 15 seconds. Repeat for
//! each leg. Confirm capture follows the final endpoint after the cooldown
//! without further notification. Also switch away and back during startup
//! and verify that the same endpoint does not use an extra attempt.
//!
//! With the mic and system mix recording synthetic signals, change outputs
//! and leave the replacement idle before playing its first signal. Inspect
//! both archive tracks. The system gap ends at the replacement's first packet,
//! and the recovered system signal stays aligned with the mic timeline. Repeat
//! with a 30-second interval with no packets. Check both tracks' PCM length,
//! the manifest duration, and the recovered packet position. Check for ring
//! drops and duplicate padding, including during slow archive writes.
//!
//! For driver fault injection, hold startup or teardown past the control-side
//! deadline. Check that model setup stays blocked while the worker owns
//! capture, then succeeds after teardown. On a fatal wait failure, confirm the
//! fault is reported before releasing the injected Stop hang, followed by
//! recovery in the same process.
//! On a sparse-capable volume, compare the allocated PCM size with the
//! logical file length after draining a long gap. Check that the final
//! packet reads at the expected offset and that the gap reads as zeros.
//!
//! After a long idle period, play a distinctive burst and stop immediately.
//! Verify the burst survives the drain and stays at its original offset. Compare
//! the two archives, displayed duration, and transcription end boundary.
//!
//! Stop during startup and immediately after a reopen. Check that the archive
//! keeps pre-Stop PCM, excludes any loopback presentation overhang, and has
//! the same elapsed duration on both tracks. Repeat with a quiet endpoint.
//!
//! Block endpoint activation during a reopen, request Stop, then release
//! activation. Verify the replacement does not start and the archive uses the
//! original Stop boundary. Disable endpoint notifications and verify that a
//! default change still reconciles on the periodic check.
//!
//! Start with the mic unavailable, suspend and resume the machine, and check
//! that the system leg continues draining while the mic gap is written. Check
//! the full elapsed interval and both tracks' sample counts.
//!
//! For the idle check, close every other playback application and run `watch 600`.
//! Check whether the system counter advances with only the silent keepalive
//! running, and whether the watch reports any rebuilds. Use `tone-check` before
//! `smoke`, and compare the tone-window RMS with the quiet-window RMS.
//! Use `smoke 120` with synthetic signals on both legs to qualify the frame-rate
//! estimates and measure alignment error after device changes or sleep.

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("windows_smoke runs only on Windows");
}

#[cfg(target_os = "windows")]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("smoke") => {
            let secs = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(20);
            win::smoke(secs);
        }
        Some("watch") => {
            let secs = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(120);
            win::watch(secs);
        }
        Some("tone") => {
            let secs = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
            win::tone_only(secs);
        }
        Some("tone-check") => win::tone_check(),
        Some(other) => {
            eprintln!(
                "unknown mode {other}; use smoke [secs] | watch <secs> | tone <secs> | tone-check"
            );
        }
    }
}

#[cfg(target_os = "windows")]
mod win {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use fotw_audio::clock::{HostClock, host_ns};
    use fotw_audio::platform::WindowsPlatform;
    use fotw_audio::{
        ActivityCounters, AudioPlatform, AudioTap, CaptureSupervisor, CaptureTimestamp, DeviceId,
        FormatRequest, FrameFlags, FrameSink, OutputActivity, PlatformProbe, SupervisorConfig,
        SystemScope, TapError, TapId,
    };

    const BUCKETS: usize = 64;

    /// Numbers about one leg. Example code: a Mutex on the sink is fine here.
    #[derive(Default, Clone)]
    struct Leg {
        calls: u64,
        frames: u64,
        silent: u64,
        missing_samples: u64,
        disc: u64,
        ts_err: u64,
        nonmono: u64,
        first: Option<CaptureTimestamp>,
        last: Option<CaptureTimestamp>,
        last_frames: u64,
        errors: Vec<String>,
        sumsq: Vec<f64>,
        count: Vec<u64>,
    }

    struct Sink {
        leg: Arc<Mutex<Leg>>,
        /// Set from the format `start()` returns; 1 until then.
        channels: Arc<AtomicU64>,
        t0: u64,
        activity: Option<Arc<ActivityCounters>>,
    }

    impl FrameSink for Sink {
        fn accepts_missing_audio(&self) -> bool {
            true
        }

        fn on_missing_audio(&mut self, samples: u64) {
            self.leg.lock().unwrap().missing_samples += samples;
        }

        fn on_frames(&mut self, pcm: &[f32], ts: CaptureTimestamp, flags: FrameFlags) {
            let frames = pcm.len() as u64 / self.channels.load(Ordering::Relaxed).max(1);
            if let Some(a) = &self.activity {
                a.record(frames, flags.contains(FrameFlags::SILENT));
            }
            let mut l = self.leg.lock().unwrap();
            l.calls += 1;
            l.frames += frames;
            l.silent += u64::from(flags.contains(FrameFlags::SILENT));
            l.disc += u64::from(flags.contains(FrameFlags::DISCONTINUITY));
            l.ts_err += u64::from(flags.contains(FrameFlags::TIMESTAMP_ERROR));
            if let Some(prev) = l.last
                && !ts.is_monotonic_after(&prev)
            {
                l.nonmono += 1;
            }
            if l.first.is_none() {
                l.first = Some(ts);
            }
            l.last = Some(ts);
            l.last_frames = frames;
            let bucket = (ts.host_ns.saturating_sub(self.t0) / 1_000_000_000) as usize;
            if l.sumsq.is_empty() {
                l.sumsq = vec![0.0; BUCKETS];
                l.count = vec![0; BUCKETS];
            }
            if bucket < BUCKETS {
                l.sumsq[bucket] += pcm
                    .iter()
                    .map(|s| f64::from(*s) * f64::from(*s))
                    .sum::<f64>();
                l.count[bucket] += pcm.len() as u64;
            }
        }
        fn on_error(&mut self, e: TapError) {
            self.leg.lock().unwrap().errors.push(e.to_string());
        }
    }

    fn rms(l: &Leg, b: usize) -> f64 {
        if l.count.get(b).copied().unwrap_or(0) == 0 {
            return f64::NAN;
        }
        (l.sumsq[b] / l.count[b] as f64).sqrt()
    }

    fn report(name: &str, l: &Leg, rate_nominal: u32) {
        println!(
            "[{name}] sink_calls={} frames={} silent_calls={} discontinuity_calls={} timestamp_error_calls={} non_monotonic={} errors={:?}",
            l.calls, l.frames, l.silent, l.disc, l.ts_err, l.nonmono, l.errors
        );
        if let (Some(a), Some(b)) = (l.first, l.last) {
            let span = b.host_ns.saturating_sub(a.host_ns) as f64 / 1e9;
            let frames = b.device_frames - a.device_frames;
            println!(
                "[{name}] first_host_s={:.3} host_span_s={span:.3} device_frames_span={frames} measured_rate_hz={:.1} nominal_rate_hz={rate_nominal}",
                a.host_ns as f64 / 1e9,
                if span > 0.0 {
                    frames as f64 / span
                } else {
                    0.0
                }
            );
        }
    }

    pub fn smoke(secs: u64) {
        let plat = WindowsPlatform::new();
        println!("caps: {:?}", plat.caps());
        let mics = plat.mics();
        println!("capture endpoints offered by mics(): {}", mics.len());
        for m in &mics {
            println!(
                "  default={} id_len={} name={}",
                m.is_default,
                m.id.as_str().len(),
                m.name
            );
        }

        let t0 = host_ns();
        let mut legs = Vec::new();
        let mut mic = match plat.open_mic_typed(&DeviceId::new("default"), FormatRequest::any()) {
            Ok(t) => Some(t),
            Err(e) => {
                println!("[mic] open failed: {e}");
                None
            }
        };
        let mut sys = plat
            .open_system_typed(SystemScope::DefaultOutputMix, FormatRequest::any())
            .expect("open system");
        for (name, tap) in [("mic", mic.as_mut()), ("system", Some(&mut sys))] {
            let Some(tap) = tap else { continue };
            let leg = Arc::new(Mutex::new(Leg::default()));
            let fmt_before = tap.format();
            // channels are known only after start; start with a sink that learns them.
            let channels = Arc::new(AtomicU64::new(1));
            let sink = Box::new(Sink {
                leg: leg.clone(),
                channels: channels.clone(),
                t0,
                activity: None,
            });
            match tap.start(sink) {
                Ok(f) => {
                    channels.store(u64::from(f.channels), Ordering::Relaxed);
                    println!(
                        "[{name}] hint={} started format={} authoritative={}",
                        fmt_before,
                        f,
                        tap.format_is_authoritative()
                    );
                }
                Err(e) => println!("[{name}] start failed: {e}"),
            }
            legs.push((name, leg, tap.format().sample_rate_hz));
        }

        let started = Instant::now();
        let tone_from = Duration::from_secs(6);
        let tone_to = Duration::from_secs(12);
        std::thread::sleep(tone_from);
        let tone = tone::play(tone_to - tone_from);
        std::thread::sleep(Duration::from_secs(secs.max(12)).saturating_sub(started.elapsed()));
        if let Err(e) = tone {
            println!("tone: {e}");
        }

        for (name, tap) in [
            ("mic", mic.as_mut().map(|t| t as &mut dyn StatTap)),
            ("system", Some(&mut sys as &mut dyn StatTap)),
        ] {
            let Some(tap) = tap else { continue };
            let s = Instant::now();
            let r = tap.stop_tap();
            println!(
                "[{name}] stop={:?} took_ms={} again={:?}",
                r,
                s.elapsed().as_millis(),
                tap.stop_tap()
            );
            println!("[{name}] backend {:?}", tap.stats_of());
        }
        for (name, leg, rate) in &legs {
            let l = leg.lock().unwrap().clone();
            report(name, &l, *rate);
            let per_s: Vec<String> = (0..21).map(|b| format!("{:.5}", rms(&l, b))).collect();
            println!("[{name}] rms_per_second(t0=open) {}", per_s.join(" "));
        }
        println!(
            "tone window: seconds 6..12 after t0 (plus engine latency); quiet: 0..6 and 12..20"
        );
    }

    trait StatTap {
        fn stop_tap(&mut self) -> Result<(), TapError>;
        fn stats_of(&self) -> fotw_audio::platform::windows::CaptureStats;
    }
    impl StatTap for fotw_audio::platform::windows::WasapiTap {
        fn stop_tap(&mut self) -> Result<(), TapError> {
            AudioTap::stop(self)
        }
        fn stats_of(&self) -> fotw_audio::platform::windows::CaptureStats {
            self.stats()
        }
    }

    /// Say what the tone would write to the default output, playing nothing.
    pub fn tone_check() {
        match fotw_audio::platform::windows::tone::check() {
            Ok(what) => println!("tone would play: {what}"),
            Err(e) => println!("{e}"),
        }
    }

    /// Play only the quiet synthetic tone, e.g. while `fotwd record` runs.
    pub fn tone_only(secs: u64) {
        match tone::play(Duration::from_secs(secs)) {
            Ok(()) => println!("tone played for {secs} s"),
            Err(e) => println!("tone: {e}"),
        }
    }

    pub fn watch(secs: u64) {
        let plat = Arc::new(WindowsPlatform::new());
        let events = plat.events();
        let clock = Arc::new(HostClock);
        let t0 = host_ns();
        let mut legs = Vec::new();
        for (name, is_mic) in [("mic", true), ("system", false)] {
            let leg = Arc::new(Mutex::new(Leg::default()));
            let counters = Arc::new(ActivityCounters::new());
            let p = plat.clone();
            let open = move || -> Result<Box<dyn AudioTap>, TapError> {
                if is_mic {
                    p.open_mic(&DeviceId::new("default"), FormatRequest::any())
                } else {
                    p.open_system(SystemScope::DefaultOutputMix, FormatRequest::any())
                }
            };
            let channels = Arc::new(AtomicU64::new(1));
            let (l2, c2, ch2) = (leg.clone(), counters.clone(), channels.clone());
            let make_sink = move || -> Box<dyn FrameSink> {
                Box::new(Sink {
                    leg: l2.clone(),
                    channels: ch2.clone(),
                    t0,
                    activity: Some(c2.clone()),
                })
            };
            let config = if is_mic {
                SupervisorConfig {
                    id: TapId::mic("default"),
                    ..SupervisorConfig::default()
                }
            } else {
                SupervisorConfig::system_mix(&plat.caps())
            };
            let mut sup = CaptureSupervisor::new(config, clock.clone(), open, make_sink);
            if !is_mic {
                sup = sup.with_endpoint_binding(&plat.caps());
            }
            let watch = sup.watch_devices(&*plat);
            println!(
                "[{name}] watch_devices: {}",
                if watch.is_ok() { "ok" } else { "failed" }
            );
            match sup.start() {
                Ok(f) => {
                    channels.store(u64::from(f.channels), Ordering::Relaxed);
                    println!("[{name}] supervised start format={f}");
                }
                Err(e) => println!("[{name}] supervised start failed: {e}"),
            }
            legs.push((name, sup, counters, leg, watch));
        }
        let start = Instant::now();
        let mut next = Duration::from_secs(1);
        while start.elapsed() < Duration::from_secs(secs) {
            for (name, sup, counters, _, _) in &mut legs {
                let activity = counters.snapshot();
                let outcome = if *name == "system" {
                    sup.poll(activity, &PlatformProbe(&*plat))
                } else {
                    sup.poll(activity, &OutputActivity::Unknown)
                };
                for ev in sup.drain_events() {
                    println!(
                        "t={:.1}s [{name}] health {:?} (outcome {:?})",
                        start.elapsed().as_secs_f64(),
                        ev,
                        outcome
                    );
                }
            }
            while let Ok(ev) = events.try_recv() {
                println!(
                    "t={:.1}s platform event {ev:?}",
                    start.elapsed().as_secs_f64()
                );
            }
            if start.elapsed() >= next {
                let line: Vec<String> = legs
                    .iter()
                    .map(|(n, _, c, l, _)| {
                        let a = c.snapshot();
                        let l = l.lock().unwrap();
                        format!(
                            "{n}: buffers={} frames={} silent={} missing_samples={} disc={} ts_err={} errors={}",
                            a.buffers,
                            a.frames,
                            a.silent_buffers,
                            l.missing_samples,
                            l.disc,
                            l.ts_err,
                            l.errors.len()
                        )
                    })
                    .collect();
                println!(
                    "t={:.0}s {}",
                    start.elapsed().as_secs_f64(),
                    line.join(" | ")
                );
                next += Duration::from_secs(1);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        for (name, mut sup, _, _, _) in legs {
            println!("[{name}] stop={:?}", sup.stop());
        }
    }

    /// The smoke test's own tone: the backend's tone, which plays only on a
    /// mix format it writes exactly, at a hard-limited -40 dBFS peak.
    mod tone {
        use std::time::Duration;

        pub fn play(dur: Duration) -> Result<(), String> {
            let what = fotw_audio::platform::windows::tone::play(dur)?;
            println!("tone: {what}");
            Ok(())
        }
    }
}
