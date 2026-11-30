//! The testable half of the Windows (WASAPI) backend.
//!
//! Everything in here is a pure function or a small state machine over plain
//! Rust values: no Windows API call, no COM pointer, no `unsafe`. The thin
//! layer in `platform/windows/` reads the native values (a `WAVEFORMATEX`, a
//! `GetBuffer` packet, an `HRESULT`, a notification's flow and role), copies
//! them into the types below and acts on the answer. That split is what lets
//! the flag, timestamp, format, gap, scope and error
//! decisions run as unit tests on every CI platform, with no audio hardware.
//!
//! Compiled on Windows and under `cfg(test)` everywhere else, the same way
//! `system_exclusions` is compiled for macOS and tests.

// Off Windows only the tests use this module, so some items are test-unused.
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use crate::device_change::DeviceChangeKind;
use crate::error::TapError;
use crate::format::{SampleFormat, StreamFormat};
use crate::frames::{CaptureTimestamp, FrameFlags};
use crate::ids::{AppRef, DeviceId, TapId};
use crate::tap::SystemScope;

// ---------------------------------------------------------------- formats

/// `WAVE_FORMAT_PCM`.
pub(crate) const WAVE_FORMAT_PCM: u16 = 1;
/// `WAVE_FORMAT_IEEE_FLOAT`.
pub(crate) const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// `WAVE_FORMAT_EXTENSIBLE`.
pub(crate) const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// The `SubFormat` of a `WAVEFORMATEXTENSIBLE`, reduced to what matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubFormat {
    /// `KSDATAFORMAT_SUBTYPE_PCM`.
    Pcm,
    /// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`.
    Float,
    /// Anything else (compressed, AC-3 passthrough, …).
    Other,
}

/// The fields of a shared-mode mix format, copied out of the native struct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawMixFormat {
    pub tag: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub block_align: u16,
    /// `Samples.wValidBitsPerSample`, only for `WAVE_FORMAT_EXTENSIBLE`.
    pub valid_bits: Option<u16>,
    /// Only for `WAVE_FORMAT_EXTENSIBLE`.
    pub sub_format: Option<SubFormat>,
}

/// How one native sample is laid out in the packet bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Encoding {
    /// 32-bit IEEE float, little-endian.
    F32,
    /// 16-bit signed PCM.
    I16,
    /// 32-bit signed PCM container (valid bits 32, or 24 left-justified).
    I32,
}

impl Encoding {
    pub(crate) const fn bytes(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::F32 | Self::I32 => 4,
        }
    }
}

/// The most channels a mix format may have. Shared-mode mixes are at most
/// 7.1.4 (12) on consumer hardware and 18 by the `WAVEFORMATEXTENSIBLE`
/// speaker mask; anything past this is a broken descriptor, and accepting it
/// would size the per-stream scratch buffer (an engine buffer of every
/// channel) at hundreds of megabytes.
pub(crate) const MAX_CHANNELS: u16 = 32;

/// Turn a negotiated mix format into the seam's [`StreamFormat`] plus the
/// encoding the converter must read.
///
/// The shared-mode mix format is what the engine hands every shared client
/// (`IAudioClient::GetMixFormat`); it is usually 32-bit float. Anything this
/// backend cannot convert exactly is refused with a typed error rather than
/// reinterpreted: a converter reading the wrong layout produces loud garbage
/// that nothing downstream can detect.
pub(crate) fn decode_mix_format(raw: &RawMixFormat) -> Result<(StreamFormat, Encoding), TapError> {
    let unsupported = |why: &str| {
        Err(TapError::FormatUnsupported(format!(
            "shared-mode mix format not supported ({why}): tag=0x{:04X} {} ch {} Hz {} bit",
            raw.tag, raw.channels, raw.sample_rate, raw.bits_per_sample
        )))
    };
    let kind = match (raw.tag, raw.sub_format) {
        (WAVE_FORMAT_IEEE_FLOAT, _) | (WAVE_FORMAT_EXTENSIBLE, Some(SubFormat::Float)) => {
            SubFormat::Float
        }
        (WAVE_FORMAT_PCM, _) | (WAVE_FORMAT_EXTENSIBLE, Some(SubFormat::Pcm)) => SubFormat::Pcm,
        _ => return unsupported("not PCM or IEEE float"),
    };
    let valid = raw.valid_bits.unwrap_or(raw.bits_per_sample);
    let encoding = match (kind, raw.bits_per_sample, valid) {
        (SubFormat::Float, 32, 32) => Encoding::F32,
        (SubFormat::Pcm, 16, 16) => Encoding::I16,
        (SubFormat::Pcm, 32, 32 | 24) => Encoding::I32,
        _ => return unsupported("sample width"),
    };
    if raw.channels == 0 {
        return unsupported("zero channels");
    }
    if raw.channels > MAX_CHANNELS {
        return unsupported("more than 32 channels");
    }
    let frame_bytes = usize::from(raw.channels) * encoding.bytes();
    if usize::from(raw.block_align) != frame_bytes {
        return unsupported("block alignment does not match channels x width");
    }
    let sample = match encoding {
        Encoding::F32 => SampleFormat::F32,
        Encoding::I16 => SampleFormat::I16,
        Encoding::I32 => SampleFormat::I32,
    };
    let format = StreamFormat::new(raw.sample_rate, raw.channels, sample);
    if !format.is_plausible() {
        return unsupported("implausible rate");
    }
    Ok((format, encoding))
}

/// Convert native packet bytes into interleaved `f32` in `[-1, 1]`.
///
/// Writes `min(src samples, dst.len())` samples and returns that count. The
/// seam promises `[-1, 1]`; the shared engine's float mix is not clamped, so a
/// hot mix is clamped here and a NaN becomes 0.0 rather than poisoning the
/// resampler. Reads are byte-wise, so an unaligned packet pointer is fine.
pub(crate) fn convert_to_f32(encoding: Encoding, src: &[u8], dst: &mut [f32]) -> usize {
    let width = encoding.bytes();
    let n = (src.len() / width).min(dst.len());
    for (out, chunk) in dst[..n].iter_mut().zip(src.chunks_exact(width)) {
        *out = match encoding {
            Encoding::F32 => {
                let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if v.is_nan() { 0.0 } else { v.clamp(-1.0, 1.0) }
            }
            Encoding::I16 => f32::from(i16::from_le_bytes([chunk[0], chunk[1]])) / 32_768.0,
            Encoding::I32 => {
                let v = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                // f64 keeps all 32 bits before the final narrowing.
                (f64::from(v) / 2_147_483_648.0) as f32
            }
        };
    }
    n
}

// ------------------------------------------------------------ the test tone

/// The smoke example's test tone (`examples/windows_smoke.rs`): its pitch.
pub(crate) const TONE_HZ: f64 = 440.0;

/// The tone's peak, as a fraction of full scale: 0.01 is -40 dBFS.
pub(crate) const TONE_AMPLITUDE: f32 = 0.01;

/// A hard limit on every sample the tone writes, applied after synthesis and
/// before conversion, whatever the arithmetic above it did: no tone sample
/// can exceed -40 dBFS in any encoding this file writes.
pub(crate) const TONE_LIMIT: f32 = 0.01;

/// The largest block the tone renders at once. A shared-mode buffer is a
/// fraction of a second; anything larger is a broken buffer size.
pub(crate) const MAX_TONE_BYTES: usize = 16 << 20;

/// What the tone will write to a render endpoint: only a format that
/// [`decode_mix_format`] understands exactly (32-bit float, 16-bit PCM, or a
/// 32-bit PCM container holding 32 or 24 valid bits, with a block alignment of
/// channels times width). Anything else is refused and nothing is played: a
/// sample written in the wrong layout can be loud.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TonePlan {
    pub format: StreamFormat,
    pub encoding: Encoding,
    pub block_align: usize,
}

/// Decide how the tone would be written to an endpoint with this mix format.
pub(crate) fn tone_plan(raw: &RawMixFormat) -> Result<TonePlan, TapError> {
    let (format, encoding) = decode_mix_format(raw)?;
    Ok(TonePlan {
        format,
        encoding,
        block_align: usize::from(raw.block_align),
    })
}

impl TonePlan {
    /// The format and the largest native sample the tone writes, for the
    /// person who is about to hear it.
    pub(crate) fn describe(&self) -> String {
        let mut peak = [0u8; 4];
        let width = self.encoding.bytes();
        convert_from_f32(self.encoding, &[limit_tone(TONE_AMPLITUDE)], &mut peak);
        let (written, full) = match self.encoding {
            Encoding::F32 => (f64::from(f32::from_le_bytes(peak)), 1.0),
            Encoding::I16 => (f64::from(i16::from_le_bytes([peak[0], peak[1]])), 32_768.0),
            Encoding::I32 => (f64::from(i32::from_le_bytes(peak)), 2_147_483_648.0),
        };
        let encoding = match self.encoding {
            Encoding::F32 => "32-bit float",
            Encoding::I16 => "16-bit PCM",
            Encoding::I32 => "32-bit PCM container",
        };
        format!(
            "{} ({encoding}, {width} bytes per sample, block {}): tone peak written as {written} \
             of full scale {full}, {:.1} dBFS",
            self.format,
            self.block_align,
            20.0 * (written / full).log10()
        )
    }
}

/// The tone's limiter: NaN to silence, everything else into
/// `[-TONE_LIMIT, TONE_LIMIT]`.
pub(crate) fn limit_tone(v: f32) -> f32 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(-TONE_LIMIT, TONE_LIMIT)
    }
}

/// The inverse of [`convert_to_f32`]: interleaved `f32` (clamped to
/// `[-1, 1]`, NaN as 0) into native little-endian bytes, through ordinary
/// initialized byte slices. Writes `min(src.len(), dst.len() / width)`
/// samples and returns that count.
pub(crate) fn convert_from_f32(encoding: Encoding, src: &[f32], dst: &mut [u8]) -> usize {
    let width = encoding.bytes();
    let n = src.len().min(dst.len() / width);
    for (&s, chunk) in src[..n].iter().zip(dst.chunks_exact_mut(width)) {
        let v = if s.is_nan() { 0.0 } else { s.clamp(-1.0, 1.0) };
        match encoding {
            Encoding::F32 => chunk.copy_from_slice(&v.to_le_bytes()),
            Encoding::I16 => {
                let i = (f64::from(v) * 32_767.0).round() as i16;
                chunk.copy_from_slice(&i.to_le_bytes());
            }
            Encoding::I32 => {
                let i = (f64::from(v) * 2_147_483_647.0).round() as i32;
                chunk.copy_from_slice(&i.to_le_bytes());
            }
        }
    }
    n
}

/// The tone's oscillator, writing native bytes for a [`TonePlan`].
pub(crate) struct ToneSynth {
    plan: TonePlan,
    phase: f64,
    step: f64,
    pcm: Vec<f32>,
}

impl ToneSynth {
    pub(crate) fn new(plan: TonePlan) -> Self {
        Self {
            plan,
            phase: 0.0,
            step: std::f64::consts::TAU * TONE_HZ / f64::from(plan.format.sample_rate_hz.max(1)),
            pcm: Vec::new(),
        }
    }

    /// The next `frames` frames, as native bytes in `out` (cleared, then
    /// filled with exactly the returned number of initialized bytes).
    pub(crate) fn render(&mut self, frames: u32, out: &mut Vec<u8>) -> Result<usize, String> {
        let channels = usize::from(self.plan.format.channels);
        let samples = usize::try_from(frames)
            .ok()
            .and_then(|f| f.checked_mul(channels))
            .ok_or("tone: frame count overflows")?;
        let bytes = samples
            .checked_mul(self.plan.encoding.bytes())
            .filter(|b| *b <= MAX_TONE_BYTES)
            .ok_or("tone: the engine asked for an implausibly large buffer")?;
        debug_assert_eq!(self.plan.block_align * frames as usize, bytes);
        self.pcm.clear();
        self.pcm.reserve(samples);
        for _ in 0..frames {
            let v = limit_tone((self.phase.sin() as f32) * TONE_AMPLITUDE);
            self.phase = (self.phase + self.step) % std::f64::consts::TAU;
            self.pcm.extend(std::iter::repeat_n(v, channels));
        }
        out.clear();
        out.resize(bytes, 0);
        let written = convert_from_f32(self.plan.encoding, &self.pcm, out);
        debug_assert_eq!(written, samples);
        Ok(bytes)
    }
}

// ------------------------------------------------- client and its event

/// An audio client and the event handle it signals, owned together.
///
/// Fields drop in declaration order, so the client is always released
/// before the event is closed: on success, when the stream goes, and on every
/// error path of the construction, since the only way to register the event
/// with the client is [`Signalled::register`], which moves both in first. The
/// wrong order (an event dropped while a client that may still signal it
/// lives) cannot be written with this type.
pub(crate) struct Signalled<C, E> {
    client: C,
    event: E,
}

impl<C, E> Signalled<C, E> {
    /// Own `client` and `event` together, then let `set` register the event
    /// with the client. If `set` fails, both are dropped, the client first.
    pub(crate) fn register<X>(
        client: C,
        event: E,
        set: impl FnOnce(&C, &E) -> Result<(), X>,
    ) -> Result<Self, X> {
        let this = Self { client, event };
        set(&this.client, &this.event)?;
        Ok(this)
    }

    pub(crate) const fn client(&self) -> &C {
        &self.client
    }

    pub(crate) const fn event(&self) -> &E {
        &self.event
    }
}

// -------------------------------------------------------- packet mapping

// The native flag bits, from audioclient.h. Note they are NOT the seam's
// `FrameFlags` bits for the first two (the seam has SILENT = 1 and
// DISCONTINUITY = 2; WASAPI has them the other way round), so the mapping in
// `PacketClock::map` is done bit by bit and never by passing raw bits through.
/// `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`.
pub(crate) const AUDCLNT_DISCONTINUITY: u32 = 0x1;
/// `AUDCLNT_BUFFERFLAGS_SILENT`.
pub(crate) const AUDCLNT_SILENT: u32 = 0x2;
/// `AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR`.
pub(crate) const AUDCLNT_TIMESTAMP_ERROR: u32 = 0x4;

/// A position or loopback clock gap up to this long is filled with zero frames so
/// the leg's sample count keeps tracking its timeline. Anything longer is not
/// a glitch but an outage: nothing more is delivered on that stream and the
/// tap reports [`TapError::DeviceInvalidated`], so the supervisor rebuilds and
/// re-anchors the leg rather than let it run on shifted against its clock.
pub(crate) const MAX_PAD_SECONDS: u64 = 10;

/// A QPC-to-host bridge reading wider than this cannot qualify a timestamp.
pub(crate) const MAX_BRIDGE_NS: u64 = 100_000;
/// A packet stamped further in the past than this is stale.
pub(crate) const MAX_PACKET_AGE_NS: u64 = 1_000_000_000;
/// How far after the bracketing read a packet's QPC stamp may lie.
///
/// Not a rounding allowance. Endpoint loopback stamps each packet with the
/// time its audio is *presented* at the endpoint, which is ahead of the
/// moment the packet can be read: observed on the development machine as a
/// steady 19.9 ms (48 kHz float mix, shared mode), while microphone packets
/// are stamped in the past as expected. That presentation time is the right
/// instant for lining the far end up against the mic — it is when the user
/// heard it — so it is accepted, up to this bound; a stamp further ahead is
/// not believable: the packet is flagged `TIMESTAMP_ERROR` and placed where
/// [`PacketClock`]'s timestamp rule says, never at its arrival time.
pub(crate) const MAX_FUTURE_NS: u64 = 100_000_000;

/// The metadata `IAudioCaptureClient::GetBuffer` returns with a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PacketMeta {
    /// `*pNumFramesToRead`; never 0 here (`AUDCLNT_S_BUFFER_EMPTY` is not a packet).
    pub frames: u32,
    /// `*pdwFlags`, raw.
    pub native_flags: u32,
    /// `*pu64DevicePosition`: stream-relative frame index of the first frame.
    pub device_position: u64,
    /// `*pu64QPCPosition`: QPC at that position, in 100 ns units.
    pub qpc_100ns: u64,
}

/// A bracketed reading of the host clock around one QPC read, all in ns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClockBridge {
    pub host_before: u64,
    pub qpc_ns: u64,
    pub host_after: u64,
}

impl ClockBridge {
    /// `host - qpc` at the midpoint of the reading, or `None` if the reading
    /// was too wide (pre-empted between the reads) to qualify anything.
    pub(crate) fn offset(self) -> Option<i128> {
        let width = self.host_after.checked_sub(self.host_before)?;
        if width > MAX_BRIDGE_NS {
            return None;
        }
        Some(i128::from(self.host_before + width / 2) - i128::from(self.qpc_ns))
    }
}

/// What the capture thread must deliver for one packet, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mapped {
    /// Zero frames to deliver before the packet to keep the timeline continuous.
    pub pad_frames: u64,
    /// Stamp of the first padded frame (meaningless when `pad_frames == 0`).
    pub pad_ts: CaptureTimestamp,
    /// Stamp of the packet itself.
    pub ts: CaptureTimestamp,
    /// Seam flags for the packet. `SILENT` here means "deliver zeros, ignore
    /// the packet bytes" (the WASAPI meaning).
    pub flags: FrameFlags,
    /// How far the device stamp lay from where the timeline expected it, when
    /// there was both a usable stamp and an expectation. Diagnostics only.
    pub deviation_ns: Option<u64>,
    /// The timeline jumped by more than [`MAX_PAD_SECONDS`]: an outage. The
    /// packet must not be delivered (see [`Delivery::Outage`]).
    pub outage: bool,
}

/// Flags every padded buffer carries: zero samples (`SILENT`) that are not a
/// continuation of anything the device delivered (`DISCONTINUITY`).
pub(crate) const PAD_FLAGS: FrameFlags =
    FrameFlags::from_bits_truncate(FrameFlags::SILENT.bits() | FrameFlags::DISCONTINUITY.bits());

/// How far a device stamp may stray from where the last trusted stamp says
/// it should be (that stamp plus the frames delivered since, at the nominal
/// rate) and still count as the same timeline.
///
/// Measured on the development machine (W4 smoke, recorded in
/// [`CaptureStats::max_stamp_deviation_ns`]): microphone stamps stayed within
/// 26 us of the position timeline, but endpoint-loopback stamps strayed by up
/// to 9.98 ms, one packet, when the engine was loaded and packets were read
/// in pairs. So the bound is two and a half 10 ms packets: wide enough that
/// loopback jitter is never mistaken for a fault (the rule before this one
/// accepted any increasing stamp, and nothing downstream may start flagging
/// what it used to take), and still far below the steps that matter here —
/// a resume, a stall, a clock moved by hundreds of milliseconds or more.
pub(crate) const STAMP_TOLERANCE_NS: u64 = 25_000_000;

/// A trusted point on the device timeline: the host time of the frame that
/// was `delivered` frames into the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Anchor {
    host: u64,
    delivered: u64,
    read_ns: u64,
}

/// How one device stamp relates to the timeline.
#[derive(Debug, Clone, Copy)]
enum Verdict {
    /// Agrees with the anchor, confirms a candidate, or is the first plausible
    /// stamp with nothing to compare it to.
    Trusted(u64),
    /// Plausible, but not where the anchor says it should be.
    Disagrees(u64),
    /// Not usable: flagged by the engine, unbridged, too far ahead, or too old
    /// with nothing to corroborate it.
    Unusable,
}

/// Per-stream timing state: turns packet metadata into seam timestamps and
/// flags, and measures gaps in the device position and loopback timeline.
///
/// `device_frames` in the output is the count of frames *delivered* to the
/// sink (padding included), exactly as on macOS — it never jumps, because the
/// layer above writes samples positionally and treats a jump as an error.
/// The device's own position is used only to *detect* gaps.
///
/// # The timestamp rule
///
/// A capture packet is stamped at its *first* frame but can be read only after
/// its *last*, so a microphone's stamps lie in the past of the read, and each
/// packet's stamp is one packet duration after the previous one's. Each device
/// stamp is therefore judged against the device timeline, not against the
/// moment it was read:
///
/// * The *anchor* is the last device stamp that could be trusted. A packet's
///   expected stamp is the anchor plus the frames delivered since it (padding
///   included) at the nominal rate. A stamp within [`STAMP_TOLERANCE_NS`] of
///   that is the same timeline and is used as it is — even when it is older
///   than [`MAX_PACKET_AGE_NS`], because a stall that leaves packets queued
///   does not make their stamps wrong.
/// * A plausible stamp that disagrees is flagged `TIMESTAMP_ERROR` and kept as
///   a *candidate*. If the next stamp agrees with the candidate, the timeline
///   really moved (a resume, a clock step) and the next packet becomes the
///   anchor unflagged; if it agrees with the anchor, the bad stamp was a
///   one-off. Either way one bad stamp costs one flagged packet.
/// * A packet whose stamp cannot be used (or disagrees) is stamped where the
///   anchor says it should be, but never later than the latest instant its
///   first frame can have been captured: the read time less the packet's own
///   duration (also the stamp when there is no anchor yet). It is never
///   stamped at its arrival time: for a capture packet that is *later* than
///   any genuine stamp the next packet can carry, which once made every later
///   packet of the take fail the monotonicity check (review finding A1).
/// * Stamps handed to the sink never go backwards. A trusted stamp that would
///   is delivered at the previous stamp, flagged, and still becomes the anchor;
///   because flagged stamps never raise that floor past the expected position,
///   genuine stamps overtake it again within a packet or two.
#[derive(Debug, Clone)]
pub(crate) struct PacketClock {
    rate: u32,
    delivered: u64,
    expected_position: Option<u64>,
    /// The host stamp last handed to the sink for a packet.
    last_host: Option<u64>,
    /// Where that packet ended: its stamp plus its duration.
    last_end: Option<u64>,
    anchor: Option<Anchor>,
    candidate: Option<Anchor>,
    offset: Option<i128>,
    pad_loopback_pauses: bool,
    /// QPC padding for time the device position has yet to account for.
    qpc_pad_credit: u64,
    rate_anchor: Option<(u64, u64)>,
}

impl PacketClock {
    pub(crate) fn new(rate: u32) -> Self {
        Self {
            rate: rate.max(1),
            delivered: 0,
            expected_position: None,
            last_host: None,
            last_end: None,
            anchor: None,
            candidate: None,
            offset: None,
            pad_loopback_pauses: false,
            qpc_pad_credit: 0,
            rate_anchor: None,
        }
    }

    pub(crate) fn loopback(rate: u32) -> Self {
        Self {
            pad_loopback_pauses: true,
            ..Self::new(rate)
        }
    }

    /// Frames delivered so far, padding included.
    #[cfg(test)]
    pub(crate) fn delivered(&self) -> u64 {
        self.delivered
    }

    fn frames_ns(&self, frames: u64) -> u64 {
        u64::try_from(u128::from(frames) * 1_000_000_000 / u128::from(self.rate))
            .unwrap_or(u64::MAX)
    }

    /// Where `anchor` puts the frame `delivered` frames into the stream.
    fn project(&self, anchor: Anchor, delivered: u64) -> u64 {
        anchor
            .host
            .saturating_add(self.frames_ns(delivered.saturating_sub(anchor.delivered)))
    }

    fn agrees(&self, anchor: Option<Anchor>, host: u64, delivered: u64) -> bool {
        anchor.is_some_and(|a| self.project(a, delivered).abs_diff(host) <= STAMP_TOLERANCE_NS)
    }

    fn frames_for_gap(&self, ns: u64) -> u64 {
        let frames = (u128::from(ns) * u128::from(self.rate) + 500_000_000) / 1_000_000_000;
        u64::try_from(frames).unwrap_or(u64::MAX)
    }

    fn position_overlap(&self, advance: u64, host: Option<u64>) -> u64 {
        let possible = advance.min(self.qpc_pad_credit);
        if possible == 0 {
            return 0;
        }
        let Some((host, anchor)) = host.zip(self.anchor) else {
            // The device is known to be behind the delivered timeline. Use
            // that credit first if no usable stamp locates a distinct gap.
            return possible;
        };
        let missing =
            self.frames_for_gap(host.saturating_sub(self.project(anchor, self.delivered)));
        advance.saturating_sub(missing).min(possible)
    }

    fn measure_rate(&mut self, position: u64, host: u64, flags: FrameFlags) -> u64 {
        if flags.intersects(FrameFlags::DISCONTINUITY | FrameFlags::TIMESTAMP_ERROR) {
            self.rate_anchor = None;
            return 0;
        }
        let (first_position, first_host) = *self.rate_anchor.get_or_insert((position, host));
        let elapsed_ns = host.saturating_sub(first_host);
        if elapsed_ns < 30_000_000_000 {
            return 0;
        }
        self.rate_anchor = Some((position, host));
        let frames = u128::from(position.saturating_sub(first_position));
        let rate = frames * 1_000_000_000_000_000 / u128::from(elapsed_ns);
        let nominal = u128::from(self.rate) * 1_000_000;
        if rate.abs_diff(nominal) > nominal / 100 {
            return 0;
        }
        u64::try_from(rate).unwrap_or(0)
    }

    /// Map one packet. `bridge` is a clock reading taken on this wakeup,
    /// before the packet was read; its `host_after` doubles as the read time.
    #[cfg(test)]
    pub(crate) fn map(&mut self, meta: PacketMeta, bridge: ClockBridge) -> Mapped {
        self.map_packet(meta, bridge, false)
    }

    fn map_packet(&mut self, meta: PacketMeta, bridge: ClockBridge, sparse: bool) -> Mapped {
        let mut flags = FrameFlags::empty();
        if meta.native_flags & AUDCLNT_SILENT != 0 {
            flags |= FrameFlags::SILENT;
        }
        if meta.native_flags & AUDCLNT_DISCONTINUITY != 0 {
            flags |= FrameFlags::DISCONTINUITY;
        }

        // ---- timestamp
        let now = bridge.host_after;
        let fresh_offset = bridge.offset();
        let mut offset_moved = false;
        if let (Some(new), Some(old)) = (fresh_offset, self.offset) {
            // Both clocks are QPC underneath, so the offset should not move.
            // If it did, every stamp around here is suspect.
            offset_moved =
                u64::try_from((new - old).unsigned_abs()).unwrap_or(u64::MAX) > MAX_BRIDGE_NS;
        }
        if fresh_offset.is_some() {
            self.offset = fresh_offset;
        }
        let native_ok = meta.native_flags & AUDCLNT_TIMESTAMP_ERROR == 0;
        let device_host = self
            .offset
            .filter(|_| native_ok && !offset_moved)
            .and_then(|offset| {
                let ns = i128::from(meta.qpc_100ns).checked_mul(100)? + offset;
                u64::try_from(ns).ok()
            })
            .filter(|host| *host <= now.saturating_add(MAX_FUTURE_NS));
        // ---- device-position gaps (padding moves the expected stamp)
        let mut pad_frames = 0;
        let mut outage = false;
        if native_ok && let Some(expected) = self.expected_position {
            if meta.device_position > expected {
                let advance = meta.device_position - expected;
                // A device-position advance can include time already
                // represented by QPC padding on the delivered timeline.
                let overlap = self.position_overlap(advance, device_host);
                self.qpc_pad_credit -= overlap;
                let gap = advance - overlap;
                flags |= FrameFlags::DISCONTINUITY;
                if sparse || gap <= u64::from(self.rate) * MAX_PAD_SECONDS {
                    pad_frames = gap;
                } else {
                    // Not padded, so the delivered count no longer measures
                    // device time: the old anchor cannot predict this stamp.
                    outage = true;
                    self.anchor = None;
                    self.candidate = None;
                }
            } else if meta.device_position < expected {
                // The device position went backwards: a stream reset we were
                // not told about. Nothing can be padded; the timing is suspect
                // and the old timeline predicts nothing any more.
                flags |= FrameFlags::DISCONTINUITY | FrameFlags::TIMESTAMP_ERROR;
                self.anchor = None;
                self.candidate = None;
                self.qpc_pad_credit = 0;
            }
        }
        // An uncertain packet contributes its delivered frame count, but
        // cannot replace the last qualified device position.
        self.expected_position = if native_ok {
            Some(meta.device_position)
        } else {
            self.expected_position
        }
        .and_then(|position| position.checked_add(u64::from(meta.frames)));
        if (self.pad_loopback_pauses || sparse)
            && let (Some(h), Some(a)) = (device_host, self.anchor)
        {
            let at = self.delivered.saturating_add(pad_frames);
            let elapsed = self.frames_ns(at.saturating_sub(a.delivered));
            let missing = h.saturating_sub(self.project(a, at));
            // An idle engine may stop advancing its device position. Require
            // a usable stamp and enough elapsed read time to corroborate the
            // extra gap. The usual stamp tolerance absorbs packet jitter.
            let idle = now.saturating_sub(a.read_ns).saturating_sub(elapsed);
            if missing > STAMP_TOLERANCE_NS
                && missing <= idle.saturating_add(STAMP_TOLERANCE_NS)
                && now.saturating_sub(h) <= MAX_PACKET_AGE_NS
            {
                let extra = self.frames_for_gap(missing);
                flags |= FrameFlags::DISCONTINUITY;
                if !sparse
                    && pad_frames.saturating_add(extra) > u64::from(self.rate) * MAX_PAD_SECONDS
                {
                    pad_frames = 0;
                    outage = true;
                    self.anchor = None;
                    self.candidate = None;
                } else {
                    // A fresh bad stamp after a sufficiently late read can
                    // mimic a pause. One qualified stamp can commit a gap
                    // and subsequent stamps cannot retract it.
                    // Waiting for confirmation would require holding PCM
                    // back or placing that first resumed packet before its gap.
                    pad_frames += extra;
                    self.qpc_pad_credit = self.qpc_pad_credit.saturating_add(extra);
                }
            }
        }
        // Frames into the stream at which this packet's first frame lands.
        let at = self.delivered.saturating_add(pad_frames);
        let deviation_ns = device_host
            .zip(self.anchor)
            .map(|(h, a)| self.project(a, at).abs_diff(h));
        let verdict = match device_host {
            None => Verdict::Unusable,
            Some(h) if self.agrees(self.anchor, h, at) => Verdict::Trusted(h),
            Some(h) if now.saturating_sub(h) > MAX_PACKET_AGE_NS => Verdict::Unusable,
            Some(h) if self.anchor.is_none() || self.agrees(self.candidate, h, at) => {
                Verdict::Trusted(h)
            }
            Some(h) => Verdict::Disagrees(h),
        };
        // Never later than the latest instant this packet's first frame can
        // have been captured: a later fallback would be a bar the next genuine
        // stamp cannot clear. (A loopback leg's presentation stamps run ahead
        // of the read, so its fallback lands early; it is flagged either way.)
        let latest = now.saturating_sub(self.frames_ns(u64::from(meta.frames)));
        let estimate = self
            .anchor
            .map_or(latest, |a| self.project(a, at).min(latest));
        let host = match (verdict, self.last_host) {
            (Verdict::Trusted(h), floor) => {
                self.anchor = Some(Anchor {
                    host: h,
                    delivered: at,
                    read_ns: now,
                });
                self.candidate = None;
                match floor {
                    Some(floor) if h <= floor => {
                        flags |= FrameFlags::TIMESTAMP_ERROR;
                        floor
                    }
                    _ => h,
                }
            }
            (Verdict::Disagrees(h), floor) => {
                self.candidate = Some(Anchor {
                    host: h,
                    delivered: at,
                    read_ns: now,
                });
                flags |= FrameFlags::TIMESTAMP_ERROR;
                estimate.max(floor.unwrap_or(0))
            }
            (Verdict::Unusable, floor) => {
                flags |= FrameFlags::TIMESTAMP_ERROR;
                estimate.max(floor.unwrap_or(0))
            }
        };

        // Padding fills the time between the end of the previous packet and
        // this one. Anchored at that end (not its start), and never after
        // this packet's own stamp, so no pad chunk can be stamped inside the
        // previous packet or after the one that follows it.
        let pad_host = host
            .saturating_sub(self.frames_ns(pad_frames))
            .max(self.last_end.unwrap_or(0))
            .min(host);
        let pad_ts = CaptureTimestamp::new(self.delivered, pad_host);
        self.delivered = self.delivered.saturating_add(pad_frames);
        let ts = CaptureTimestamp::new(self.delivered, host);
        if !outage {
            // An outage packet is never delivered, so it does not count.
            self.delivered = self.delivered.saturating_add(u64::from(meta.frames));
            self.last_host = Some(host);
            self.last_end = Some(host.saturating_add(self.frames_ns(u64::from(meta.frames))));
        }
        Mapped {
            pad_frames,
            pad_ts,
            ts,
            flags,
            deviation_ns,
            outage,
        }
    }

    /// The stamp for the padding chunk `offset` frames into `m`'s padding.
    ///
    /// Clamped to the packet's own stamp: when the stamps say less time passed
    /// than the position gap does, the later chunks share the packet's stamp
    /// rather than run past it (host time never goes backwards between sink
    /// calls).
    pub(crate) fn pad_chunk_ts(&self, m: &Mapped, offset: u64) -> CaptureTimestamp {
        CaptureTimestamp::new(
            m.pad_ts.device_frames + offset,
            m.pad_ts
                .host_ns
                .saturating_add(self.frames_ns(offset))
                .min(m.ts.host_ns),
        )
    }

    /// The stamp for the packet chunk `offset` frames into `m`'s packet.
    pub(crate) fn packet_chunk_ts(&self, m: &Mapped, offset: u64) -> CaptureTimestamp {
        CaptureTimestamp::new(
            m.ts.device_frames + offset,
            m.ts.host_ns.saturating_add(self.frames_ns(offset)),
        )
    }
}

// --------------------------------------------------------------- delivery

/// A packet's bytes as `IAudioCaptureClient::GetBuffer` returned them.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PacketBytes<'a> {
    /// The packet's `frames * nBlockAlign` bytes, valid until `ReleaseBuffer`.
    Data(&'a [u8]),
    /// `GetBuffer` succeeded with a null data pointer.
    Null,
    /// The engine flagged the packet `AUDCLNT_BUFFERFLAGS_SILENT`: its bytes
    /// are to be ignored, so none are borrowed, whatever the pointer.
    Silent,
}

/// The longest engine buffer believed, in seconds. The stream asks for
/// 200 ms; an engine buffer many times that is a broken report, and sizing
/// the scratch buffer from it could exhaust memory.
pub(crate) const MAX_BUFFER_SECONDS: u32 = 10;

/// `E_UNEXPECTED`: what a packet whose size cannot be believed ends the
/// stream with (fatal, so the supervisor rebuilds it).
pub(crate) const E_UNEXPECTED: i32 = 0x8000_FFFF_u32 as i32;

/// Samples in the per-stream scratch buffer (one engine buffer of every
/// channel), or a refusal when the engine's buffer size is not believable:
/// zero, longer than [`MAX_BUFFER_SECONDS`], or not representable.
pub(crate) fn scratch_samples(buffer_frames: u32, format: StreamFormat) -> Result<usize, TapError> {
    let limit = u64::from(format.sample_rate_hz) * u64::from(MAX_BUFFER_SECONDS);
    if buffer_frames == 0 || u64::from(buffer_frames) > limit {
        return Err(TapError::platform(format!(
            "the audio engine reported an implausible buffer of {buffer_frames} frames at {} Hz",
            format.sample_rate_hz
        )));
    }
    usize::try_from(buffer_frames)
        .ok()
        .and_then(|frames| frames.checked_mul(usize::from(format.channels)))
        .ok_or_else(|| TapError::platform("the audio engine's buffer does not fit in memory"))
}

/// The byte length of a packet of `frames`, or `None` when it cannot be
/// believed: more frames than the engine's whole buffer, or a length that
/// does not fit a slice (`isize::MAX`).
pub(crate) fn packet_len(frames: u32, buffer_frames: u32, block_align: usize) -> Option<usize> {
    if frames > buffer_frames {
        return None;
    }
    usize::try_from(frames)
        .ok()?
        .checked_mul(block_align)
        .filter(|len| isize::try_from(*len).is_ok())
}

/// How one stream's packet bytes are laid out.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Layout {
    pub encoding: Encoding,
    pub channels: usize,
    pub block_align: usize,
}

/// What [`deliver`] did with a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// Padding (if any) and the packet went to the sink.
    Delivered,
    /// Nothing was delivered: a null data pointer on a packet the engine did
    /// not flag silent, so there is nothing to read. The next packet's
    /// position shows the gap, which is then padded.
    Dropped,
    /// The device position jumped further than padding may cover. Nothing was
    /// delivered for this packet; the stream's timeline is broken and the
    /// capture loop must end it as an invalidation, so the supervisor
    /// rebuilds the tap (`TapError::DeviceInvalidated` is a transient device
    /// fault: it is acted on at once, not after the stall watchdog).
    Outage,
}

/// Map one packet and hand it, and any padding before it, to the sink.
///
/// `scratch` is the per-stream conversion buffer; each sink call covers at
/// most `scratch.len() / channels` frames. This is all of the capture loop's
/// per-packet work apart from the native `GetBuffer`/`ReleaseBuffer` pair
/// around it, kept here so it runs as a unit test. It does not allocate.
#[allow(clippy::too_many_arguments)]
pub(crate) fn deliver(
    clock: &mut PacketClock,
    meta: PacketMeta,
    bridge: ClockBridge,
    bytes: PacketBytes<'_>,
    layout: Layout,
    scratch: &mut [f32],
    sink: &mut dyn crate::frames::FrameSink,
    c: &CaptureCounters,
) -> Delivery {
    let engine_silent = meta.native_flags & AUDCLNT_SILENT != 0;
    let bytes = match bytes {
        PacketBytes::Data(b) => Some(b),
        // A silent packet's bytes are to be ignored anyway, so a null pointer
        // on one is recorded silence, not a gap to be padded later.
        PacketBytes::Silent | PacketBytes::Null if engine_silent => None,
        // Only built for a packet the engine flagged silent; anything else
        // is treated as the null pointer it stands in for.
        PacketBytes::Silent => {
            CaptureCounters::add(&c.null_packets, 1);
            return Delivery::Dropped;
        }
        PacketBytes::Null => {
            CaptureCounters::add(&c.null_packets, 1);
            return Delivery::Dropped;
        }
    };
    let sparse = sink.accepts_missing_audio();
    let mapped = clock.map_packet(meta, bridge, sparse);
    if mapped.outage {
        CaptureCounters::add(&c.discontinuities, 1);
        return Delivery::Outage;
    }
    let channels = layout.channels.max(1);
    let chunk_frames = (scratch.len() / channels).max(1) as u64;

    // 1. Padding precedes the next packet. Sinks can queue a span of silence
    // instead of receiving a burst of zeros that may overrun their buffers.
    // The fallback counts each chunk as it is delivered, even during unwind.
    let mut done = 0;
    if mapped.pad_frames > 0 && sparse {
        sink.on_missing_audio(mapped.pad_frames.saturating_mul(channels as u64));
        CaptureCounters::add(&c.padded_frames, mapped.pad_frames);
        done = mapped.pad_frames;
    } else if mapped.pad_frames > 0
        && sink.on_silence_gap(mapped.pad_frames.saturating_mul(channels as u64))
    {
        CaptureCounters::add(&c.padded_frames, mapped.pad_frames);
        done = mapped.pad_frames;
    }
    while done < mapped.pad_frames {
        let n = (mapped.pad_frames - done).min(chunk_frames) as usize;
        let buf = &mut scratch[..n * channels];
        buf.fill(0.0);
        sink.on_frames(buf, clock.pad_chunk_ts(&mapped, done), PAD_FLAGS);
        CaptureCounters::add(&c.padded_frames, n as u64);
        done += n as u64;
    }

    // 2. The packet itself, chunked to the scratch buffer.
    let silent_packet = mapped.flags.contains(FrameFlags::SILENT);
    let frames = u64::from(meta.frames);
    let mut done = 0u64;
    while done < frames {
        let n = (frames - done).min(chunk_frames) as usize;
        let buf = &mut scratch[..n * channels];
        buf.fill(0.0);
        // A silent packet's bytes are not passed on: "treat all of the data
        // in the packet as silence and ignore the actual data values".
        if let (false, Some(bytes)) = (silent_packet, bytes) {
            let start = done as usize * layout.block_align;
            let end = start + n * layout.block_align;
            convert_to_f32(layout.encoding, bytes.get(start..end).unwrap_or(&[]), buf);
        }
        let mut flags = if done == 0 {
            mapped.flags
        } else {
            mapped.flags & FrameFlags::TIMESTAMP_ERROR
        };
        flags.set(
            FrameFlags::SILENT,
            silent_packet || is_bit_exact_silence(buf),
        );
        sink.on_frames(buf, clock.packet_chunk_ts(&mapped, done), flags);
        done += n as u64;
    }

    CaptureCounters::add(&c.packets, 1);
    CaptureCounters::add(&c.frames, frames);
    if silent_packet {
        CaptureCounters::add(&c.silent_packets, 1);
    }
    if mapped.flags.contains(FrameFlags::DISCONTINUITY) {
        CaptureCounters::add(&c.discontinuities, 1);
    }
    if mapped.flags.contains(FrameFlags::TIMESTAMP_ERROR) {
        CaptureCounters::add(&c.timestamp_errors, 1);
    }
    if let Some(d) = mapped.deviation_ns {
        CaptureCounters::raise(&c.max_stamp_deviation_ns, d);
    }
    let rate = clock.measure_rate(meta.device_position, mapped.ts.host_ns, mapped.flags);
    if rate > 0
        || mapped
            .flags
            .intersects(FrameFlags::DISCONTINUITY | FrameFlags::TIMESTAMP_ERROR)
    {
        c.clock_rate_microhz
            .store(rate, std::sync::atomic::Ordering::Relaxed);
    }
    Delivery::Delivered
}

/// Copy native bytes to storage owned by the stream before releasing the packet
/// and invoking any sink callbacks.
pub(crate) fn dispatch_packet(
    bytes: PacketBytes<'_>,
    storage: &mut [u8],
    release: impl FnOnce() -> Result<(), i32>,
    deliver: impl FnOnce(PacketBytes<'_>) -> Delivery,
) -> Result<Delivery, i32> {
    let bytes = match bytes {
        PacketBytes::Data(data) => storage
            .get_mut(..data.len())
            .map(|copy| {
                copy.copy_from_slice(data);
                PacketBytes::Data(copy)
            })
            .ok_or(E_UNEXPECTED),
        PacketBytes::Silent => Ok(PacketBytes::Silent),
        PacketBytes::Null => Ok(PacketBytes::Null),
    };
    release()?;
    bytes.map(deliver)
}

/// Reserves the leg until the worker releases its native resources.
pub(crate) struct PendingStart(&'static std::sync::atomic::AtomicBool);

impl PendingStart {
    pub(crate) fn acquire(slot: &'static std::sync::atomic::AtomicBool) -> Result<Self, TapError> {
        use std::sync::atomic::Ordering;

        slot.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                TapError::platform("a previous stream for this audio leg still owns its resources")
            })?;
        Ok(Self(slot))
    }
}

impl Drop for PendingStart {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

pub(crate) fn open_and_start<S>(
    cancelled: impl Fn() -> bool,
    open: impl FnOnce() -> Result<S, TapError>,
    start: impl FnOnce(&S) -> Result<(), TapError>,
) -> Result<Option<S>, TapError> {
    if cancelled() {
        return Ok(None);
    }
    let stream = open()?;
    if cancelled() {
        return Ok(None);
    }
    start(&stream)?;
    Ok(Some(stream))
}

/// Delivery can begin only after the caller receives the startup result.
pub(crate) fn accept_start<T>(
    cancelled: impl FnOnce() -> bool,
    ready: &std::sync::mpsc::SyncSender<Result<T, TapError>>,
    started: T,
) -> bool {
    !cancelled() && ready.send(Ok(started)).is_ok()
}

// ------------------------------------------------------------ panics

/// Run `f`, turning a panic into its message.
///
/// Used around the capture loop, whose only foreign code is the sink: a panic
/// there must end the stream as a reported failure, not silently (review
/// finding A6). The closure's state is not used again after a panic — the
/// stream is stopped and dropped — so asserting unwind safety is sound.
pub(crate) fn catch_panic<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| panic_message(&*p))
}

/// The message of a panic payload.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic with no message".to_owned())
}

/// Publish the capture outcome before native teardown, off the callback path.
pub(crate) fn finish_worker(stop: impl FnOnce(), report: impl FnOnce()) {
    let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(report));
    stop();
    if let Err(panic) = report {
        std::panic::resume_unwind(panic);
    }
}

/// Why `start()` got no answer from its capture thread.
#[derive(Debug)]
pub(crate) enum StartWait {
    /// Nothing within the start timeout; the thread may still be running.
    TimedOut,
    /// The thread ended without reporting; this is how it ended (a panic's
    /// message, or `Ok` if it returned).
    Disconnected(Result<(), String>),
}

/// The error `start()` reports when its capture thread did not answer.
pub(crate) fn start_failure(wait: StartWait) -> TapError {
    match wait {
        StartWait::TimedOut => TapError::Cleanup {
            state: crate::CleanupState::Unconfirmed,
            message: "the stream did not report starting within 5 s. Cancellation was requested. Another start for this audio leg is blocked until the worker exits".into(),
        },
        StartWait::Disconnected(Err(message)) => TapError::platform(format!(
            "the WASAPI capture thread panicked while starting: {message}"
        )),
        StartWait::Disconnected(Ok(())) => {
            TapError::platform("the WASAPI capture thread exited before it reported starting")
        }
    }
}

/// Tell `sink` that its stream ended because the capture loop panicked.
///
/// Two errors, in this order: a [`TapError::Platform`] that says what
/// happened, for logs; then [`TapError::DeviceInvalidated`], because the
/// seam has no variant for "the consumer failed" and that is the one whose
/// documented consequence — rebuild — is what the leg needs: the
/// supervisor treats it as a transient device fault and rebuilds at once
/// (with a fresh sink) instead of waiting for the stall watchdog. The sink
/// that panicked may panic again; each call is guarded.
pub(crate) fn report_panic(sink: &mut dyn crate::frames::FrameSink, tap: &TapId, message: &str) {
    let what = TapError::platform(format!(
        "the capture loop for {tap} panicked ({message}); native cleanup is pending"
    ));
    let _ = catch_panic(|| sink.on_error(what));
    let _ = catch_panic(|| sink.on_error(TapError::DeviceInvalidated(tap.clone())));
}

/// Bit-exact digital silence, the same rule the macOS taps use.
pub(crate) fn is_bit_exact_silence(pcm: &[f32]) -> bool {
    pcm.iter().all(|s| *s == 0.0)
}

// ----------------------------------------------------------- HRESULTs

// Values from audioclient.h / winerror.h. A Windows-only test checks each
// against the `windows` crate's own constants.
pub(crate) const AUDCLNT_E_DEVICE_INVALIDATED: i32 = 0x8889_0004_u32 as i32;
#[cfg(test)]
pub(crate) const AUDCLNT_E_OUT_OF_ORDER: i32 = 0x8889_0007_u32 as i32;
pub(crate) const AUDCLNT_E_UNSUPPORTED_FORMAT: i32 = 0x8889_0008_u32 as i32;
pub(crate) const AUDCLNT_E_DEVICE_IN_USE: i32 = 0x8889_000A_u32 as i32;
pub(crate) const AUDCLNT_E_BUFFER_OPERATION_PENDING: i32 = 0x8889_000B_u32 as i32;
pub(crate) const AUDCLNT_E_SERVICE_NOT_RUNNING: i32 = 0x8889_0010_u32 as i32;
pub(crate) const AUDCLNT_E_BUFFER_ERROR: i32 = 0x8889_0018_u32 as i32;
pub(crate) const AUDCLNT_E_RESOURCES_INVALIDATED: i32 = 0x8889_0026_u32 as i32;
pub(crate) const E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
pub(crate) const E_NOTFOUND: i32 = 0x8007_0490_u32 as i32;

/// What a failing call on a *running* stream means for the capture loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunFault {
    /// Try again on the next wakeup (a reset in progress, an exclusive-mode
    /// buffer hiccup). Counted, not reported.
    Retry,
    /// The endpoint went away or was reconfigured: report
    /// [`TapError::DeviceInvalidated`] (or [`TapError::StreamFormatChanged`]
    /// when the session said why) so the supervisor rebuilds, and stop.
    Invalidated,
    /// Anything else: a bug or an unknown failure. Report a platform error
    /// and stop; the stall watchdog is the backstop that rebuilds.
    Fatal,
}

/// Classify an `HRESULT` from `GetBuffer`/`ReleaseBuffer`/`GetNextPacketSize`
/// (and the keepalive's render calls) on a running stream.
///
/// Per "Recovering from an Invalid-Device Error", a disconnected session
/// closes its streams and later calls fail with `AUDCLNT_E_DEVICE_INVALIDATED`;
/// `AUDCLNT_E_RESOURCES_INVALIDATED` and a stopped audio service leave the
/// stream just as dead, and the cure for all three is the same rebuild.
pub(crate) fn classify_run_error(hr: i32) -> RunFault {
    match hr {
        AUDCLNT_E_BUFFER_OPERATION_PENDING | AUDCLNT_E_BUFFER_ERROR => RunFault::Retry,
        AUDCLNT_E_DEVICE_INVALIDATED
        | AUDCLNT_E_RESOURCES_INVALIDATED
        | AUDCLNT_E_SERVICE_NOT_RUNNING => RunFault::Invalidated,
        _ => RunFault::Fatal,
    }
}

/// Map a failure while *opening or starting* a stream onto the seam's error.
///
/// `what` names the leg and the call for the message; `device` is the
/// endpoint that was being opened, for `DeviceNotFound`.
pub(crate) fn open_error(hr: i32, what: &str, tap: &TapId, device: Option<&DeviceId>) -> TapError {
    match hr {
        E_ACCESSDENIED if tap.is_mic() => TapError::PermissionDenied(format!(
            "{what}: access denied (0x{:08X}); check Settings > Privacy & security > Microphone",
            hr as u32
        )),
        E_ACCESSDENIED => TapError::PermissionDenied(format!(
            "{what}: access to the default output endpoint was denied (0x{:08X})",
            hr as u32
        )),
        E_NOTFOUND => TapError::DeviceNotFound(
            device
                .cloned()
                .unwrap_or_else(|| DeviceId::new(tap.as_str().to_owned())),
        ),
        AUDCLNT_E_DEVICE_INVALIDATED | AUDCLNT_E_RESOURCES_INVALIDATED => {
            TapError::DeviceInvalidated(tap.clone())
        }
        AUDCLNT_E_UNSUPPORTED_FORMAT => {
            TapError::FormatUnsupported(format!("{what}: format rejected (0x{:08X})", hr as u32))
        }
        AUDCLNT_E_DEVICE_IN_USE => TapError::platform(format!(
            "{what}: the device is held in exclusive mode by another application (0x{:08X})",
            hr as u32
        )),
        _ => TapError::platform(format!("{what} failed (0x{:08X})", hr as u32)),
    }
}

// -------------------------------------------------------- session events

/// `DisconnectReasonFormatChanged` (audiopolicy.h: DeviceRemoval 0,
/// ServerShutdown 1, FormatChanged 2, SessionLogoff 3, SessionDisconnected 4,
/// ExclusiveModeOverride 5).
pub(crate) const DISCONNECT_REASON_FORMAT_CHANGED: i32 = 2;

/// Why the audio session disconnected, from `IAudioSessionEvents::OnSessionDisconnected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisconnectReason {
    /// Nothing reported (yet).
    None,
    /// `DisconnectReasonFormatChanged`: the preferred stream format changed.
    FormatChanged,
    /// Any other reason: removal, service shutdown, exclusive-mode takeover,
    /// session logoff/disconnect.
    Other,
}

impl DisconnectReason {
    /// `AudioSessionDisconnectReason` → reason.
    pub(crate) const fn from_native(code: i32) -> Self {
        if code == DISCONNECT_REASON_FORMAT_CHANGED {
            Self::FormatChanged
        } else {
            Self::Other
        }
    }

    pub(crate) const fn to_u8(self) -> u8 {
        match self {
            Self::None => 0,
            Self::FormatChanged => 1,
            Self::Other => 2,
        }
    }

    pub(crate) const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::FormatChanged,
            2 => Self::Other,
            _ => Self::None,
        }
    }
}

/// The seam error for a stream that died with an invalidation, given what
/// the session told us about why.
pub(crate) fn invalidation_error(tap: &TapId, reason: DisconnectReason) -> TapError {
    match reason {
        DisconnectReason::FormatChanged => TapError::StreamFormatChanged,
        DisconnectReason::None | DisconnectReason::Other => {
            TapError::DeviceInvalidated(tap.clone())
        }
    }
}

/// The bus event matching [`invalidation_error`].
pub(crate) fn invalidation_event(tap: &TapId, reason: DisconnectReason) -> crate::PlatformEvent {
    match reason {
        DisconnectReason::FormatChanged => crate::PlatformEvent::FormatChanged(tap.clone()),
        DisconnectReason::None | DisconnectReason::Other => {
            crate::PlatformEvent::DeviceInvalidated(tap.clone())
        }
    }
}

// ------------------------------------------------- device notifications

/// `EDataFlow` values.
pub(crate) const FLOW_RENDER: i32 = 0;
pub(crate) const FLOW_CAPTURE: i32 = 1;
/// `ERole::eConsole`.
pub(crate) const ROLE_CONSOLE: i32 = 0;

/// Map `IMMNotificationClient::OnDefaultDeviceChanged(flow, role, _)`.
///
/// Windows raises it once per role (console, multimedia, communications) for
/// one user action. This backend follows the **console** role — the device
/// Settings > Sound calls "the default" — so only that role is a rebuild
/// trigger; the other two would only be noise for the debounce. A change of
/// the default *communications* device alone therefore does not move capture.
pub(crate) const fn default_change_kind(flow: i32, role: i32) -> Option<DeviceChangeKind> {
    if role != ROLE_CONSOLE {
        return None;
    }
    match flow {
        FLOW_RENDER => Some(DeviceChangeKind::DefaultOutput),
        FLOW_CAPTURE => Some(DeviceChangeKind::DefaultInput),
        _ => None,
    }
}

pub(crate) fn route_default_change(
    flow: i32,
    role: i32,
    selected: Option<DeviceChangeKind>,
    signal: &crate::DeviceChangeSignal,
    forward: &crate::DeviceChangeSignal,
) {
    if let Some(kind) = default_change_kind(flow, role)
        && selected.is_none_or(|selected| selected == kind)
    {
        signal.raise(kind);
        if kind == DeviceChangeKind::DefaultOutput {
            forward.raise(kind);
        }
    }
}

// ------------------------------------------------------- scope & devices

/// Honour the requested system scope exactly, or refuse it.
///
/// Only the full default-output mix is implemented. Per-application capture
/// (process loopback, `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`) names a
/// single process tree by PID per stream, while the seam's scopes are lists of
/// app identities the product resolves as bundle ids; fitting one onto the
/// other is a design of its own, so both scoped requests are refused with a
/// typed error and **never** widened to the full mix (seam contract on
/// `open_system`).
pub(crate) fn check_scope(scope: &SystemScope) -> Result<(), TapError> {
    match scope {
        SystemScope::DefaultOutputMix => Ok(()),
        SystemScope::Apps(apps) => Err(TapError::unsupported(format!(
            "per-application capture ({}) is not implemented by the Windows backend; \
             refusing rather than recording the full system mix",
            describe(apps)
        ))),
        SystemScope::AllExcept(apps) => Err(TapError::unsupported(format!(
            "excluding applications ({}) is not implemented by the Windows backend; \
             refusing rather than recording the full system mix",
            describe(apps)
        ))),
    }
}

fn describe(apps: &[AppRef]) -> String {
    apps.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The id that means "whatever the system default input is at each start".
pub(crate) const DEFAULT_DEVICE: &str = "default";

// ------------------------------------------------------------- counters

/// Per-tap diagnostics, readable while the tap runs.
///
/// Maintained by the capture thread with relaxed atomic adds; nothing above
/// the seam depends on them, they exist so a hardware run and a bug report can
/// say what the device actually did.
#[derive(Debug, Default)]
pub struct CaptureCounters {
    pub(crate) clock_rate_microhz: std::sync::atomic::AtomicU64,
    pub(crate) packets: std::sync::atomic::AtomicU64,
    pub(crate) frames: std::sync::atomic::AtomicU64,
    pub(crate) silent_packets: std::sync::atomic::AtomicU64,
    pub(crate) discontinuities: std::sync::atomic::AtomicU64,
    pub(crate) timestamp_errors: std::sync::atomic::AtomicU64,
    pub(crate) padded_frames: std::sync::atomic::AtomicU64,
    pub(crate) empty_wakeups: std::sync::atomic::AtomicU64,
    pub(crate) wait_timeouts: std::sync::atomic::AtomicU64,
    pub(crate) retries: std::sync::atomic::AtomicU64,
    pub(crate) keepalive_frames: std::sync::atomic::AtomicU64,
    pub(crate) max_stamp_deviation_ns: std::sync::atomic::AtomicU64,
    pub(crate) null_packets: std::sync::atomic::AtomicU64,
}

/// A point-in-time copy of [`CaptureCounters`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureStats {
    /// Estimated device frame rate over a continuous 30-second window,
    /// in microhertz. Zero until there is a qualified estimate.
    pub clock_rate_microhz: u64,
    /// Packets delivered by `GetBuffer` (each became one or more sink calls).
    pub packets: u64,
    /// Frames the device delivered (padding excluded).
    pub frames: u64,
    /// Packets flagged `AUDCLNT_BUFFERFLAGS_SILENT` by the engine.
    pub silent_packets: u64,
    /// Packets that carried, or were given, a discontinuity.
    pub discontinuities: u64,
    /// Packets whose native timestamp could not be used.
    pub timestamp_errors: u64,
    /// Missing frames represented by a sparse marker or fallback zero PCM.
    pub padded_frames: u64,
    /// Wakeups that found no packet (`AUDCLNT_S_BUFFER_EMPTY`).
    pub empty_wakeups: u64,
    /// Bounded waits that timed out with no event.
    pub wait_timeouts: u64,
    /// Transient failures retried on a later wakeup.
    pub retries: u64,
    /// Silent frames written by the system tap's keepalive render stream.
    pub keepalive_frames: u64,
    /// The largest distance, in ns, between a device stamp and where the
    /// previous trusted stamp predicted it. Tells a hardware run how much of
    /// `STAMP_TOLERANCE_NS` (25 ms) the device's stamp jitter actually uses.
    pub max_stamp_deviation_ns: u64,
    /// Packets returned with a null data pointer and not flagged silent, so
    /// not delivered; their frames come back as padding with the next packet.
    pub null_packets: u64,
}

impl CaptureCounters {
    /// Copy every counter.
    #[must_use]
    pub fn snapshot(&self) -> CaptureStats {
        use std::sync::atomic::Ordering::Relaxed;
        CaptureStats {
            clock_rate_microhz: self.clock_rate_microhz.load(Relaxed),
            packets: self.packets.load(Relaxed),
            frames: self.frames.load(Relaxed),
            silent_packets: self.silent_packets.load(Relaxed),
            discontinuities: self.discontinuities.load(Relaxed),
            timestamp_errors: self.timestamp_errors.load(Relaxed),
            padded_frames: self.padded_frames.load(Relaxed),
            empty_wakeups: self.empty_wakeups.load(Relaxed),
            wait_timeouts: self.wait_timeouts.load(Relaxed),
            retries: self.retries.load(Relaxed),
            keepalive_frames: self.keepalive_frames.load(Relaxed),
            max_stamp_deviation_ns: self.max_stamp_deviation_ns.load(Relaxed),
            null_packets: self.null_packets.load(Relaxed),
        }
    }

    pub(crate) fn add(field: &std::sync::atomic::AtomicU64, n: u64) {
        field.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn raise(field: &std::sync::atomic::AtomicU64, n: u64) {
        field.fetch_max(n, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn recording_edge_default_mic_constructor_leaves_endpoint_io_to_worker() {
        // Check the constructor boundary without opening a device on the test host.
        let source = include_str!("windows/mod.rs");
        let mic_constructor = source
            .split_once("pub fn open_mic_typed(")
            .and_then(|(_, tail)| tail.split_once("pub fn open_system_typed("))
            .map(|(body, _)| body)
            .unwrap_or_default();
        assert!(mic_constructor.contains("TapId::mic(wasapi_core::DEFAULT_DEVICE)"));
        assert!(!mic_constructor.contains("com::on_com_thread"));
    }

    use super::*;

    fn float_stereo() -> RawMixFormat {
        RawMixFormat {
            tag: WAVE_FORMAT_EXTENSIBLE,
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 32,
            block_align: 8,
            valid_bits: Some(32),
            sub_format: Some(SubFormat::Float),
        }
    }

    // ---- formats

    #[test]
    fn the_usual_float_mix_format_is_reported_as_it_is() {
        let (f, e) = decode_mix_format(&float_stereo()).unwrap();
        assert_eq!(f, StreamFormat::new(48_000, 2, SampleFormat::F32));
        assert_eq!(e, Encoding::F32);
    }

    #[test]
    fn plain_tags_and_integer_formats_decode() {
        let pcm16 = RawMixFormat {
            tag: WAVE_FORMAT_PCM,
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            block_align: 2,
            valid_bits: None,
            sub_format: None,
        };
        assert_eq!(
            decode_mix_format(&pcm16).unwrap(),
            (
                StreamFormat::new(16_000, 1, SampleFormat::I16),
                Encoding::I16
            )
        );
        let pcm24in32 = RawMixFormat {
            bits_per_sample: 32,
            block_align: 8,
            channels: 2,
            sample_rate: 44_100,
            tag: WAVE_FORMAT_EXTENSIBLE,
            valid_bits: Some(24),
            sub_format: Some(SubFormat::Pcm),
        };
        assert_eq!(
            decode_mix_format(&pcm24in32).unwrap(),
            (
                StreamFormat::new(44_100, 2, SampleFormat::I32),
                Encoding::I32
            )
        );
        let float_tag = RawMixFormat {
            tag: WAVE_FORMAT_IEEE_FLOAT,
            valid_bits: None,
            sub_format: None,
            ..float_stereo()
        };
        assert!(decode_mix_format(&float_tag).is_ok());
    }

    #[test]
    fn formats_that_cannot_be_converted_exactly_are_refused_not_guessed() {
        let packed24 = RawMixFormat {
            bits_per_sample: 24,
            block_align: 6,
            valid_bits: Some(24),
            sub_format: Some(SubFormat::Pcm),
            ..float_stereo()
        };
        let compressed = RawMixFormat {
            sub_format: Some(SubFormat::Other),
            ..float_stereo()
        };
        let bad_align = RawMixFormat {
            block_align: 4,
            ..float_stereo()
        };
        let no_channels = RawMixFormat {
            channels: 0,
            block_align: 0,
            ..float_stereo()
        };
        let silly_rate = RawMixFormat {
            sample_rate: 0,
            ..float_stereo()
        };
        for raw in [packed24, compressed, bad_align, no_channels, silly_rate] {
            assert!(
                matches!(decode_mix_format(&raw), Err(TapError::FormatUnsupported(_))),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn a_channel_count_beyond_any_real_endpoint_is_refused() {
        let wide = |channels: u16| RawMixFormat {
            channels,
            block_align: channels.saturating_mul(4),
            ..float_stereo()
        };
        for ok in [1, 2, 6, 8, MAX_CHANNELS] {
            assert_eq!(decode_mix_format(&wide(ok)).unwrap().0.channels, ok);
        }
        // 16 383 x 4 bytes fits block_align, and would size the scratch
        // buffer at over 600 MB for a 200 ms engine buffer.
        for absurd in [MAX_CHANNELS + 1, 16_383] {
            let e = decode_mix_format(&wide(absurd)).unwrap_err();
            assert!(
                matches!(&e, TapError::FormatUnsupported(m) if m.contains("channels")),
                "{e}"
            );
        }
    }

    #[test]
    fn conversion_scales_each_encoding_into_unit_range() {
        let mut out = [9.0_f32; 4];
        let bytes: Vec<u8> = [i16::MIN, 0, 16_384, i16::MAX]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(convert_to_f32(Encoding::I16, &bytes, &mut out), 4);
        assert_eq!(out[0], -1.0);
        assert_eq!(out[1], 0.0);
        assert_eq!(out[2], 0.5);
        assert!((out[3] - 1.0).abs() < 1e-4);

        let bytes: Vec<u8> = [i32::MIN, 1 << 30]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(convert_to_f32(Encoding::I32, &bytes, &mut out), 2);
        assert_eq!(&out[..2], &[-1.0, 0.5]);

        let bytes: Vec<u8> = [0.25_f32, -2.0, f32::NAN, 3.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(convert_to_f32(Encoding::F32, &bytes, &mut out), 4);
        assert_eq!(out, [0.25, -1.0, 0.0, 1.0], "hot mix clamped, NaN zeroed");
    }

    #[test]
    fn conversion_never_writes_past_the_destination_or_a_partial_sample() {
        let mut out = [7.0_f32; 2];
        let bytes = [0u8; 4 * 3 + 1];
        assert_eq!(convert_to_f32(Encoding::F32, &bytes, &mut out), 2);
        let mut big = [7.0_f32; 8];
        assert_eq!(convert_to_f32(Encoding::F32, &bytes, &mut big), 3);
        assert_eq!(big[3], 7.0);
    }

    // ---- packet clock

    const RATE: u32 = 48_000;

    fn bridge(host_ns: u64, qpc_ns: u64) -> ClockBridge {
        ClockBridge {
            host_before: host_ns,
            qpc_ns,
            host_after: host_ns,
        }
    }

    fn packet(pos: u64, frames: u32, qpc_ns: u64, native_flags: u32) -> PacketMeta {
        PacketMeta {
            frames,
            native_flags,
            device_position: pos,
            qpc_100ns: qpc_ns / 100,
        }
    }

    #[test]
    fn a_clean_stream_maps_qpc_onto_the_host_clock_with_no_flags() {
        // host = qpc + 5 ms.
        let mut c = PacketClock::new(RATE);
        let m = c.map(
            packet(0, 480, 1_000_000_000, 0),
            bridge(1_015_000_000, 1_010_000_000),
        );
        assert_eq!(m.ts, CaptureTimestamp::new(0, 1_005_000_000));
        assert!(m.flags.is_empty());
        assert_eq!(m.pad_frames, 0);
        let m = c.map(
            packet(480, 480, 1_010_000_000, 0),
            bridge(1_030_000_000, 1_025_000_000),
        );
        assert_eq!(m.ts, CaptureTimestamp::new(480, 1_015_000_000));
        assert!(m.flags.is_empty(), "delivery jitter is not a gap");
        assert_eq!(c.delivered(), 960);
    }

    #[test]
    fn qpc_pause_pads_contiguous_device_positions() {
        let mut c = PacketClock::loopback(RATE);
        c.map(
            packet(0, 480, 1_000_000_000, 0),
            bridge(990_000_000, 990_000_000),
        );
        let m = c.map(
            packet(480, 480, 11_010_000_000, 0),
            bridge(11_000_000_000, 11_000_000_000),
        );
        assert!(!m.outage);
        assert_eq!(m.pad_frames, 10 * u64::from(RATE));
        assert_eq!(m.pad_ts, CaptureTimestamp::new(480, 1_010_000_000));
        assert_eq!(m.ts, CaptureTimestamp::new(480_480, 11_010_000_000));
        assert_eq!(m.flags, FrameFlags::DISCONTINUITY);

        let next = c.map(
            packet(960, 480, 11_020_000_000, 0),
            bridge(11_010_000_000, 11_010_000_000),
        );
        assert_eq!(next.ts, CaptureTimestamp::new(480_960, 11_020_000_000));
        assert_eq!(next.pad_frames, 0);
        assert!(next.flags.is_empty());
    }

    #[test]
    fn a_loopback_pause_counts_a_device_position_gap_only_once() {
        let mut c = PacketClock::loopback(RATE);
        c.map(
            packet(0, 480, 1_000_000_000, 0),
            bridge(990_000_000, 990_000_000),
        );
        let m = c.map(
            packet(5_280, 480, 2_010_000_000, 0),
            bridge(2_000_000_000, 2_000_000_000),
        );
        assert_eq!(m.pad_frames, u64::from(RATE));
        assert_eq!(m.ts, CaptureTimestamp::new(48_480, 2_010_000_000));
    }

    #[test]
    fn a_lone_forward_loopback_stamp_does_not_insert_silence() {
        let mut c = PacketClock::loopback(RATE);
        let m = run(
            &mut c,
            0,
            &[
                Step {
                    captured: 1_000_000_000,
                    arrival: 990_000_000,
                    native: 0,
                },
                Step {
                    captured: 1_060_000_000,
                    arrival: 1_000_000_000,
                    native: 0,
                },
                Step {
                    captured: 1_020_000_000,
                    arrival: 1_010_000_000,
                    native: 0,
                },
            ],
        );
        assert!(m.iter().all(|packet| packet.pad_frames == 0));
        assert_eq!(flagged(&m), vec![1]);
    }

    #[test]
    fn native_flags_map_one_to_one_and_stay_distinct() {
        let mut c = PacketClock::new(RATE);
        let silent = c.map(
            packet(0, 480, 1_000_000_000, AUDCLNT_SILENT),
            bridge(1_010_000_000, 1_010_000_000),
        );
        assert_eq!(silent.flags, FrameFlags::SILENT);
        let disc = c.map(
            packet(480, 480, 1_010_000_000, AUDCLNT_DISCONTINUITY),
            bridge(1_020_000_000, 1_020_000_000),
        );
        assert_eq!(disc.flags, FrameFlags::DISCONTINUITY);
        assert_eq!(
            disc.pad_frames, 0,
            "a flagged glitch with no position gap pads nothing"
        );
        let ts_err = c.map(
            packet(960, 480, 1_020_000_000, AUDCLNT_TIMESTAMP_ERROR),
            bridge(1_031_000_000, 1_031_000_000),
        );
        assert_eq!(ts_err.flags, FrameFlags::TIMESTAMP_ERROR);
        assert_eq!(
            ts_err.ts.host_ns, 1_020_000_000,
            "uncertain timing falls back to the expected position, not arrival"
        );
    }

    #[test]
    fn native_bits_are_translated_not_passed_through() {
        // WASAPI's SILENT is 0x2, which is the seam's DISCONTINUITY bit.
        let mut c = PacketClock::new(RATE);
        let m = c.map(
            packet(0, 480, 1_000_000_000, 0x2),
            bridge(1_010_000_000, 1_010_000_000),
        );
        assert_eq!(m.flags, FrameFlags::SILENT);
        let m = c.map(
            packet(480, 480, 1_010_000_000, 0x1),
            bridge(1_020_000_000, 1_020_000_000),
        );
        assert_eq!(m.flags, FrameFlags::DISCONTINUITY);
    }

    #[test]
    fn a_device_position_gap_is_padded_and_flagged_so_the_timeline_holds() {
        let mut c = PacketClock::new(RATE);
        c.map(
            packet(0, 480, 1_000_000_000, 0),
            bridge(1_010_000_000, 1_010_000_000),
        );
        // 4800 frames (100 ms) went missing before this packet.
        let m = c.map(
            packet(5_280, 480, 1_110_000_000, 0),
            bridge(1_120_000_000, 1_120_000_000),
        );
        assert_eq!(m.pad_frames, 4_800);
        assert!(m.flags.contains(FrameFlags::DISCONTINUITY));
        assert_eq!(m.pad_ts, CaptureTimestamp::new(480, 1_010_000_000));
        assert_eq!(m.ts, CaptureTimestamp::new(5_280, 1_110_000_000));
        assert_eq!(
            c.delivered(),
            5_760,
            "delivered count tracks the device position"
        );
        assert_eq!(c.pad_chunk_ts(&m, 2_400).host_ns, 1_060_000_000);
    }

    #[test]
    fn an_outage_longer_than_the_pad_ceiling_is_reported_not_padded() {
        let mut c = PacketClock::new(RATE);
        c.map(
            packet(0, 480, 1_000_000_000, 0),
            bridge(1_010_000_000, 1_010_000_000),
        );
        let gap = u64::from(RATE) * (MAX_PAD_SECONDS + 1);
        let m = c.map(
            packet(480 + gap, 480, 12_000_000_000, 0),
            bridge(12_010_000_000, 12_010_000_000),
        );
        assert_eq!(m.pad_frames, 0);
        assert!(m.outage);
        assert!(m.flags.contains(FrameFlags::DISCONTINUITY));
        assert_eq!(m.ts.device_frames, 480, "device_frames never jumps");
    }

    #[test]
    fn a_position_that_goes_backwards_is_uncertain_timing() {
        let mut c = PacketClock::new(RATE);
        c.map(
            packet(960, 480, 1_000_000_000, 0),
            bridge(1_010_000_000, 1_010_000_000),
        );
        let m = c.map(
            packet(0, 480, 1_010_000_000, 0),
            bridge(1_020_000_000, 1_020_000_000),
        );
        assert!(
            m.flags
                .contains(FrameFlags::DISCONTINUITY | FrameFlags::TIMESTAMP_ERROR)
        );
        assert_eq!(m.pad_frames, 0);
    }

    #[test]
    fn host_stamps_never_go_backwards_even_when_native_time_does() {
        let mut c = PacketClock::new(RATE);
        let a = c.map(
            packet(0, 480, 1_000_000_000, 0),
            bridge(1_010_000_000, 1_010_000_000),
        );
        // QPC position earlier than the previous packet's.
        let b = c.map(
            packet(480, 480, 900_000_000, 0),
            bridge(1_011_000_000, 1_011_000_000),
        );
        assert!(b.flags.contains(FrameFlags::TIMESTAMP_ERROR));
        assert!(b.ts.is_monotonic_after(&a.ts));
    }

    #[test]
    fn stale_future_or_unbridged_stamps_are_flagged_and_placed_before_the_read() {
        // Packet stamped 2 s ago.
        let mut c = PacketClock::new(RATE);
        let m = c.map(
            packet(0, 480, 1_000_000_000, 0),
            bridge(3_000_000_000, 3_000_000_000),
        );
        assert!(m.flags.contains(FrameFlags::TIMESTAMP_ERROR));
        // Nothing to extrapolate from: the latest instant the first frame can
        // have been captured, the read time less the packet's duration.
        assert_eq!(m.ts.host_ns, 2_990_000_000);
        // Packet stamped further ahead than any presentation latency.
        let mut c = PacketClock::new(RATE);
        let m = c.map(
            packet(0, 480, 1_150_000_000, 0),
            bridge(1_000_000_000, 1_000_000_000),
        );
        assert!(m.flags.contains(FrameFlags::TIMESTAMP_ERROR));
        assert_eq!(m.ts.host_ns, 990_000_000);
        // A bridge read too wide to trust, with no earlier offset.
        let mut c = PacketClock::new(RATE);
        let wide = ClockBridge {
            host_before: 1_000_000_000,
            qpc_ns: 1_000_000_000,
            host_after: 1_000_000_000 + MAX_BRIDGE_NS + 1,
        };
        let m = c.map(packet(0, 480, 999_000_000, 0), wide);
        assert!(m.flags.contains(FrameFlags::TIMESTAMP_ERROR));
    }

    #[test]
    fn loopback_presentation_stamps_ahead_of_the_read_are_kept() {
        // Observed on hardware: loopback packets carry a QPC ~20 ms after the
        // moment they are read.
        let mut c = PacketClock::new(RATE);
        let m = c.map(
            packet(0, 480, 1_019_900_000, 0),
            bridge(1_000_000_000, 1_000_000_000),
        );
        assert!(m.flags.is_empty(), "{:?}", m.flags);
        assert_eq!(m.ts.host_ns, 1_019_900_000);
        let m = c.map(
            packet(480, 480, 1_029_900_000, 0),
            bridge(1_010_000_000, 1_010_000_000),
        );
        assert!(m.flags.is_empty());
        assert_eq!(m.ts.host_ns, 1_029_900_000);
    }

    #[test]
    fn an_offset_that_moves_marks_timing_uncertain() {
        let mut c = PacketClock::new(RATE);
        c.map(
            packet(0, 480, 1_000_000_000, 0),
            bridge(1_010_000_000, 1_010_000_000),
        );
        let m = c.map(
            packet(480, 480, 1_010_000_000, 0),
            bridge(1_021_000_000, 1_020_000_000),
        );
        assert!(m.flags.contains(FrameFlags::TIMESTAMP_ERROR));
    }

    // ---- packet clock: recovery from a single fault (review finding A1)

    /// 10 ms packets at 48 kHz.
    const PERIOD_NS: u64 = 10_000_000;

    /// One packet of a synthetic stream: captured at `captured` (its first
    /// frame, on the QPC = host clock) and read at `arrival`.
    struct Step {
        captured: u64,
        arrival: u64,
        native: u32,
    }

    /// Feed `steps` as consecutive 480-frame packets; return what was mapped.
    fn run(c: &mut PacketClock, first_pos: u64, steps: &[Step]) -> Vec<Mapped> {
        steps
            .iter()
            .enumerate()
            .map(|(k, s)| {
                c.map(
                    packet(first_pos + k as u64 * 480, 480, s.captured, s.native),
                    bridge(s.arrival, s.arrival),
                )
            })
            .collect()
    }

    /// A microphone-like stream: stamps `latency` in the past of each read.
    fn mic_stream(n: u64, latency: u64, fault_at: Option<u64>) -> Vec<Step> {
        (0..n)
            .map(|k| {
                let arrival = 2_000_000_000 + k * PERIOD_NS;
                Step {
                    captured: arrival - latency,
                    arrival,
                    native: if Some(k) == fault_at {
                        AUDCLNT_TIMESTAMP_ERROR
                    } else {
                        0
                    },
                }
            })
            .collect()
    }

    fn flagged(m: &[Mapped]) -> Vec<usize> {
        m.iter()
            .enumerate()
            .filter(|(_, m)| m.flags.contains(FrameFlags::TIMESTAMP_ERROR))
            .map(|(k, _)| k)
            .collect()
    }

    fn assert_non_decreasing(m: &[Mapped]) {
        for w in m.windows(2) {
            assert!(
                w[1].ts.is_monotonic_after(&w[0].ts),
                "{:?} then {:?}",
                w[0].ts,
                w[1].ts
            );
        }
    }

    #[test]
    fn one_native_timestamp_error_on_a_mic_leg_recovers_on_the_next_packet() {
        // Read 15 ms after capture: longer than one packet, as a real mic is.
        let steps = mic_stream(200, 15_000_000, Some(3));
        let mut c = PacketClock::new(RATE);
        let m = run(&mut c, 0, &steps);
        assert_eq!(flagged(&m), vec![3], "only the faulty packet is flagged");
        for (k, (m, s)) in m.iter().zip(&steps).enumerate() {
            // The fault's stamp comes from the expected position, which here
            // is exactly when it was captured.
            assert_eq!(m.ts.host_ns, s.captured, "packet {k}");
        }
        assert_non_decreasing(&m);
    }

    #[test]
    fn a_fault_on_the_very_first_packet_does_not_poison_the_stream() {
        // No earlier stamp to extrapolate from, and a read latency of 2.5
        // packets, the case an arrival-time anchor never recovers from.
        let steps = mic_stream(100, 25_000_000, Some(0));
        let mut c = PacketClock::new(RATE);
        let m = run(&mut c, 0, &steps);
        let f = flagged(&m);
        assert!(f.len() <= 2 && f.iter().all(|k| *k < 2), "{f:?}");
        for (m, s) in m.iter().zip(&steps).skip(2) {
            assert_eq!(m.ts.host_ns, s.captured);
        }
        assert_non_decreasing(&m);
    }

    #[test]
    fn a_capture_thread_stall_over_a_second_keeps_the_device_stamps() {
        // The thread stalls for 1.3 s after packet 9. The 200 ms engine
        // buffer holds packets 10..=29, which are then read in one go, each
        // older than the 1 s staleness bound but agreeing with the packet
        // before it; the engine dropped the next 110 packets (a position gap,
        // padded), and packets from 140 on are read fresh again.
        let at = |k: u64| 2_000_000_000 + k * PERIOD_NS;
        let resume = at(10) + 1_300_000_000;
        let mut c = PacketClock::new(RATE);
        let mut out = Vec::new();
        for k in (0..30).chain(140..180) {
            let arrival = match k {
                0..10 => at(k) + 12_000_000,
                10..30 => resume,
                _ => at(k) + 12_000_000,
            };
            let m = c.map(packet(k * 480, 480, at(k), 0), bridge(arrival, arrival));
            assert!(!m.flags.contains(FrameFlags::TIMESTAMP_ERROR), "k={k}");
            assert_eq!(m.ts.host_ns, at(k), "k={k}");
            assert_eq!(m.pad_frames, if k == 140 { 110 * 480 } else { 0 }, "k={k}");
            out.push(m);
        }
        assert_non_decreasing(&out);
    }

    #[test]
    fn resuming_after_a_long_gap_re_anchors_within_one_packet() {
        // The device timeline jumps 30 s ahead with the position contiguous
        // (the device clock stopped, QPC did not): one packet is flagged, the
        // ones after it carry the new timeline unflagged.
        let mut steps = mic_stream(40, 12_000_000, None);
        for s in &mut steps[20..] {
            s.captured += 30_000_000_000;
            s.arrival += 30_000_000_000;
        }
        let mut c = PacketClock::new(RATE);
        let m = run(&mut c, 0, &steps);
        assert_eq!(flagged(&m), vec![20]);
        for (m, s) in m.iter().zip(&steps).skip(21) {
            assert_eq!(m.ts.host_ns, s.captured);
        }
        assert_non_decreasing(&m);
    }

    #[test]
    fn a_small_backwards_qpc_step_is_taken_as_it_is() {
        // 4 ms back: inside the tolerance, and still after the previous
        // packet, so it is delivered as the device stamped it.
        let mut steps = mic_stream(40, 12_000_000, None);
        for s in &mut steps[20..] {
            s.captured -= 4_000_000;
        }
        let mut c = PacketClock::new(RATE);
        let m = run(&mut c, 0, &steps);
        assert_eq!(flagged(&m), Vec::<usize>::new());
        for (m, s) in m.iter().zip(&steps) {
            assert_eq!(m.ts.host_ns, s.captured);
        }
        assert_non_decreasing(&m);
    }

    #[test]
    fn a_large_backwards_step_is_flagged_and_never_delivered_backwards() {
        // 60 ms back. The stamps cannot be delivered as they are without host
        // time going backwards, so they are held at the previous stamp
        // (flagged) until real time passes it: 60 ms at 10 ms a packet.
        let mut steps = mic_stream(40, 12_000_000, None);
        for s in &mut steps[20..] {
            s.captured -= 60_000_000;
        }
        let mut c = PacketClock::new(RATE);
        let m = run(&mut c, 0, &steps);
        assert_eq!(flagged(&m), (20..27).collect::<Vec<_>>());
        for (m, s) in m.iter().zip(&steps).skip(27) {
            assert_eq!(m.ts.host_ns, s.captured);
        }
        assert_non_decreasing(&m);
    }

    #[test]
    fn loopback_packets_read_in_pairs_and_stamped_together_flag_nothing() {
        // Observed on this machine under load (W4 smoke run 1): the system
        // leg read packets two to a wakeup and its stamps strayed from the
        // position timeline by up to 9.98 ms, as if each pair carried the
        // time of the engine pass that produced it. Every second packet here
        // is stamped 20 us after the one before it, the next one back on time.
        let mut c = PacketClock::loopback(RATE);
        let steps: Vec<Step> = (0..2_000u64)
            .map(|k| {
                let on_time = 2_000_000_000 + k * PERIOD_NS + 19_900_000;
                let paired = k % 2 == 1 && k % 6 != 5;
                Step {
                    captured: if paired {
                        on_time - PERIOD_NS + 20_000
                    } else {
                        on_time
                    },
                    arrival: 2_000_000_000 + (k | 1) * PERIOD_NS,
                    native: 0,
                }
            })
            .collect();
        let m = run(&mut c, 0, &steps);
        assert!(m.iter().all(|packet| packet.pad_frames == 0));
        assert_eq!(flagged(&m), Vec::<usize>::new());
        for (m, s) in m.iter().zip(&steps) {
            assert_eq!(m.ts.host_ns, s.captured);
        }
    }

    #[test]
    fn steady_streams_with_jitter_flag_nothing() {
        // Mic: in the past by about a packet; loopback: ~20 ms ahead (W1's
        // observation). Both with +-300 us of stamp and read jitter.
        for (ahead, behind) in [(0, 11_000_000), (19_900_000, 0)] {
            let mut c = PacketClock::new(RATE);
            let steps: Vec<Step> = (0..2_000u64)
                .map(|k| {
                    let jitter = (k * 7_919 % 600) * 1_000;
                    let arrival = 2_000_000_000 + k * PERIOD_NS + jitter;
                    let on_timeline = 2_000_000_000 + k * PERIOD_NS + ahead - behind;
                    Step {
                        captured: on_timeline + (k * 104_729 % 600) * 1_000,
                        arrival,
                        native: 0,
                    }
                })
                .collect();
            let m = run(&mut c, 0, &steps);
            assert_eq!(flagged(&m), Vec::<usize>::new(), "ahead={ahead}");
            for (m, s) in m.iter().zip(&steps) {
                assert_eq!(m.ts.host_ns, s.captured);
            }
        }
    }

    #[test]
    fn a_position_gap_whose_stamp_did_not_move_does_not_hold_the_stream_back() {
        // 500 ms missing by position, but the stamp only 10 ms on (a lagging
        // QPC): the timeline cannot be trusted, and the fallback must not be
        // put 500 ms ahead, where the packets after it could not follow.
        let mut c = PacketClock::new(RATE);
        let mut out = vec![c.map(
            packet(0, 480, 1_000_000_000, 0),
            bridge(1_012_000_000, 1_012_000_000),
        )];
        for k in 1..40u64 {
            let pos = 480 + 24_000 + (k - 1) * 480;
            let captured = 1_000_000_000 + k * PERIOD_NS;
            out.push(c.map(
                packet(pos, 480, captured, 0),
                bridge(captured + 12_000_000, captured + 12_000_000),
            ));
        }
        let f = flagged(&out);
        assert!(f.len() <= 2 && f.iter().all(|k| *k < 3), "{f:?}");
        for (k, m) in out.iter().enumerate().skip(3) {
            assert_eq!(m.ts.host_ns, 1_000_000_000 + k as u64 * PERIOD_NS);
        }
        assert_non_decreasing(&out);
    }

    #[test]
    fn a_loopback_leg_twenty_ms_ahead_recovers_from_a_fault_too() {
        let mut c = PacketClock::new(RATE);
        let steps: Vec<Step> = (0..50u64)
            .map(|k| {
                let arrival = 2_000_000_000 + k * PERIOD_NS;
                Step {
                    captured: arrival + 19_900_000,
                    arrival,
                    native: if k == 7 { AUDCLNT_TIMESTAMP_ERROR } else { 0 },
                }
            })
            .collect();
        let m = run(&mut c, 0, &steps);
        assert_eq!(flagged(&m), vec![7]);
        for (k, (m, s)) in m.iter().zip(&steps).enumerate() {
            if k != 7 {
                assert_eq!(m.ts.host_ns, s.captured, "packet {k}");
            }
        }
        // The fault is stamped early (no later than its read less its own
        // duration), never later than the packet after it.
        assert!(m[7].ts.host_ns <= steps[8].captured);
        assert_non_decreasing(&m);
    }

    // ---- padding stamps (review finding A3)

    /// Every stamp the capture loop hands the sink for one mapped packet, in
    /// order, chunking padding at `chunk` frames as capture.rs does.
    fn sink_stamps(c: &PacketClock, m: &Mapped, chunk: u64) -> Vec<CaptureTimestamp> {
        let mut out = Vec::new();
        let mut done = 0;
        while done < m.pad_frames {
            out.push(c.pad_chunk_ts(m, done));
            done += (m.pad_frames - done).min(chunk);
        }
        out.push(m.ts);
        out
    }

    #[test]
    fn pad_chunk_stamps_never_run_past_the_packet_after_them() {
        // The reviewer's case: 24 000 frames (500 ms) missing by position,
        // but the stamp only 10 ms on. Padding chunked by a 200 ms buffer.
        let mut c = PacketClock::new(RATE);
        let first = c.map(
            packet(0, 480, 1_000_000_000, 0),
            bridge(1_000_000_000, 1_000_000_000),
        );
        let m = c.map(
            packet(480 + 24_000, 480, 1_010_000_000, 0),
            bridge(1_010_000_000, 1_010_000_000),
        );
        assert_eq!(m.pad_frames, 24_000);
        let stamps = sink_stamps(&c, &m, 9_600);
        assert_eq!(stamps.len(), 4);
        let mut prev = first.ts;
        for ts in stamps {
            assert!(ts.is_monotonic_after(&prev), "{ts:?} after {prev:?}");
            prev = ts;
        }
    }

    #[test]
    fn padding_starts_where_the_previous_packet_ended() {
        // 100 ms missing, and the stamp says only 60 ms passed: the pad may
        // not start inside the previous packet (its first frame is 1.000 s,
        // its last ends at 1.010 s).
        let mut c = PacketClock::new(RATE);
        c.map(
            packet(0, 480, 1_000_000_000, 0),
            bridge(1_012_000_000, 1_012_000_000),
        );
        // A position reset first, so the packets around the gap are a fresh
        // timeline whose stamps the clock cannot fully corroborate.
        let reset = c.map(
            packet(0, 480, 1_010_000_000, 0),
            bridge(1_022_000_000, 1_022_000_000),
        );
        let m = c.map(
            packet(480 + 4_800, 480, 1_080_000_000, 0),
            bridge(1_092_000_000, 1_092_000_000),
        );
        assert_eq!(m.pad_frames, 4_800);
        let reset_end = reset.ts.host_ns + 10_000_000;
        assert_eq!(
            m.pad_ts.host_ns, reset_end,
            "anchored at the end, not the start"
        );
        for ts in sink_stamps(&c, &m, 1_000) {
            assert!(
                ts.host_ns >= reset_end && ts.host_ns <= m.ts.host_ns,
                "{ts:?}"
            );
        }
    }

    // ---- delivery (review finding A4)

    #[derive(Default)]
    struct Recorder {
        /// (samples, stamp, flags, all zeros)
        calls: Vec<(usize, CaptureTimestamp, FrameFlags, bool)>,
    }

    impl crate::frames::FrameSink for Recorder {
        fn on_frames(&mut self, pcm: &[f32], ts: CaptureTimestamp, flags: FrameFlags) {
            self.calls
                .push((pcm.len(), ts, flags, pcm.iter().all(|s| *s == 0.0)));
        }
        fn on_error(&mut self, _: TapError) {}
    }

    const STEREO_F32: Layout = Layout {
        encoding: Encoding::F32,
        channels: 2,
        block_align: 8,
    };

    fn loud(frames: usize) -> Vec<u8> {
        (0..frames * 2).flat_map(|_| 0.5f32.to_le_bytes()).collect()
    }

    /// Deliver 480-frame packets at `positions` (with their bytes and native
    /// flags), stamped on a clean 48 kHz timeline read 12 ms late.
    fn deliver_all(
        scratch_frames: usize,
        packets: &[(u64, PacketBytes<'_>, u32)],
    ) -> (Vec<Delivery>, Recorder, CaptureStats, PacketClock) {
        let mut c = PacketClock::new(RATE);
        let counters = CaptureCounters::default();
        let mut scratch = vec![0.0; scratch_frames * 2];
        let mut sink = Recorder::default();
        let outcomes = packets
            .iter()
            .map(|(pos, bytes, native)| {
                let qpc = 1_000_000_000 + pos * 1_000_000_000 / 48_000;
                deliver(
                    &mut c,
                    packet(*pos, 480, qpc, *native),
                    bridge(qpc + 12_000_000, qpc + 12_000_000),
                    *bytes,
                    STEREO_F32,
                    &mut scratch,
                    &mut sink,
                    &counters,
                )
            })
            .collect();
        (outcomes, sink, counters.snapshot(), c)
    }

    #[test]
    fn review3_worker_reports_failure_before_blocked_native_stop()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::testing::SinkHandle;
        use std::sync::mpsc;
        use std::time::Duration;

        let sink = SinkHandle::new();
        let mut report = sink.sink();
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            finish_worker(
                || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                },
                || {
                    report.on_error(TapError::CaptureWorkerStopped(
                        "injected wait failure".into(),
                    ))
                },
            );
        });
        entered.recv_timeout(Duration::from_secs(2))?;
        let errors = sink.errors();
        release.send(())?;
        worker.join().map_err(|_| "fixture panicked")?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        Ok(())
    }

    #[test]
    fn review3_hour_between_reads_is_an_outage() {
        let mut clock = PacketClock::loopback(RATE);
        let counters = CaptureCounters::default();
        let mut sink = Recorder::default();
        let mut scratch = [0.0; 960];
        let pcm = loud(480);
        for (pos, qpc, expected) in [
            (0, 1_000_000_000, Delivery::Delivered),
            (480, 3_601_010_000_000, Delivery::Outage),
        ] {
            let read = qpc - 10_000_000;
            // Accept silence by length so a regression never allocates or
            // materializes the hour of samples during the red run.
            struct SpanSink<'a>(&'a mut Recorder);
            impl crate::FrameSink for SpanSink<'_> {
                fn on_frames(&mut self, pcm: &[f32], ts: CaptureTimestamp, flags: FrameFlags) {
                    crate::FrameSink::on_frames(self.0, pcm, ts, flags);
                }
                fn on_silence_gap(&mut self, _: u64) -> bool {
                    true
                }
                fn on_error(&mut self, _: TapError) {}
            }
            assert_eq!(
                deliver(
                    &mut clock,
                    packet(pos, 480, qpc, 0),
                    bridge(read, read),
                    PacketBytes::Data(&pcm),
                    STEREO_F32,
                    &mut scratch,
                    &mut SpanSink(&mut sink),
                    &counters,
                ),
                expected,
            );
        }
        assert_eq!(counters.snapshot().padded_frames, 0);
        assert_eq!(sink.calls.len(), 1);
    }

    #[test]
    fn thirty_seconds_without_loopback_packets_keeps_the_full_interval() {
        let mut clock = PacketClock::loopback(RATE);
        let first = 1_000_000_000;
        clock.map(packet(0, 480, first, 0), bridge(first, first));
        let resumed = first + 30_010_000_000;
        let mapped = clock.map_packet(packet(480, 480, resumed, 0), bridge(resumed, resumed), true);
        assert_eq!(mapped.pad_frames, 30 * u64::from(RATE));
    }

    #[test]
    fn rate_estimate_resolves_independent_clocks_and_restarts_after_a_glitch() {
        let mut fast = PacketClock::new(RATE);
        let mut slow = PacketClock::new(RATE);
        for clock in [&mut fast, &mut slow] {
            assert_eq!(clock.measure_rate(0, 0, FrameFlags::empty()), 0);
        }
        let a = fast.measure_rate(1_440_144, 30_000_000_000, FrameFlags::SILENT);
        let b = slow.measure_rate(1_439_856, 30_000_000_000, FrameFlags::empty());
        assert_eq!((a, b), (48_004_800_000, 47_995_200_000));
        assert_eq!(
            fast.measure_rate(1_441_000, 30_010_000_000, FrameFlags::TIMESTAMP_ERROR),
            0
        );
        assert_eq!(
            fast.measure_rate(2_880_000, 60_010_000_000, FrameFlags::empty()),
            0
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(256))]
        #[test]
        fn packet_observations_advance_one_timeline(
            pause_periods in 3..300u64,
            catchup_percent in 1..=100u64,
            events in proptest::collection::vec((0..4u8, 3..100u64, proptest::bool::ANY), 1..100)
        ) {
            let mut clock = PacketClock::loopback(RATE);
            let mut host = 1_000_000_000;
            let mut device = 0;
            let mut total = 0;
            clock.map_packet(packet(device, 480, host, 0), bridge(host, host), true);
            // Seed every sequence with a pause followed by later partial
            // position catch-up and a distinct 10 ms loss.
            let credit = pause_periods * 480;
            host += (pause_periods + 1) * 10_000_000;
            device += 480;
            let resumed = clock.map_packet(packet(device, 480, host, 0), bridge(host, host), true);
            proptest::prop_assert_eq!(resumed.pad_frames, credit);
            host += 20_000_000;
            device += 960 + credit * catchup_percent / 100;
            let mut mapped = clock.map_packet(packet(device, 480, host, 0), bridge(host, host), true);
            proptest::prop_assert_eq!(mapped.pad_frames, 480);
            total += 1_440 + credit;
            proptest::prop_assert_eq!(mapped.ts.device_frames, total);
            for (kind, periods, silent) in events {
                device += 480;
                host += 10_000_000;
                total += 480;
                let mut flags = if silent { AUDCLNT_SILENT } else { 0 };
                let missing = match kind {
                    0 => {
                        host += periods * 10_000_000;
                        // Require valid stamps on both sides of a quiet interval.
                        if mapped.flags.contains(FrameFlags::TIMESTAMP_ERROR) {
                            device += periods * 480;
                        }
                        periods * 480
                    }
                    1 => {
                        flags |= AUDCLNT_TIMESTAMP_ERROR;
                        0
                    }
                    2 => {
                        flags |= AUDCLNT_DISCONTINUITY;
                        host += periods * 10_000_000;
                        device += periods * 480;
                        periods * 480
                    }
                    _ => 0,
                };
                // Bad positions must contribute only the packet's frame count.
                let observed = if kind == 1 { device + periods * 480 } else { device };
                mapped = clock.map_packet(packet(observed, 480, host, flags), bridge(host, host), true);
                proptest::prop_assert!(!mapped.outage);
                proptest::prop_assert_eq!(mapped.flags.contains(FrameFlags::SILENT), silent);
                proptest::prop_assert_eq!(mapped.pad_frames, missing);
                total += missing;
                proptest::prop_assert_eq!(mapped.ts.device_frames, total);
                proptest::prop_assert_eq!(clock.delivered(), total + 480);
            }
        }
    }

    #[test]
    fn uncertain_position_cannot_insert_or_poison_a_gap() {
        let mut clock = PacketClock::loopback(RATE);
        let mut results = Vec::new();
        for (position, time, flags) in [
            (0, 1_000_000_000, 0),
            (48_480, 1_010_000_000, AUDCLNT_TIMESTAMP_ERROR),
            (960, 1_020_000_000, 0),
        ] {
            results.push(clock.map_packet(
                packet(position, 480, time, flags),
                bridge(time, time),
                true,
            ));
        }
        assert_eq!(
            results.iter().map(|packet| packet.pad_frames).sum::<u64>(),
            0
        );
        assert_eq!(clock.delivered(), 1_440);
        assert!(
            !results
                .last()
                .is_some_and(|packet| packet.flags.contains(FrameFlags::TIMESTAMP_ERROR))
        );
    }

    #[test]
    fn partial_device_position_catchup_consumes_only_the_overlapping_credit() {
        let mut clock = PacketClock::loopback(RATE);
        let mapped: Vec<_> = [
            (0, 1_000_000_000),
            (480, 2_010_000_000),
            (1_632, 2_030_000_000),
        ]
        .into_iter()
        .map(|(pos, qpc)| clock.map(packet(pos, 480, qpc, 0), bridge(qpc, qpc)))
        .collect();
        assert_eq!(mapped.iter().map(|m| m.pad_frames).sum::<u64>(), 48_480);
    }

    #[test]
    fn review3_position_catchup_does_not_pad_the_same_pause_twice() {
        let mut clock = PacketClock::loopback(RATE);
        let mapped: Vec<_> = [
            (0, 1_000_000_000),
            (480, 2_010_000_000),
            (960, 2_020_000_000),
            (49_440, 2_030_000_000),
        ]
        .into_iter()
        .map(|(pos, qpc)| {
            let read = qpc - 10_000_000;
            clock.map(packet(pos, 480, qpc, 0), bridge(read, read))
        })
        .collect();
        assert_eq!(mapped.iter().map(|m| m.pad_frames).sum::<u64>(), 48_000);
        assert_eq!(clock.delivered(), 48_000 + 4 * 480);
        assert!(
            !mapped
                .last()
                .is_some_and(|m| m.flags.contains(FrameFlags::TIMESTAMP_ERROR))
        );
    }

    #[test]
    fn resumed_loopback_queues_the_gap_before_the_packet() {
        #[derive(Default)]
        struct Sink {
            packets: Recorder,
            gaps: Vec<(usize, u64)>,
        }
        impl crate::FrameSink for Sink {
            fn on_frames(&mut self, pcm: &[f32], ts: CaptureTimestamp, flags: FrameFlags) {
                crate::FrameSink::on_frames(&mut self.packets, pcm, ts, flags);
            }
            fn on_silence_gap(&mut self, samples: u64) -> bool {
                self.gaps.push((self.packets.calls.len(), samples));
                true
            }
            fn on_error(&mut self, _: TapError) {}
        }

        let mut clock = PacketClock::loopback(RATE);
        let mut sink = Sink::default();
        let counters = CaptureCounters::default();
        let mut scratch = [0.0; 960];
        let pcm = loud(480);
        for (pos, qpc) in [(0, 1_000_000_000), (480, 7_010_000_000)] {
            let read = qpc - 10_000_000;
            assert_eq!(
                deliver(
                    &mut clock,
                    packet(pos, 480, qpc, 0),
                    bridge(read, read),
                    PacketBytes::Data(&pcm),
                    STEREO_F32,
                    &mut scratch,
                    &mut sink,
                    &counters,
                ),
                Delivery::Delivered
            );
        }
        assert_eq!(sink.gaps, [(1, 576_000)]);
        assert_eq!(sink.packets.calls.len(), 2);
        assert_eq!(counters.snapshot().padded_frames, 288_000);
    }

    #[test]
    fn a_silent_packet_with_null_data_is_delivered_as_recorded_silence() {
        let data = loud(480);
        let (outcomes, sink, s, _) = deliver_all(
            9_600,
            &[
                (0, PacketBytes::Data(&data), 0),
                (480, PacketBytes::Null, AUDCLNT_SILENT),
                (960, PacketBytes::Data(&data), 0),
            ],
        );
        assert!(outcomes.iter().all(|d| *d == Delivery::Delivered));
        assert_eq!(s.padded_frames, 0, "nothing was padded");
        assert_eq!(s.null_packets, 0);
        assert_eq!((s.packets, s.frames, s.silent_packets), (3, 1_440, 1));
        assert_eq!(sink.calls.len(), 3);
        let (len, _, flags, zeros) = sink.calls[1];
        assert_eq!((len, flags, zeros), (960, FrameFlags::SILENT, true));
        assert!(sink.calls[2].2.is_empty(), "{:?}", sink.calls[2].2);
    }

    #[test]
    fn a_null_packet_that_is_not_silent_is_dropped_and_padded_after() {
        let data = loud(480);
        let (outcomes, sink, s, _) = deliver_all(
            9_600,
            &[
                (0, PacketBytes::Data(&data), 0),
                (480, PacketBytes::Null, 0),
                (960, PacketBytes::Data(&data), 0),
            ],
        );
        assert_eq!(
            outcomes,
            [Delivery::Delivered, Delivery::Dropped, Delivery::Delivered]
        );
        assert_eq!((s.null_packets, s.padded_frames), (1, 480));
        let pad = sink.calls[1];
        assert_eq!((pad.0, pad.2, pad.3), (960, PAD_FLAGS, true));
    }

    #[test]
    fn the_padded_frame_counter_is_exactly_the_padding_delivered() {
        let data = loud(480);
        let mut pos = 0;
        let mut packets = Vec::new();
        let mut gaps = 0;
        for gap in [0u64, 0, 4_800, 0, 2_401, 0, 37] {
            pos += gap;
            gaps += gap;
            packets.push((pos, PacketBytes::Data(&data), 0));
            pos += 480;
        }
        // A small scratch buffer, so padding is chunked.
        let (_, sink, s, clock) = deliver_all(1_000, &packets);
        assert_eq!(s.padded_frames, gaps);
        let padded: usize = sink
            .calls
            .iter()
            .filter(|c| c.2 == PAD_FLAGS)
            .map(|c| c.0 / 2)
            .sum();
        assert_eq!(padded as u64, gaps);
        assert_eq!(clock.delivered(), pos, "sample count tracks the position");
        for w in sink.calls.windows(2) {
            assert!(w[1].1.is_monotonic_after(&w[0].1), "{w:?}");
        }
    }

    // ---- gaps over the pad ceiling (review finding A5)

    #[test]
    fn a_gap_of_exactly_the_ceiling_is_padded() {
        let cap = u64::from(RATE) * MAX_PAD_SECONDS;
        let data = loud(480);
        let (outcomes, _, s, _) = deliver_all(
            9_600,
            &[
                (0, PacketBytes::Data(&data), 0),
                (480 + cap, PacketBytes::Data(&data), 0),
            ],
        );
        assert_eq!(outcomes, [Delivery::Delivered, Delivery::Delivered]);
        assert_eq!(s.padded_frames, cap, "the boundary is inclusive");
    }

    #[test]
    fn a_gap_over_the_ceiling_is_an_outage_and_nothing_is_delivered_misaligned() {
        // One frame over: padding would invent more than ten seconds, and not
        // padding would leave the leg 10 s behind its own host clock for the
        // rest of the take. Neither is delivered; the tap reports an outage.
        let cap = u64::from(RATE) * MAX_PAD_SECONDS;
        let data = loud(480);
        let (outcomes, sink, s, clock) = deliver_all(
            9_600,
            &[
                (0, PacketBytes::Data(&data), 0),
                (480 + cap + 1, PacketBytes::Data(&data), 0),
            ],
        );
        assert_eq!(outcomes, [Delivery::Delivered, Delivery::Outage]);
        assert_eq!(
            sink.calls.len(),
            1,
            "nothing after the gap reached the sink"
        );
        assert_eq!((s.padded_frames, s.packets), (0, 1));
        assert_eq!(clock.delivered(), 480);
    }

    // ---- a panicking sink (review finding A6)

    /// Panics on its second buffer; records errors; optionally panics on
    /// errors too.
    #[derive(Default)]
    struct Fragile {
        buffers: usize,
        errors: Vec<String>,
        transient: usize,
        panic_on_error: bool,
    }

    impl crate::frames::FrameSink for Fragile {
        fn on_frames(&mut self, _: &[f32], _: CaptureTimestamp, _: FrameFlags) {
            self.buffers += 1;
            assert!(self.buffers < 2, "sink bug");
        }
        fn on_error(&mut self, e: TapError) {
            if e.is_transient_device_fault() {
                self.transient += 1;
            }
            self.errors.push(e.to_string());
            assert!(!self.panic_on_error, "sink bug in on_error");
        }
    }

    #[test]
    fn a_panic_in_the_sink_is_caught_and_reported_as_a_rebuildable_failure() {
        let data = loud(480);
        let mut c = PacketClock::new(RATE);
        let counters = CaptureCounters::default();
        let mut scratch = vec![0.0; 9_600 * 2];
        let mut sink = Fragile::default();
        let mut storage = vec![0; data.len()];
        let released = std::cell::Cell::new(0);
        let callback_release_count = std::cell::Cell::new(0);
        let caught = catch_panic(|| {
            for pos in [0u64, 960, 1440] {
                let qpc = 1_000_000_000 + pos * 1_000_000_000 / 48_000;
                let result = dispatch_packet(
                    PacketBytes::Data(&data),
                    &mut storage,
                    || {
                        released.set(released.get() + 1);
                        Ok(())
                    },
                    |bytes| {
                        callback_release_count.set(released.get());
                        deliver(
                            &mut c,
                            packet(pos, 480, qpc, 0),
                            bridge(qpc + 12_000_000, qpc + 12_000_000),
                            bytes,
                            STEREO_F32,
                            &mut scratch,
                            &mut sink,
                            &counters,
                        )
                    },
                );
                assert_eq!(result, Ok(Delivery::Delivered));
            }
        });
        let message = caught.unwrap_err();
        assert!(message.contains("sink bug"), "{message}");
        assert_eq!(
            released.get(),
            2,
            "the packet was released despite a sink panic"
        );
        assert_eq!(
            callback_release_count.get(),
            2,
            "release precedes delivery, even when delivery starts with gap padding"
        );
        let tap = TapId::mic("x");
        report_panic(&mut sink, &tap, &message);
        assert_eq!(sink.transient, 1, "the supervisor rebuilds on this at once");
        assert!(sink.errors[0].contains("panicked") && sink.errors[0].contains("sink bug"));

        // A sink that panics again while being told does not take the
        // capture thread down with it.
        let mut worse = Fragile {
            panic_on_error: true,
            ..Fragile::default()
        };
        report_panic(&mut worse, &tap, "first");
        assert_eq!((worse.errors.len(), worse.transient), (2, 1));
    }

    #[test]
    fn an_open_that_returns_after_cancellation_never_starts() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        use std::time::Duration;

        let stop = AtomicBool::new(false);
        let started = AtomicBool::new(false);
        static SLOT: AtomicBool = AtomicBool::new(false);
        let (opening, opening_rx) = mpsc::channel();
        let (unblock, unblock_rx) = mpsc::channel();
        let (ready, ready_rx) = mpsc::sync_channel(1);
        std::thread::scope(|scope| {
            let unblock = unblock;
            let stop = &stop;
            let started = &started;
            let worker = scope.spawn(move || {
                let Ok(_pending) = PendingStart::acquire(&SLOT) else {
                    return;
                };
                let stream = open_and_start(
                    || stop.load(Ordering::Acquire),
                    || {
                        opening
                            .send(())
                            .map_err(|e| TapError::platform(e.to_string()))?;
                        unblock_rx
                            .recv()
                            .map_err(|e| TapError::platform(e.to_string()))
                    },
                    |&()| {
                        started.store(true, Ordering::Release);
                        Ok(())
                    },
                );
                let _ = ready.send(stream);
            });
            assert_eq!(opening_rx.recv_timeout(Duration::from_secs(2)), Ok(()));
            assert!(matches!(
                ready_rx.recv_timeout(Duration::ZERO),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            stop.store(true, Ordering::Release);
            assert!(
                PendingStart::acquire(&SLOT).is_err(),
                "retry overlapped a pending start"
            );
            assert!(unblock.send(()).is_ok());
            assert!(worker.join().is_ok());
        });

        assert!(!started.load(Ordering::Acquire), "late open called start");
        assert!(matches!(ready_rx.try_recv(), Ok(Ok(None))));
        assert!(
            PendingStart::acquire(&SLOT).is_ok(),
            "retry was blocked after the worker exited"
        );
    }

    #[test]
    fn start_timeout_explains_why_a_retry_can_remain_blocked() {
        let error = start_failure(StartWait::TimedOut).to_string();
        assert!(error.contains("5 s"), "{error}");
        assert!(error.contains("until the worker exits"), "{error}");
    }

    #[test]
    fn a_native_start_that_finishes_after_the_timeout_is_never_accepted() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (ready, receiver) = mpsc::sync_channel(0);
        assert!(matches!(
            receiver.recv_timeout(Duration::ZERO),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        drop(receiver);
        // Even if the worker passed its stop check before the timeout, the
        // readiness rendezvous fails once the caller has stopped waiting.
        assert!(!accept_start(
            || false,
            &ready,
            StreamFormat::new(RATE, 2, SampleFormat::F32),
        ));
    }

    #[test]
    fn recording_stop_during_activation_skips_native_start() -> Result<(), TapError> {
        let stop = crate::clock::CaptureStop::default();
        let started = std::cell::Cell::new(false);
        let opened = open_and_start(
            || stop.requested_at().is_some(),
            || {
                stop.request_at(10);
                Ok(())
            },
            |()| {
                started.set(true);
                Ok(())
            },
        )?;
        assert_eq!(opened, None);
        assert!(!started.get());
        Ok(())
    }

    #[test]
    fn console_default_changes_reach_only_the_matching_leg() {
        use DeviceChangeKind::{DefaultInput, DefaultOutput};

        let mic = crate::DeviceChangeSignal::default();
        let system = crate::DeviceChangeSignal::default();
        let forward = crate::DeviceChangeSignal::default();
        for (flow, role, expected) in [
            (FLOW_RENDER, ROLE_CONSOLE, Some(DefaultOutput)),
            (FLOW_CAPTURE, ROLE_CONSOLE, Some(DefaultInput)),
            (FLOW_RENDER, 1, None),
            (FLOW_CAPTURE, 2, None),
            (2, ROLE_CONSOLE, None),
        ] {
            route_default_change(flow, role, Some(DefaultInput), &mic, &forward);
            route_default_change(flow, role, Some(DefaultOutput), &system, &forward);
            assert_eq!(
                mic.take().kinds(),
                expected
                    .into_iter()
                    .filter(|k| *k == DefaultInput)
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                system.take().kinds(),
                expected
                    .into_iter()
                    .filter(|k| *k == DefaultOutput)
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                forward.take().kinds(),
                expected
                    .into_iter()
                    .filter(|k| *k == DefaultOutput)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn a_capture_thread_that_dies_before_reporting_gives_its_own_reason() {
        let died = std::thread::spawn(|| -> () { panic!("Stream::open bug") });
        let e = start_failure(StartWait::Disconnected(
            died.join().map_err(|p| panic_message(&*p)),
        ));
        let msg = e.to_string();
        assert!(msg.contains("Stream::open bug"), "{msg}");
        assert!(!msg.contains("within"), "not a timeout: {msg}");
        let e = start_failure(StartWait::Disconnected(Ok(())));
        assert!(e.to_string().contains("exited before"), "{e}");
        let e = start_failure(StartWait::TimedOut);
        assert!(e.to_string().contains("within 5 s"), "{e}");
    }

    #[test]
    fn panic_messages_are_recovered_from_both_payload_kinds() {
        assert_eq!(catch_panic(|| panic!("plain")).unwrap_err(), "plain");
        let n = 3;
        assert_eq!(catch_panic(|| panic!("fmt {n}")).unwrap_err(), "fmt 3");
        assert_eq!(catch_panic(|| 7).unwrap(), 7);
    }

    #[test]
    fn padding_is_flagged_as_silent_and_discontinuous() {
        assert!(PAD_FLAGS.contains(FrameFlags::SILENT));
        assert!(PAD_FLAGS.contains(FrameFlags::DISCONTINUITY));
        assert!(!PAD_FLAGS.contains(FrameFlags::TIMESTAMP_ERROR));
        assert!(is_bit_exact_silence(&[0.0, -0.0]));
        assert!(!is_bit_exact_silence(&[0.0, 1e-9]));
    }

    // ---- errors

    #[test]
    fn running_errors_split_into_retry_rebuild_and_fatal() {
        assert_eq!(
            classify_run_error(AUDCLNT_E_BUFFER_OPERATION_PENDING),
            RunFault::Retry
        );
        assert_eq!(classify_run_error(AUDCLNT_E_BUFFER_ERROR), RunFault::Retry);
        for hr in [
            AUDCLNT_E_DEVICE_INVALIDATED,
            AUDCLNT_E_RESOURCES_INVALIDATED,
            AUDCLNT_E_SERVICE_NOT_RUNNING,
        ] {
            assert_eq!(classify_run_error(hr), RunFault::Invalidated);
        }
        assert_eq!(classify_run_error(AUDCLNT_E_OUT_OF_ORDER), RunFault::Fatal);
        assert_eq!(classify_run_error(-1), RunFault::Fatal);
    }

    #[test]
    fn invalidation_becomes_the_seam_error_the_supervisor_rebuilds_on() {
        let tap = TapId::system_default();
        let e = invalidation_error(&tap, DisconnectReason::None);
        assert!(matches!(&e, TapError::DeviceInvalidated(t) if *t == tap));
        assert!(e.is_transient_device_fault());
        let e = invalidation_error(&tap, DisconnectReason::FormatChanged);
        assert!(matches!(e, TapError::StreamFormatChanged));
        assert!(e.is_transient_device_fault());
        assert_eq!(
            invalidation_event(&tap, DisconnectReason::Other),
            crate::PlatformEvent::DeviceInvalidated(tap.clone())
        );
        assert_eq!(
            invalidation_event(&tap, DisconnectReason::FormatChanged),
            crate::PlatformEvent::FormatChanged(tap)
        );
        assert_eq!(
            DisconnectReason::from_native(2),
            DisconnectReason::FormatChanged
        );
        for other in [0, 1, 3, 4, 5] {
            assert_eq!(
                DisconnectReason::from_native(other),
                DisconnectReason::Other
            );
        }
        for r in [
            DisconnectReason::None,
            DisconnectReason::FormatChanged,
            DisconnectReason::Other,
        ] {
            assert_eq!(DisconnectReason::from_u8(r.to_u8()), r);
        }
    }

    #[test]
    fn open_failures_map_onto_typed_seam_errors() {
        let tap = TapId::mic("x");
        let dev = DeviceId::new("default");
        let mic_denied = open_error(E_ACCESSDENIED, "mic", &tap, None);
        assert!(mic_denied.is_permission());
        assert!(mic_denied.to_string().contains("Microphone"));
        let system = TapId::system_default();
        for operation in ["system audio", "system audio keepalive"] {
            let denied = open_error(E_ACCESSDENIED, operation, &system, None);
            assert!(denied.is_permission());
            let message = denied.to_string();
            assert!(message.contains("default output endpoint"), "{message}");
            assert!(!message.contains("Microphone"), "{message}");
        }
        assert!(matches!(
            open_error(E_NOTFOUND, "mic", &tap, Some(&dev)),
            TapError::DeviceNotFound(d) if d == dev
        ));
        assert!(matches!(
            open_error(AUDCLNT_E_DEVICE_INVALIDATED, "mic", &tap, None),
            TapError::DeviceInvalidated(_)
        ));
        assert!(matches!(
            open_error(AUDCLNT_E_UNSUPPORTED_FORMAT, "mic", &tap, None),
            TapError::FormatUnsupported(_)
        ));
        let msg = open_error(AUDCLNT_E_DEVICE_IN_USE, "mic", &tap, None).to_string();
        assert!(msg.contains("exclusive"), "{msg}");
        assert!(
            open_error(-5, "mic", &tap, None)
                .to_string()
                .contains("0xFFFFFFFB")
        );
    }

    // ---- notifications, scope, devices

    #[test]
    fn only_the_console_role_moves_capture() {
        assert_eq!(
            default_change_kind(FLOW_RENDER, 0),
            Some(DeviceChangeKind::DefaultOutput)
        );
        assert_eq!(
            default_change_kind(FLOW_CAPTURE, 0),
            Some(DeviceChangeKind::DefaultInput)
        );
        assert_eq!(default_change_kind(FLOW_RENDER, 1), None, "multimedia");
        assert_eq!(default_change_kind(FLOW_CAPTURE, 2), None, "communications");
        assert_eq!(default_change_kind(2, 0), None, "eAll is never a default");
    }

    #[test]
    fn scoped_system_capture_is_refused_never_widened() {
        assert!(check_scope(&SystemScope::DefaultOutputMix).is_ok());
        for scope in [
            SystemScope::Apps(vec![AppRef::Pid(42)]),
            SystemScope::AllExcept(vec![AppRef::BundleId("com.spotify.client".into())]),
            SystemScope::AllExcept(Vec::new()),
        ] {
            let err = check_scope(&scope).unwrap_err();
            assert!(err.is_unsupported(), "{scope:?}");
            assert!(err.to_string().contains("refusing"), "{err}");
        }
    }

    #[test]
    fn counters_snapshot_every_field() {
        let c = CaptureCounters::default();
        CaptureCounters::add(&c.padded_frames, 7);
        CaptureCounters::add(&c.packets, 1);
        let s = c.snapshot();
        assert_eq!((s.padded_frames, s.packets, s.frames), (7, 1, 0));
    }

    // ---- the smoke example's tone (QA finding 3)

    fn raw(
        tag: u16,
        sub: Option<SubFormat>,
        bits: u16,
        valid: Option<u16>,
        channels: u16,
        block_align: u16,
    ) -> RawMixFormat {
        RawMixFormat {
            tag,
            channels,
            sample_rate: 48_000,
            bits_per_sample: bits,
            block_align,
            valid_bits: valid,
            sub_format: sub,
        }
    }

    #[test]
    fn the_tone_accepts_only_formats_it_writes_exactly() {
        let ext = WAVE_FORMAT_EXTENSIBLE;
        let ok = [
            (
                raw(ext, Some(SubFormat::Float), 32, Some(32), 2, 8),
                Encoding::F32,
            ),
            (
                raw(WAVE_FORMAT_IEEE_FLOAT, None, 32, None, 2, 8),
                Encoding::F32,
            ),
            (
                raw(ext, Some(SubFormat::Pcm), 16, Some(16), 2, 4),
                Encoding::I16,
            ),
            (raw(WAVE_FORMAT_PCM, None, 16, None, 1, 2), Encoding::I16),
            (
                raw(ext, Some(SubFormat::Pcm), 32, Some(24), 2, 8),
                Encoding::I32,
            ),
            (
                raw(ext, Some(SubFormat::Pcm), 32, Some(32), 6, 24),
                Encoding::I32,
            ),
        ];
        for (format, encoding) in ok {
            assert_eq!(tone_plan(&format).unwrap().encoding, encoding, "{format:?}");
        }
        let refused = [
            // 32-bit PCM read as float was the defect: never the other way.
            raw(ext, Some(SubFormat::Pcm), 32, Some(20), 2, 8),
            raw(ext, Some(SubFormat::Other), 32, Some(32), 2, 8),
            raw(ext, None, 32, None, 2, 8),
            raw(WAVE_FORMAT_PCM, None, 24, None, 2, 6),
            raw(WAVE_FORMAT_IEEE_FLOAT, None, 64, None, 2, 16),
            raw(ext, Some(SubFormat::Float), 32, Some(32), 2, 6),
            raw(ext, Some(SubFormat::Pcm), 16, Some(16), 2, 8),
            raw(WAVE_FORMAT_PCM, None, 8, None, 1, 1),
            raw(0x0092, None, 16, None, 2, 4),
            raw(ext, Some(SubFormat::Float), 32, Some(32), 0, 0),
        ];
        for format in refused {
            assert!(tone_plan(&format).is_err(), "{format:?} was accepted");
        }
    }

    #[test]
    fn conversion_writes_each_encoding_exactly_and_round_trips() {
        let src = [0.0f32, 0.5, -0.5, 1.0, -1.0, 2.0, f32::NAN];
        let mut f = [0u8; 28];
        assert_eq!(convert_from_f32(Encoding::F32, &src, &mut f), 7);
        assert_eq!(&f[4..8], &0.5f32.to_le_bytes());
        assert_eq!(&f[20..24], &1.0f32.to_le_bytes(), "clamped");
        assert_eq!(&f[24..28], &0.0f32.to_le_bytes(), "NaN is silence");
        let mut i = [0u8; 14];
        convert_from_f32(Encoding::I16, &src, &mut i);
        let i16s: Vec<i16> = i
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(i16s, [0, 16_384, -16_384, 32_767, -32_767, 32_767, 0]);
        let mut w = [0u8; 28];
        convert_from_f32(Encoding::I32, &src, &mut w);
        let i32s: Vec<i32> = w
            .chunks_exact(4)
            .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert_eq!(
            i32s,
            [
                0,
                1_073_741_824,
                -1_073_741_824,
                i32::MAX,
                -i32::MAX,
                i32::MAX,
                0
            ]
        );
        // A short destination writes only whole samples.
        assert_eq!(convert_from_f32(Encoding::I32, &src, &mut [0u8; 7]), 1);
        for encoding in [Encoding::F32, Encoding::I16, Encoding::I32] {
            let tone = [TONE_AMPLITUDE, -TONE_AMPLITUDE];
            let mut bytes = [0u8; 8];
            convert_from_f32(encoding, &tone, &mut bytes);
            let mut back = [0f32; 2];
            convert_to_f32(encoding, &bytes[..2 * encoding.bytes()], &mut back);
            for (b, t) in back.iter().zip(tone) {
                assert!((b - t).abs() < 1e-4, "{encoding:?}: {b} vs {t}");
            }
        }
    }

    #[test]
    fn the_tone_never_exceeds_its_limit_in_any_encoding() {
        assert!((20.0 * f64::from(TONE_LIMIT).log10() + 40.0).abs() < 1e-5);
        assert_eq!(limit_tone(f32::NAN), 0.0);
        assert_eq!(limit_tone(5.0), TONE_LIMIT);
        assert_eq!(limit_tone(-5.0), -TONE_LIMIT);
        for format in [
            raw(WAVE_FORMAT_IEEE_FLOAT, None, 32, None, 2, 8),
            raw(WAVE_FORMAT_PCM, None, 16, None, 2, 4),
            raw(
                WAVE_FORMAT_EXTENSIBLE,
                Some(SubFormat::Pcm),
                32,
                Some(24),
                2,
                8,
            ),
        ] {
            let plan = tone_plan(&format).unwrap();
            let mut synth = ToneSynth::new(plan);
            let mut out = Vec::new();
            let mut peak = 0f64;
            for _ in 0..10 {
                let n = synth.render(480, &mut out).unwrap();
                assert_eq!(n, 480 * plan.block_align);
                assert_eq!(out.len(), n);
                let mut back = vec![0f32; n / plan.encoding.bytes()];
                convert_to_f32(plan.encoding, &out, &mut back);
                peak = back.iter().fold(peak, |p, s| p.max(f64::from(s.abs())));
            }
            let dbfs = 20.0 * peak.log10();
            assert!(dbfs <= -39.99, "{format:?}: peak {dbfs} dBFS");
            assert!(dbfs > -41.0, "{format:?}: no tone, peak {dbfs} dBFS");
            assert!(
                plan.describe().contains("-40.0 dBFS"),
                "{}",
                plan.describe()
            );
        }
    }

    #[test]
    fn the_tone_refuses_an_implausible_buffer_instead_of_allocating_it() {
        let plan = tone_plan(&raw(
            WAVE_FORMAT_EXTENSIBLE,
            Some(SubFormat::Float),
            32,
            Some(32),
            32,
            128,
        ))
        .unwrap();
        let mut synth = ToneSynth::new(plan);
        assert!(synth.render(u32::MAX, &mut Vec::new()).is_err());
    }

    // ---- the event outlives the client (QA finding 5)

    struct Dropped(
        &'static str,
        std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>,
    );
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.1.borrow_mut().push(self.0);
        }
    }

    #[test]
    fn the_client_is_always_released_before_its_event() {
        type Log = std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>;
        let order: Log = Log::default();
        let pair = |o: &Log| (Dropped("client", o.clone()), Dropped("event", o.clone()));

        // Registration fails: both go, the client first.
        let (client, event) = pair(&order);
        let failed = Signalled::register(client, event, |_, _| Err("SetEventHandle failed"));
        assert!(failed.is_err());
        assert_eq!(*order.borrow(), ["client", "event"]);

        // A later step of the construction fails: the same.
        order.borrow_mut().clear();
        let later = || -> Result<(), &str> {
            let (client, event) = pair(&order);
            let _signalled = Signalled::register(client, event, |_, _| Ok::<(), &str>(()))?;
            let _service = Dropped("service", order.clone());
            Err("GetBufferSize failed")
        };
        assert!(later().is_err());
        assert_eq!(*order.borrow(), ["service", "client", "event"]);

        // The finished stream.
        order.borrow_mut().clear();
        let (client, event) = pair(&order);
        let done = Signalled::register(client, event, |_, _| Ok::<(), ()>(())).unwrap();
        assert_eq!(done.client().0, "client");
        assert_eq!(done.event().0, "event");
        drop(done);
        assert_eq!(*order.borrow(), ["client", "event"]);
    }

    // ---- engine buffer and packet sizes (QA finding 11)

    #[test]
    fn an_implausible_engine_buffer_is_refused_before_allocating() {
        let f = StreamFormat::new(48_000, 2, SampleFormat::F32);
        assert_eq!(scratch_samples(9_600, f).unwrap(), 19_200);
        assert_eq!(scratch_samples(48_000 * 10, f).unwrap(), 960_000);
        assert!(scratch_samples(0, f).is_err());
        assert!(scratch_samples(48_000 * 10 + 1, f).is_err());
        assert!(scratch_samples(u32::MAX, f).is_err());
    }

    #[test]
    fn a_packet_length_is_checked_before_a_slice_is_made() {
        assert_eq!(packet_len(480, 9_600, 8), Some(3_840));
        assert_eq!(packet_len(9_600, 9_600, 8), Some(76_800));
        assert_eq!(packet_len(9_601, 9_600, 8), None, "more than the buffer");
        assert_eq!(packet_len(2, u32::MAX, usize::MAX / 2), None, "overflow");
        assert_eq!(packet_len(1, u32::MAX, usize::MAX), None, "past isize::MAX");
    }

    #[test]
    fn a_silent_packet_is_delivered_as_zeros_without_its_bytes() {
        let (out, sink, stats, _) = deliver_all(960, &[(0, PacketBytes::Silent, AUDCLNT_SILENT)]);
        assert!(matches!(out[0], Delivery::Delivered), "{out:?}");
        assert_eq!(sink.calls.iter().map(|c| c.0).sum::<usize>(), 960);
        assert!(
            sink.calls
                .iter()
                .all(|c| c.3 && c.2.contains(FrameFlags::SILENT))
        );
        assert_eq!(stats.silent_packets, 1);
        // Built only for a flagged packet; otherwise it counts as a null one.
        let (out, sink, stats, _) = deliver_all(960, &[(0, PacketBytes::Silent, 0)]);
        assert!(matches!(out[0], Delivery::Dropped), "{out:?}");
        assert!(sink.calls.is_empty());
        assert_eq!(stats.null_packets, 1);
    }
}
