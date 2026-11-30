//! One WASAPI capture stream per tap: the microphone, or endpoint loopback of
//! the default output.
//!
//! # Ownership and threads
//!
//! Every native object a tap uses — the enumerator, the device, the
//! `IAudioClient`s, the capture and render services, the event handle, the
//! session-event registration — is created, used and released on **one
//! dedicated capture thread** that enters the COM MTA first and leaves it
//! last. Nothing native crosses a thread, so [`WasapiTap`] is `Send` with no
//! `unsafe impl`, and the `GetBuffer`/`ReleaseBuffer` same-thread rule holds by
//! construction. The sink is moved onto that thread too, so delivery needs no
//! lock at all.
//!
//! The thread is event-driven: `IAudioClient::SetEventHandle` plus a
//! `WaitForSingleObject` bounded at [`WAIT_MS`]. The bound matters twice: it
//! is how `stop()` is noticed, and it keeps capture working where loopback
//! events are not delivered (Windows releases before 10 1703) because every wakeup drains whatever is queued, event or
//! not. Each wakeup reads at most [`MAX_PACKETS_PER_WAKE`] packets.
//!
//! On the capture thread, inside the loop, there is no allocation, no lock,
//! no logging and no file I/O: scratch buffers are sized at open time, the
//! counters are relaxed atomics, and errors leave the loop as plain `HRESULT`
//! integers that become [`TapError`]s after the capture loop has exited.
//!
//! # Why the system tap plays silence (the keepalive)
//!
//! Endpoint loopback is fed by the render engine, and the engine only runs an
//! endpoint while some render stream on it is active. With nothing playing,
//! documentation is silent and hardware reports agree that loopback delivers
//! *no packets at all*. Without samples during quiet stretches, the archive
//! may fall behind the mic leg.
//!
//! The seam has no way to say "idle, the timeline continues": a padded buffer
//! can only be marked `SILENT`, which is also what recorded silence looks
//! like. So rather than inventing samples from the wall clock, the system tap
//! opens a second, **render** stream on the same endpoint and keeps it filled
//! with buffers released as `AUDCLNT_BUFFERFLAGS_SILENT` (digital zeros; it
//! adds nothing audible to the mix). That keeps the engine running so
//! loopback can continue to deliver packets through quiet stretches.
//! Costs, stated honestly: while recording, Fly appears as an audio session
//! in the volume mixer and the endpoint counts as in use (which can hold off
//! idle sleep). The keepalive is required: a system tap that cannot open it
//! fails to start because it cannot maintain that timeline.
//!
//! What has and has not been seen: with another application's render session
//! open on the endpoint, loopback delivered a packet every 10 ms through tone
//! and silence with the keepalive running. With *no* other session, so that
//! the keepalive alone is what holds the engine, it has not been observed.
//! Until it is, `PlatformCaps::emits_silence_when_idle` says `false`, the
//! safe value (see `windows/mod.rs`).
//!
//! The packet clock reports missing frames before the next packet. For
//! loopback, corroborated host timestamps cover pauses during which the
//! device position barely advances. Recording sinks queue the full span in
//! sample units. Sinks requiring PCM callbacks have a bounded fallback.
//!
//! Sinks that accept silence spans can count them separately from captured
//! buffers. Other sinks receive padding as zeros flagged
//! `SILENT | DISCONTINUITY`. Both paths count it in
//! [`CaptureStats::padded_frames`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ::windows::Win32::Foundation::{GetLastError, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use ::windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AudioSessionDisconnectReason, AudioSessionState,
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IAudioSessionControl,
    IAudioSessionEvents, IAudioSessionEvents_Impl, IMMDevice, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    eConsole, eRender,
};
use ::windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use ::windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use ::windows::Win32::System::Com::CLSCTX_ALL;
use ::windows::Win32::System::Threading::WaitForSingleObject;
use ::windows::core::{BOOL, GUID, PCWSTR};
use windows_core::implement;

use super::com::{Apartment, CoTaskMem, Event, Mmcss, code, qpc_ns};
use super::devices;
use crate::clock;
use crate::error::{CleanupState, TapError};
use crate::events::EventBus;
use crate::format::{FormatRequest, SampleFormat, StreamFormat};
use crate::frames::FrameSink;
use crate::ids::{DeviceId, TapId};
use crate::platform::wasapi_core::{
    self, CaptureCounters, CaptureStats, ClockBridge, Delivery, DisconnectReason, Encoding, Layout,
    PacketBytes, PacketClock, PacketMeta, PendingStart, RawMixFormat, RunFault, Signalled,
    StartWait, SubFormat, WAVE_FORMAT_EXTENSIBLE,
};

/// Bounded wait per wakeup, in milliseconds.
pub(super) const WAIT_MS: u32 = 100;
/// Packets drained per wakeup before going round again.
pub(super) const MAX_PACKETS_PER_WAKE: u32 = 64;
/// Shared-mode buffer requested from the engine (100 ns units): 200 ms.
const BUFFER_HNS: i64 = 2_000_000;
/// Keepalive render buffer (100 ns units): 200 ms.
const KEEPALIVE_HNS: i64 = 2_000_000;
/// How long `start()` waits for the capture thread to open and start.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `stop()` waits for the capture thread to finish.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Which stream a tap opens.
#[derive(Debug, Clone)]
pub(super) enum Leg {
    Mic,
    Loopback,
}

impl Leg {
    fn reserve_start(&self) -> Result<PendingStart, TapError> {
        static MIC: AtomicBool = AtomicBool::new(false);
        static LOOPBACK: AtomicBool = AtomicBool::new(false);

        PendingStart::acquire(match self {
            Self::Mic => &MIC,
            Self::Loopback => &LOOPBACK,
        })
    }
}

/// A WASAPI capture stream behind the seam.
pub struct WasapiTap {
    id: TapId,
    leg: Leg,
    hint: StreamFormat,
    worker: Worker,
    counters: Arc<CaptureCounters>,
    bus: Arc<EventBus>,
}

enum Worker {
    Idle,
    Running(Running),
    /// Start or Stop reached its deadline. The thread still owns its lease
    /// and resources. The control side may reap it as soon as it exits.
    CleanupPending(JoinHandle<()>),
}

struct Running {
    format: StreamFormat,
    endpoint: DeviceId,
    stop: Arc<AtomicBool>,
    format_changed: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl std::fmt::Debug for WasapiTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasapiTap")
            .field("id", &self.id)
            .field("running", &self.running().is_some())
            .finish()
    }
}

impl WasapiTap {
    pub(super) fn new(id: TapId, leg: Leg, hint: FormatRequest, bus: Arc<EventBus>) -> Self {
        let channels = if matches!(leg, Leg::Loopback) { 2 } else { 1 };
        Self {
            id,
            leg,
            hint: hint.resolve(StreamFormat::new(48_000, channels, SampleFormat::F32)),
            worker: Worker::Idle,
            counters: Arc::new(CaptureCounters::default()),
            bus,
        }
    }

    /// What the device has done so far on this tap (all starts).
    #[must_use]
    pub fn stats(&self) -> CaptureStats {
        self.counters.snapshot()
    }

    /// Whether the capture thread is still running.
    #[must_use]
    pub fn is_capturing(&self) -> bool {
        self.running().is_some_and(|r| !r.thread.is_finished())
    }

    fn running(&self) -> Option<&Running> {
        if let Worker::Running(running) = &self.worker {
            Some(running)
        } else {
            None
        }
    }

    fn confirm_cleanup(&mut self) -> Result<(), TapError> {
        if let Worker::CleanupPending(thread) = &self.worker
            && !wait_finished(thread, STOP_TIMEOUT)
        {
            return Err(TapError::Cleanup {
                state: CleanupState::Unconfirmed,
                message: "the previous capture thread has not exited".into(),
            });
        }
        self.reap_cleanup();
        Ok(())
    }

    fn reap_cleanup(&mut self) -> bool {
        let Worker::CleanupPending(thread) = &self.worker else {
            return matches!(self.worker, Worker::Idle);
        };
        if !thread.is_finished() {
            return false;
        }
        if let Worker::CleanupPending(thread) = std::mem::replace(&mut self.worker, Worker::Idle) {
            let _ = thread.join();
        }
        true
    }
}

fn wait_finished(thread: &JoinHandle<()>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !thread.is_finished() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

impl Drop for WasapiTap {
    fn drop(&mut self) {
        let _ = crate::tap::AudioTap::stop(self);
    }
}

impl crate::tap::AudioTap for WasapiTap {
    fn id(&self) -> &TapId {
        &self.id
    }

    fn format(&self) -> StreamFormat {
        self.running().map_or(self.hint, |r| r.format)
    }

    fn format_is_authoritative(&self) -> bool {
        self.running()
            .is_some_and(|r| !r.format_changed.load(Ordering::Acquire))
    }

    fn endpoint_id(&self) -> Option<&DeviceId> {
        self.running().map(|running| &running.endpoint)
    }

    fn resolve_default_endpoint(&self) -> Result<Option<DeviceId>, TapError> {
        let (leg, id) = (self.leg.clone(), self.id.clone());
        let purpose = match leg {
            Leg::Mic => super::super::query::QueryPurpose::CaptureRoute,
            Leg::Loopback => super::super::query::QueryPurpose::RenderRoute,
        };
        super::com::on_com_thread(purpose, Duration::from_millis(100), move || {
            let device = leg.resolve(&id)?;
            devices::device_id(&device).map(DeviceId::new).map(Some)
        })
    }

    fn poll_cleanup(&mut self) -> Option<bool> {
        Some(self.reap_cleanup())
    }

    fn start(&mut self, sink: Box<dyn FrameSink>) -> Result<StreamFormat, TapError> {
        if self.running().is_some() {
            return Err(TapError::AlreadyRunning);
        }
        self.confirm_cleanup()?;
        let pending = self.leg.reserve_start()?;
        // Fix the host-clock epoch on the control thread, before any packet.
        let _ = clock::host_ns();

        let stop = Arc::new(AtomicBool::new(false));
        let format_changed = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::sync_channel(0);
        let job = Job {
            id: self.id.clone(),
            leg: self.leg.clone(),
            sink,
            stop: stop.clone(),
            format_changed: format_changed.clone(),
            counters: self.counters.clone(),
            bus: self.bus.clone(),
            ready: ready_tx,
            _lease: pending,
        };
        let name = if matches!(self.leg, Leg::Loopback) {
            "fotw-wasapi-system"
        } else {
            "fotw-wasapi-mic"
        };
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || job.run())
            .map_err(|e| TapError::io("spawning the WASAPI capture thread", e))?;
        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok((format, endpoint))) => {
                self.worker = Worker::Running(Running {
                    format,
                    endpoint,
                    stop,
                    format_changed,
                    thread,
                });
                Ok(format)
            }
            Ok(Err(error)) => {
                // The thread reports and then returns; confirm it.
                stop.store(true, Ordering::Release);
                if wait_finished(&thread, STOP_TIMEOUT) {
                    let _ = thread.join();
                } else {
                    self.worker = Worker::CleanupPending(thread);
                }
                if matches!(self.worker, Worker::CleanupPending(_)) {
                    Err(TapError::Cleanup {
                        state: CleanupState::Unconfirmed,
                        message: error.to_string(),
                    })
                } else {
                    Err(error)
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // The thread ended without a word (a panic while opening): it
                // has finished, so joining is immediate and yields the reason.
                let ended = thread.join().map_err(|p| wasapi_core::panic_message(&*p));
                Err(wasapi_core::start_failure(StartWait::Disconnected(ended)))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                stop.store(true, Ordering::Release);
                self.worker = Worker::CleanupPending(thread);
                Err(wasapi_core::start_failure(StartWait::TimedOut))
            }
        }
    }

    fn owns_sink_through_cleanup(&self) -> bool {
        true
    }

    fn stop(&mut self) -> Result<(), TapError> {
        if self.request_stop().is_ok() {
            Ok(())
        } else {
            self.confirm_cleanup()
        }
    }

    fn request_stop(&mut self) -> Result<(), TapError> {
        if matches!(self.worker, Worker::Running(_))
            && let Worker::Running(running) = std::mem::replace(&mut self.worker, Worker::Idle)
        {
            running.stop.store(true, Ordering::Release);
            self.worker = Worker::CleanupPending(running.thread);
        }
        if self.reap_cleanup() {
            Ok(())
        } else {
            Err(TapError::Cleanup {
                state: CleanupState::Unconfirmed,
                message: "the capture worker is still releasing the previous stream".into(),
            })
        }
    }
}

// ------------------------------------------------------------ the thread

struct Job {
    id: TapId,
    leg: Leg,
    sink: Box<dyn FrameSink>,
    stop: Arc<AtomicBool>,
    format_changed: Arc<AtomicBool>,
    counters: Arc<CaptureCounters>,
    bus: Arc<EventBus>,
    ready: mpsc::SyncSender<Result<(StreamFormat, DeviceId), TapError>>,
    _lease: PendingStart,
}

/// Why the capture loop ended.
enum Exit {
    Stopped,
    Invalidated,
    /// The device position jumped past what padding may cover.
    Outage,
    /// The loop unwound: a panic in the sink (or, by a bug, in the core).
    Panicked(String),
    WaitFailed(u32),
    Fatal(i32),
}

impl Job {
    fn run(mut self) {
        // Declared first, so it is dropped last: every COM object below is
        // released inside the apartment that created it.
        let _apartment = match Apartment::enter_mta() {
            Ok(a) => a,
            Err(e) => {
                let _ = self.ready.send(Err(e));
                return;
            }
        };
        let cancelled = || self.stop.load(Ordering::Acquire) || self.sink.is_cancelled();
        let mut stream = match wasapi_core::open_and_start(
            cancelled,
            || Stream::open(&self.leg, &self.id),
            |stream| stream.start(&self.id, cancelled),
        ) {
            Ok(Some(s)) => s,
            Ok(None) => return,
            Err(e) => {
                let _ = self.ready.send(Err(e));
                return;
            }
        };
        if !wasapi_core::accept_start(
            cancelled,
            &self.ready,
            (stream.format, stream.endpoint.clone()),
        ) {
            stream.stop_native();
            return;
        }
        let mmcss = Mmcss::register();
        let _ = mmcss.registered();
        if self.sink.accepts_missing_audio() {
            self.sink.on_missing_audio(0);
        }

        // Sink callbacks run after packet release. Publish failures before
        // native Stop, which may stall even after the capture loop has exited.
        let exit =
            wasapi_core::catch_panic(|| stream.run(&mut *self.sink, &self.stop, &self.counters))
                .unwrap_or_else(Exit::Panicked);
        wasapi_core::finish_worker(
            || stream.stop_native(),
            || {
                // The capture loop has exited. Publishing an error may allocate.
                match exit {
                    Exit::Stopped => {}
                    Exit::Invalidated => {
                        let reason = stream.disconnect_reason();
                        if reason == DisconnectReason::FormatChanged {
                            self.format_changed.store(true, Ordering::Release);
                        }
                        self.bus
                            .emit(wasapi_core::invalidation_event(&self.id, reason));
                        self.sink
                            .on_error(wasapi_core::invalidation_error(&self.id, reason));
                    }
                    Exit::Outage => {
                        // The stream's timeline is broken: report it the way an
                        // unplug is reported, so the supervisor rebuilds and the leg
                        // is re-anchored instead of running on shifted.
                        self.bus
                            .emit(crate::PlatformEvent::DeviceInvalidated(self.id.clone()));
                        self.sink
                            .on_error(TapError::DeviceInvalidated(self.id.clone()));
                    }
                    Exit::Panicked(message) => {
                        wasapi_core::report_panic(&mut *self.sink, &self.id, &message);
                    }
                    Exit::WaitFailed(error) => {
                        self.sink.on_error(TapError::CaptureWorkerStopped(format!(
                            "audio capture wait on {} failed (system error {error}, 0x{error:08X})",
                            self.id
                        )));
                    }
                    Exit::Fatal(hr) => {
                        self.sink.on_error(TapError::CaptureWorkerStopped(format!(
                            "audio capture on {} failed (0x{:08X})",
                            self.id, hr as u32
                        )));
                    }
                }
            },
        );
        drop(stream);
    }
}

/// Session notifications for one stream: only the disconnect reason matters,
/// because it is the one thing that tells a format change apart from an
/// unplug when the stream later fails with `AUDCLNT_E_DEVICE_INVALIDATED`.
#[implement(IAudioSessionEvents)]
struct SessionWatch {
    reason: Arc<AtomicU8>,
}

impl IAudioSessionEvents_Impl for SessionWatch_Impl {
    fn OnDisplayNameChanged(&self, _: &PCWSTR, _: *const GUID) -> ::windows::core::Result<()> {
        Ok(())
    }
    fn OnIconPathChanged(&self, _: &PCWSTR, _: *const GUID) -> ::windows::core::Result<()> {
        Ok(())
    }
    fn OnSimpleVolumeChanged(
        &self,
        _: f32,
        _: BOOL,
        _: *const GUID,
    ) -> ::windows::core::Result<()> {
        Ok(())
    }
    fn OnChannelVolumeChanged(
        &self,
        _: u32,
        _: *const f32,
        _: u32,
        _: *const GUID,
    ) -> ::windows::core::Result<()> {
        Ok(())
    }
    fn OnGroupingParamChanged(
        &self,
        _: *const GUID,
        _: *const GUID,
    ) -> ::windows::core::Result<()> {
        Ok(())
    }
    fn OnStateChanged(&self, _: AudioSessionState) -> ::windows::core::Result<()> {
        Ok(())
    }
    fn OnSessionDisconnected(
        &self,
        reason: AudioSessionDisconnectReason,
    ) -> ::windows::core::Result<()> {
        // A notification thread that must not block: one atomic store.
        self.reason.store(
            DisconnectReason::from_native(reason.0).to_u8(),
            Ordering::Release,
        );
        Ok(())
    }
}

struct SessionRegistration {
    control: IAudioSessionControl,
    events: IAudioSessionEvents,
}

impl Drop for SessionRegistration {
    fn drop(&mut self) {
        // SAFETY: unregisters the exact interface registered in Stream::open,
        // on the same thread, outside any callback.
        let _ = unsafe {
            self.control
                .UnregisterAudioSessionNotification(&self.events)
        };
    }
}

/// The silent render stream that keeps a loopback endpoint running.
struct Keepalive {
    client: IAudioClient,
    render: IAudioRenderClient,
    frames: u32,
}

impl Keepalive {
    fn open(
        device: &IMMDevice,
        format: *const WAVEFORMATEX,
        tap: &TapId,
    ) -> Result<Self, TapError> {
        let err = |e: ::windows::core::Error| {
            wasapi_core::open_error(code(&e), "system audio keepalive", tap, None)
        };
        // SAFETY: plain COM activation on a live device.
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(err)?;
        // SAFETY: `format` is the live mix format of this same endpoint.
        unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, KEEPALIVE_HNS, 0, format, None) }
            .map_err(err)?;
        // SAFETY: plain COM calls on an initialised client.
        let frames = unsafe { client.GetBufferSize() }.map_err(err)?;
        // SAFETY: as above.
        let render: IAudioRenderClient = unsafe { client.GetService() }.map_err(err)?;
        let keepalive = Self {
            client,
            render,
            frames,
        };
        // Prefill so the stream starts with a full buffer of silence.
        keepalive.top_up(None).map_err(|hr| {
            wasapi_core::open_error(hr, "system audio keepalive prefill", tap, None)
        })?;
        Ok(keepalive)
    }

    /// Fill whatever the engine has consumed with buffers marked silent.
    /// The bytes are never written: `AUDCLNT_BUFFERFLAGS_SILENT` tells the
    /// engine to treat them as zeros.
    fn top_up(&self, counters: Option<&CaptureCounters>) -> Result<(), i32> {
        // SAFETY: plain COM call on an initialised render client.
        let padding = unsafe { self.client.GetCurrentPadding() }.map_err(|e| code(&e))?;
        let available = self.frames.saturating_sub(padding);
        if available == 0 {
            return Ok(());
        }
        // SAFETY: requests no more than the free space just measured; the
        // buffer is released immediately below, on this thread.
        unsafe { self.render.GetBuffer(available) }.map_err(|e| code(&e))?;
        // SAFETY: releases exactly the frames obtained above.
        unsafe {
            self.render
                .ReleaseBuffer(available, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
        }
        .map_err(|e| code(&e))?;
        if let Some(c) = counters {
            CaptureCounters::add(&c.keepalive_frames, u64::from(available));
        }
        Ok(())
    }
}

/// Everything native for one started stream. Field order is drop order:
/// the session registration and services go before the client, and the
/// event handle outlives the client that signals it ([`Signalled`] owns the
/// two together, during construction as well).
struct Stream {
    endpoint: DeviceId,
    format: StreamFormat,
    encoding: Encoding,
    block_align: usize,
    /// The engine's buffer, in frames: no packet is longer.
    buffer_frames: u32,
    clock: PacketClock,
    packet_bytes: Vec<u8>,
    scratch: Vec<f32>,
    reason: Arc<AtomicU8>,
    session: Option<SessionRegistration>,
    keepalive: Option<Keepalive>,
    capture: IAudioCaptureClient,
    stream: Signalled<IAudioClient, Event>,
}

/// Copy the fields of a native mix format the core needs.
///
/// # Safety
/// `p` must point at a valid `WAVEFORMATEX` (and, when its tag says so, a
/// `WAVEFORMATEXTENSIBLE`) — which is what `GetMixFormat` returns.
pub(super) unsafe fn read_mix_format(p: *const WAVEFORMATEX) -> RawMixFormat {
    // SAFETY: per the function contract. The structs are packed, so they are
    // read unaligned and copied before any field is touched.
    let base = unsafe { std::ptr::read_unaligned(p) };
    let (mut valid_bits, mut sub_format) = (None, None);
    if base.wFormatTag == WAVE_FORMAT_EXTENSIBLE && base.cbSize >= 22 {
        // SAFETY: the tag and cbSize say the extensible tail is present.
        let ext = unsafe { std::ptr::read_unaligned(p.cast::<WAVEFORMATEXTENSIBLE>()) };
        // SAFETY: reading a u16 out of a copied union; every variant is a u16.
        valid_bits = Some(unsafe { ext.Samples.wValidBitsPerSample });
        let sub = ext.SubFormat;
        sub_format = Some(if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            SubFormat::Float
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            SubFormat::Pcm
        } else {
            SubFormat::Other
        });
    }
    RawMixFormat {
        tag: base.wFormatTag,
        channels: base.nChannels,
        sample_rate: base.nSamplesPerSec,
        bits_per_sample: base.wBitsPerSample,
        block_align: base.nBlockAlign,
        valid_bits,
        sub_format,
    }
}

impl Leg {
    fn resolve(&self, tap: &TapId) -> Result<IMMDevice, TapError> {
        let en = devices::enumerator()?;
        match self {
            Self::Mic => devices::resolve_mic(&en, tap),
            // SAFETY: plain COM call on a live enumerator.
            Self::Loopback => {
                unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|e| {
                    if code(&e) == wasapi_core::E_NOTFOUND {
                        TapError::DeviceNotFound(DeviceId::new("default output"))
                    } else {
                        wasapi_core::open_error(code(&e), "default output", tap, None)
                    }
                })
            }
        }
    }
}

impl Stream {
    fn open(leg: &Leg, tap: &TapId) -> Result<Self, TapError> {
        let device = leg.resolve(tap)?;
        let endpoint = DeviceId::new(devices::device_id(&device)?);
        let what = if matches!(leg, Leg::Loopback) {
            "system audio loopback"
        } else {
            "microphone"
        };
        let err = |e: ::windows::core::Error| wasapi_core::open_error(code(&e), what, tap, None);

        // SAFETY: plain COM activation on a live device.
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(err)?;
        // SAFETY: GetMixFormat returns a CoTaskMem block, owned by `mix`.
        let mix = CoTaskMem(unsafe { client.GetMixFormat() }.map_err(err)?);
        // SAFETY: `mix` is the live, non-null result of GetMixFormat.
        let raw = unsafe { read_mix_format(mix.0) };
        let (format, encoding) = wasapi_core::decode_mix_format(&raw)?;

        let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        if matches!(leg, Leg::Loopback) {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        // SAFETY: shared mode with the engine's own mix format, which needs no
        // conversion; `mix` stays alive across the call.
        unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_HNS, 0, mix.0, None) }
            .map_err(err)?;
        // From here the client and its event are owned together: whatever
        // fails below, the client is released before the event is closed.
        let stream = Signalled::register(client, Event::auto_reset()?, |client, event| {
            // SAFETY: `Signalled` drops the client before the event, on every
            // path, so the handle outlives every use the client makes of it.
            unsafe { client.SetEventHandle(event.0) }
        })
        .map_err(err)?;
        let client = stream.client();
        // SAFETY: plain COM calls on an initialised client.
        let capture: IAudioCaptureClient = unsafe { client.GetService() }.map_err(err)?;
        // SAFETY: as above.
        let buffer_frames = unsafe { client.GetBufferSize() }.map_err(err)?;

        let reason = Arc::new(AtomicU8::new(DisconnectReason::None.to_u8()));
        // Best effort: without it an invalidation is still reported, just not
        // told apart from a format change.
        let session = (|| {
            // SAFETY: plain COM calls on an initialised client.
            let control: IAudioSessionControl = unsafe { client.GetService() }.ok()?;
            let events: IAudioSessionEvents = SessionWatch {
                reason: reason.clone(),
            }
            .into();
            // SAFETY: registers a live interface; unregistered on drop.
            unsafe { control.RegisterAudioSessionNotification(&events) }.ok()?;
            Some(SessionRegistration { control, events })
        })();

        let keepalive = match leg {
            Leg::Loopback => Some(Keepalive::open(&device, mix.0, tap)?),
            Leg::Mic => None,
        };

        // A whole engine buffer per sink call; larger packets are chunked.
        // Checked before anything is allocated from it.
        let samples = wasapi_core::scratch_samples(buffer_frames, format)?;
        let block_align = usize::from(raw.block_align);
        let packet_capacity = wasapi_core::packet_len(buffer_frames, buffer_frames, block_align)
            .ok_or_else(|| {
                TapError::platform("the audio engine's packet does not fit in memory")
            })?;
        Ok(Self {
            endpoint,
            format,
            encoding,
            block_align,
            buffer_frames,
            clock: if matches!(leg, Leg::Loopback) {
                PacketClock::loopback(format.sample_rate_hz)
            } else {
                PacketClock::new(format.sample_rate_hz)
            },
            packet_bytes: vec![0; packet_capacity],
            scratch: vec![0.0; samples],
            reason,
            session,
            keepalive,
            capture,
            stream,
        })
    }

    fn start(&self, tap: &TapId, cancelled: impl Fn() -> bool) -> Result<(), TapError> {
        // The deadline may pass between either final stop load and its native
        // call, or while the call runs. The caller can request cancellation
        // but cannot revoke a call at that boundary. The worker stops any
        // started clients without delivering samples unless startup was
        // accepted. A native call that never returns keeps the slot reserved
        // for this leg until process exit.
        if cancelled() {
            return Ok(());
        }
        if let Some(k) = &self.keepalive {
            // SAFETY: plain COM call on an initialised, prefilled client.
            unsafe { k.client.Start() }.map_err(|e| {
                wasapi_core::open_error(code(&e), "system audio keepalive start", tap, None)
            })?;
        }
        if cancelled() {
            return Ok(());
        }
        // SAFETY: plain COM call on an initialised client.
        unsafe { self.stream.client().Start() }
            .map_err(|e| wasapi_core::open_error(code(&e), "capture start", tap, None))
    }

    fn stop_native(&self) {
        // SAFETY: plain COM calls; stopping an already-dead stream just fails.
        let _ = unsafe { self.stream.client().Stop() };
        if let Some(k) = &self.keepalive {
            // SAFETY: as above.
            let _ = unsafe { k.client.Stop() };
        }
    }

    /// The session's disconnect reason, waiting briefly for it: the session
    /// callback can land a moment after the call that failed.
    fn disconnect_reason(&self) -> DisconnectReason {
        let deadline = Instant::now() + Duration::from_millis(100);
        loop {
            let r = self.signalled_disconnect();
            if r != DisconnectReason::None || self.session.is_none() || Instant::now() >= deadline {
                return r;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn signalled_disconnect(&self) -> DisconnectReason {
        DisconnectReason::from_u8(self.reason.load(Ordering::Acquire))
    }

    fn bridge() -> ClockBridge {
        let host_before = clock::host_ns();
        let qpc = qpc_ns();
        let host_after = clock::host_ns();
        ClockBridge {
            host_before,
            qpc_ns: qpc,
            host_after,
        }
    }

    fn run(&mut self, sink: &mut dyn FrameSink, stop: &AtomicBool, c: &CaptureCounters) -> Exit {
        let mut skip_wait = false;
        loop {
            if stop.load(Ordering::Acquire) || sink.is_cancelled() {
                return Exit::Stopped;
            }
            if self.signalled_disconnect() != DisconnectReason::None {
                return Exit::Invalidated;
            }
            if !skip_wait {
                // SAFETY: a live event handle owned by self.
                let woke = unsafe { WaitForSingleObject(self.stream.event().0, WAIT_MS) };
                if woke == WAIT_TIMEOUT {
                    CaptureCounters::add(&c.wait_timeouts, 1);
                } else if woke == WAIT_FAILED {
                    // SAFETY: read this thread's error immediately after the failed wait.
                    return Exit::WaitFailed(unsafe { GetLastError() }.0);
                } else if woke != WAIT_OBJECT_0 {
                    return Exit::Fatal(woke.0 as i32);
                }
            }
            skip_wait = false;
            if let Some(k) = &self.keepalive
                && let Err(hr) = k.top_up(Some(c))
            {
                match wasapi_core::classify_run_error(hr) {
                    RunFault::Retry => CaptureCounters::add(&c.retries, 1),
                    RunFault::Invalidated => return Exit::Invalidated,
                    RunFault::Fatal => return Exit::Fatal(hr),
                }
            }
            let bridge = Self::bridge();
            let mut read = 0;
            loop {
                if stop.load(Ordering::Acquire) || sink.is_cancelled() {
                    return Exit::Stopped;
                }
                if read == MAX_PACKETS_PER_WAKE {
                    // More may be queued; go round without waiting.
                    skip_wait = true;
                    break;
                }
                match self.read_packet(sink, bridge, c) {
                    Ok(Some(Delivery::Outage)) => return Exit::Outage,
                    Ok(Some(_)) => read += 1,
                    Ok(None) => break,
                    Err(hr) => match wasapi_core::classify_run_error(hr) {
                        RunFault::Retry => {
                            CaptureCounters::add(&c.retries, 1);
                            break;
                        }
                        RunFault::Invalidated => return Exit::Invalidated,
                        RunFault::Fatal => return Exit::Fatal(hr),
                    },
                }
            }
            if read == 0 {
                CaptureCounters::add(&c.empty_wakeups, 1);
            }
        }
    }

    /// Read, release and deliver one packet. `Ok(None)` is
    /// `AUDCLNT_S_BUFFER_EMPTY`: nothing has happened yet — not silence, and
    /// nothing is delivered for it.
    fn read_packet(
        &mut self,
        sink: &mut dyn FrameSink,
        bridge: ClockBridge,
        c: &CaptureCounters,
    ) -> Result<Option<Delivery>, i32> {
        let mut data: *mut u8 = std::ptr::null_mut();
        let mut frames = 0u32;
        let mut native_flags = 0u32;
        let mut position = 0u64;
        let mut qpc = 0u64;
        // SAFETY: every out-pointer is a live local; GetBuffer and the
        // ReleaseBuffer below alternate on this one thread.
        unsafe {
            self.capture.GetBuffer(
                &mut data,
                &mut frames,
                &mut native_flags,
                Some(&mut position),
                Some(&mut qpc),
            )
        }
        .map_err(|e| code(&e))?;
        if frames == 0 {
            return Ok(None);
        }
        let meta = PacketMeta {
            frames,
            native_flags,
            device_position: position,
            qpc_100ns: qpc,
        };
        let bytes = if native_flags & wasapi_core::AUDCLNT_SILENT != 0 {
            // "Treat all of the data in the packet as silence": nothing is
            // read, so no slice is made over it.
            PacketBytes::Silent
        } else if data.is_null() {
            // Not a documented outcome for a shared stream. The core drops
            // it, so the next packet's position gap is padded.
            PacketBytes::Null
        } else if let Some(len) =
            wasapi_core::packet_len(frames, self.buffer_frames, self.block_align)
        {
            // SAFETY: GetBuffer returned a non-empty packet: `data` points at
            // `frames * nBlockAlign` bytes, valid until ReleaseBuffer below;
            // `len` is that product, checked, within the engine's buffer and
            // within isize::MAX.
            PacketBytes::Data(unsafe { std::slice::from_raw_parts(data, len) })
        } else {
            // A packet longer than the engine's own buffer cannot be read
            // safely. Give it back and end the stream; the supervisor
            // rebuilds it.
            // SAFETY: releases exactly the packet obtained above.
            let _ = unsafe { self.capture.ReleaseBuffer(frames) };
            return Err(wasapi_core::E_UNEXPECTED);
        };
        let layout = Layout {
            encoding: self.encoding,
            channels: usize::from(self.format.channels),
            block_align: self.block_align,
        };
        wasapi_core::dispatch_packet(
            bytes,
            &mut self.packet_bytes,
            // SAFETY: releases exactly the packet obtained above, on this thread.
            || unsafe { self.capture.ReleaseBuffer(frames) }.map_err(|e| code(&e)),
            |bytes| {
                wasapi_core::deliver(
                    &mut self.clock,
                    meta,
                    bridge,
                    bytes,
                    layout,
                    &mut self.scratch,
                    sink,
                    c,
                )
            },
        )
        .map(Some)
    }
}
