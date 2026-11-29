# Windows capture recovery

Each leg follows its own console-role default. The notification callback only
marks the role dirty. The supervisor compares the freshly resolved default
against the endpoint ID returned by native Start. It retains unresolved route
changes across debounce, cooldown, and recovery. A matching ID consumes no
attempt. Session disconnect and capture failures can independently retire a
generation even when the endpoint ID stayed the same. An episode allows three
attempts, at least 15 seconds apart. A sustained ten-second run of packets
replenishes the budget. Silent packets qualify when the watchdog has no
evidence of a fault.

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

## Timeline

Each recorder uses one archive cursor per track. Native packet mapping reports
captured frames, flags and any missing frames before the packet. The ring
preserves those observations in order, including overflow on endpoint tracks.
Packet-position advance and host-clock evidence are reconciled in one place.
After host time accounts for a pause, later device position consumes only the
amount that overlaps that pause. A qualified thirty-second pause becomes a
thirty-second span. The ten-second limit applies to legacy sinks that need a
synchronous PCM callback fallback.

At generation boundaries the recorder finishes the old format converter and
uses the next generation's first packet to select the end of the missing
interval. The archive cursor sets its start. At Stop the same cursor gives
the remaining missing tail through the stop boundary. Inside a generation
the recorder scales native spans through the same frame-count rule as the
converter. This keeps archive PCM and manifest offsets consistent. Captured
digital silence remains a native packet. Gap records use millisecond
resolution. The archive keeps zero PCM for gap intervals so later bytes retain
their offsets. Live replay still receives zero PCM for these spans to keep
provider offsets continuous. The manifest identifies the missing intervals.

Zero spans occupy markers in the callback ring. The pump writes bounded
chunks, and it can move queued real PCM to a private temporary file while
earlier gaps drain. Each pump turn gives both tracks a chance to drain. The
temporary file is removed on close and its read order follows the ring. General
storage failures can still interrupt recording. The file keeps unread real PCM
available under padding load, but its content gains the WAL's durability only
as it reaches the archive.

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

macOS and Linux keep their existing notification and watchdog behavior unless
a tap advertises an endpoint ID. Their legacy rings keep counting drops as
before. Existing format changes still finish and replace the converter.
The Windows stop deadline, sleep/wake behavior, quiet engine and native clock
accuracy need physical qualification. The hardware checklist is in the
[smoke example](../crates/fotw-audio/examples/windows_smoke.rs).
Recording startup still requires a system stream. Allowing mic-only startup
after the system stream fails would change the recording admission policy.

- [Capture packet positions, flags and HRESULTs](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudiocaptureclient-getbuffer)
- [Endpoint and session notification ordering](https://learn.microsoft.com/en-us/windows/win32/coreaudio/stream-routing-implementation-considerations)
- [Endpoint peak meter and exclusive mode](https://learn.microsoft.com/en-us/windows/win32/api/endpointvolume/nn-endpointvolume-iaudiometerinformation)
- [Session enumeration and its completeness caveat](https://learn.microsoft.com/en-us/windows/win32/api/audiopolicy/nf-audiopolicy-iaudiosessionmanager2-getsessionenumerator)
- [Device position and degraded clock readings](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudioclock-getposition)
- [Input packet timestamps and endpoint monitoring in CPAL](https://github.com/RustAudio/cpal/blob/master/src/host/wasapi/stream.rs)
- [Input packet flags and polling in PortAudio](https://github.com/PortAudio/portaudio/blob/master/src/hostapi/wasapi/pa_win_wasapi.c)
- [Capture flags and render clock conversion in cubeb](https://github.com/mozilla/cubeb/blob/master/src/cubeb_wasapi.cpp)
- [Capture recovery](https://github.com/nolanmak/FlyOnTheWall/issues/121), [setup teardown](https://github.com/nolanmak/FlyOnTheWall/issues/269), and [idle output](https://github.com/nolanmak/FlyOnTheWall/issues/270)
