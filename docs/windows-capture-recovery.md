# Windows capture recovery

Each leg follows its own console-role default. The notification callback only
marks the role dirty. The supervisor compares the freshly resolved default
against the endpoint ID returned by native Start. It retains unresolved route
changes across debounce, cooldown, and recovery. A transient lookup failure
keeps a known discrepancy for the next eligible poll. A matching ID consumes no
attempt. Comparisons can run during cooldown and keep a resolved mismatch
until reopening is eligible. Session disconnect and capture failures can independently retire a
generation even when the endpoint ID stayed the same. An endpoint comparison
also runs every 30 seconds so a failed or lost notification cannot strand the
old route. Registration failures appear in the recording diagnostics.
Meter and enumeration calls each have one helper slot. Each default route
has two separate slots, so one permanently wedged call leaves a slot for
later reconciliation of that route. A slot is released only after the
native call returns or unwinds. Two stuck calls can exhaust a single route,
and at most six blocked native calls can be retained. A lookup failure retries
on a shorter interval, and a meter timeout is unknown activity.

An episode allows three
attempts, at least 15 seconds apart. A sustained ten-second run of packets
replenishes the budget. Silent packets qualify when the watchdog has no
evidence of a fault. An empty poll between batches preserves the health
window for up to one second. A fresh batch is required to confirm health.

The capture worker owns its endpoint, native clients, callback and per-leg
lease through teardown. Start publishes endpoint and format together before
delivery. A timed-out Start requests cancellation and leaves the worker in
cleanup pending. A failed worker publishes the failure before native Stop. The
supervisor revokes callback admission, retains the cleanup handle, and checks
for completion without waiting on later polls. Cleanup completion releases the
lease. When Stop ends a recording, the recorder takes the outstanding worker
with it and no replacement starts. Native calls cannot be forcibly cancelled.
Recovery requests Stop without waiting on the recorder thread. Reopen still
has a bounded synchronous Start handshake. A slow handshake or ordinary
storage stall can exhaust PCM capacity and appear as missing samples.
The first Stop request freezes the host-clock boundary. Native activation,
Start, startup acknowledgement, and callback admission share that boundary.
Stop can win while native code is blocked. A late activation is released
without starting. Once Start succeeds, the pump takes ownership of its
handoff even if Stop arrives before the event is consumed. Accepted callbacks
can finish publishing. Stop bounds the drain in both recorders, and native
teardown runs off the pump thread. The live packet loop checks an atomic
disconnect reason and collects delayed session details only after an
invalidation.

## Timeline

Each recorder uses one archive cursor per track. Native packet mapping reports
captured frames, flags and any missing frames before the packet. The ring
preserves those observations in order, including overflow on endpoint tracks.
Packet-position advance and host-clock evidence are reconciled in one place.
After host time accounts for a pause, later device position consumes only the
amount that overlaps that pause. A qualified thirty-second pause becomes a
thirty-second span. The ten-second limit applies to legacy sinks that need a
synchronous PCM callback fallback.
A timestamp-error packet contributes its observed frame count. Its reported
position and QPC stamp cannot insert a gap or reset the position baseline.

At startup and each handoff the pump waits for evidence of the generation's
first packet before it can drain that ring. A qualified stamp selects the
end of its missing prefix. An uncertain first stamp leaves the packet at
the archive cursor. At a handoff the recorder finishes the old format
converter before placing the new one. On endpoint tracks the frozen Stop
boundary clips writes and gap metadata. Before Stop, a host-clock sample
bounds how far both consumers may advance, so a presentation stamp ahead of
the host cannot be sent to transcription. Stop claims the recording before
sampling its timestamp. Finalization extends a missing tail sparsely to the
same sample boundary.

The endpoint epoch is captured before the first watcher or tap can start.
Its wall time and host time refer to that same instant. The manifest, capture
checkpoint and UI use its wall representation, and gap accounting and Stop use
its monotonic representation. Setup can contain valid mic PCM or a known gap,
so choosing readiness would remove recorded time. The original epoch and
Stop interval also bound reconstruction. Inside a generation
the recorder scales native spans through the same frame-count rule as the
converter. This keeps archive PCM and manifest offsets consistent. Captured
digital silence remains a native packet. Gap records use millisecond
resolution. The handoff anchors to the first observed packet in a positioned
generation because the ring already counts a rejected prefix. The archive
keeps zero PCM for gap intervals so later bytes retain their offsets.

Zero spans occupy markers in the callback ring. The pump writes bounded
chunks, and it can move queued real PCM to a private temporary file while
earlier gaps drain. Each pump turn gives both tracks a chance to drain. The
temporary file is removed on close and its read order follows the ring. General
storage failures can still interrupt recording. The file keeps unread real PCM
available under padding load, but its content gains the WAL's durability only
as it reaches the archive.
The supervisor queues startup and handoff intervals for the same bounded
drain. An optional input that remains unavailable through a long sleep
uses one chunk per pump turn. After the drain budget expires, an endpoint recording advances across
silence markers and pending archive padding with sparse writes. It still
drains accepted PCM and waits for admitted callbacks. The amount of pump work
depends on the queued PCM and marker count. A sparse native gap restarts the
rate converter at the discontinuity and carries its fractional frame count
so the next packet keeps its position.
On Windows each track is marked sparse before its first file-hole extension.
The ordinary PCM format and offsets stay readable by existing readers. A
separate offset map for every normal recording would require changes to those
readers and to replay. The native archive tests the sparse attribute,
allocated ranges, and playback bytes on a volume that supports sparse files.

If sparse marking, extension, or repositioning fails, the ordinary file
keeps its valid prefix and the pump preserves later accepted PCM in the
session's `system.pcm.recovery` or `mic.pcm.recovery` file. Each record
contains a little-endian 64-bit logical start sample, a little-endian 64-bit
interleaved sample count, and that many signed little-endian 16-bit samples.
The manifest still finalizes and records the session clock. Encoding and
promotion wait for repair so they cannot retire the recovery files. Repair
places each complete record at twice its logical start sample in the
corresponding PCM file, using the recorded track format. This fallback
requires space to store the actual captured audio and metadata.

The live transcription stream ends at its already-delivered prefix when the
pump enters sparse drain. The archived suffix retains its original offsets
for recovery or backfill. A live provider that lacks replay can report an
incomplete transcript.

The endpoint meter supplies positive playback evidence. The keepalive
contributes digital zero. A zero meter reading is inconclusive, including
exclusive rendering that bypasses a software meter. It can also miss brief
playback between polls. Packet absence, captured silence, discontinuity,
timestamp uncertainty and fatal native errors remain distinct observations.

## Clocks

The worker estimates each device's rate from two qualified QPC and device-frame
pairs over at least 30 seconds and resets the window after a discontinuity.
The synthetic 48 kHz case exercises 48,004.8 Hz and 47,995.2 Hz. At those
rates nominal archives can separate by 720 ms in an hour. The counters make
this observable during native qualification. The archive still uses nominal
rate between explicit anchors.
If both position and timestamps cease to describe an interval, its interior
placement remains uncertain. The stop boundary still fixes the total length.

An archive alignment pass can reuse the qualified fit in
`fotw-pipeline::reference_clock`. For each generation, fit the usable packet
frame/host pairs, map absolute frame boundaries to the meeting grid, and slew
an asynchronous converter toward that rate. Carry a fractional phase between
blocks and reset it only at an explicit gap or generation boundary. Share the
same conversion in capture and raw-to-replay reconstruction or persist the
applied mapping. `IAudioClock::GetPosition` is a supplementary probe. Its
units require `GetFrequency` and it can report a degraded measurement. A
stopped clock or unreachable call cannot establish packet content or silence.

## Contracts and qualification

For platforms without endpoint binding, the daemon registers each watcher
after that leg starts, matching the base startup ordering. Endpoint-bound
capture can register early because it reconciles endpoint IDs.
The duplicate silence-span callback was added on this branch and is removed.
Sinks that accept missing audio get sparse spans through one callback.
Other sinks retain the bounded PCM fallback.

macOS and Linux keep their existing notification and watchdog behavior unless
a tap advertises an endpoint ID. Their legacy rings keep counting drops as
before. Existing format changes still finish and replace the converter.
The remaining source compatibility changes relative to the base branch are
`PlatformCaps::endpoint_bound_system_mix`,
`HealthEvent::CaptureWorkerStopped` (the enum is now non-exhaustive),
and `SourceCaptureStatus::latest_missing_ms`. Existing exhaustive struct
literals or enum matches need updating. Status literals can use
`..SourceCaptureStatus::default()`, and the missing duration is optional in
serialized status. `SupervisorConfig` retains its original fields.
`CaptureSupervisor::with_endpoint_binding` takes the optional platform policy. The shared Stop boundary and bounded archive drain apply to both
recorders. The batching allowance and periodic endpoint check apply to taps
that return an endpoint ID.
The Windows stop deadline, sleep/wake behavior, quiet engine and native clock
accuracy need physical qualification. The hardware checklist is in the
[smoke example](../crates/fotw-audio/examples/windows_smoke.rs).
## Open product decisions

- Recording startup currently requires a system stream. Allowing mic-only
  startup after system capture fails would change the admission policy.
- Replay currently feeds zero PCM for missing spans to preserve provider
  offsets. The manifest records those spans. Choosing an offset-preserving
  gap protocol that excludes the samples from replay and backfill remains open
  under issue #121.

- [Marking a file sparse](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_set_sparse)
- [Querying allocated ranges](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_query_allocated_ranges)
- [Capture packet positions, flags and HRESULTs](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudiocaptureclient-getbuffer)
- [Timestamp uncertainty and discontinuity flags](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/ne-audioclient-_audclnt_bufferflags)
- [Endpoint and session notification ordering](https://learn.microsoft.com/en-us/windows/win32/coreaudio/stream-routing-implementation-considerations)
- [Endpoint peak meter and exclusive mode](https://learn.microsoft.com/en-us/windows/win32/api/endpointvolume/nn-endpointvolume-iaudiometerinformation)
- [Session enumeration and its completeness caveat](https://learn.microsoft.com/en-us/windows/win32/api/audiopolicy/nf-audiopolicy-iaudiosessionmanager2-getsessionenumerator)
- [Device position and degraded clock readings](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudioclock-getposition)
- [Input packet timestamps and endpoint monitoring in CPAL](https://github.com/RustAudio/cpal/blob/master/src/host/wasapi/stream.rs)
- [Input packet flags and polling in PortAudio](https://github.com/PortAudio/portaudio/blob/master/src/hostapi/wasapi/pa_win_wasapi.c)
- [Capture flags and render clock conversion in cubeb](https://github.com/mozilla/cubeb/blob/master/src/cubeb_wasapi.cpp)
- [Capture recovery](https://github.com/nolanmak/FlyOnTheWall/issues/121), [setup teardown](https://github.com/nolanmak/FlyOnTheWall/issues/269), and [idle output](https://github.com/nolanmak/FlyOnTheWall/issues/270)
