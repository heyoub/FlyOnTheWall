//! A quiet test tone on the default output, for the hardware smoke example
//! (`examples/windows_smoke.rs`) only. The daemon never plays anything.
//!
//! Everything that decides what is written — which mix formats are accepted,
//! the oscillator, the limiter, the conversion to native bytes — is in
//! `wasapi_core` with tests on every platform. This file opens the stream
//! with the same RAII owners the capture backend uses ([`Apartment`] first,
//! so every COM object below is released before the apartment is left, and
//! [`CoTaskMem`] for the mix format on every path) and copies the
//! synthesized bytes into the engine's buffer.

use std::time::{Duration, Instant};

use ::windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient, eConsole, eRender,
};
use ::windows::Win32::System::Com::CLSCTX_ALL;

use super::capture::read_mix_format;
use super::com::{Apartment, CoTaskMem, code};
use super::devices;
use crate::platform::wasapi_core::{self, ToneSynth};

/// The render buffer asked for, in 100 ns units (200 ms).
const BUFFER_HNS: i64 = 2_000_000;

fn failed(what: &str) -> impl Fn(::windows::core::Error) -> String + '_ {
    move |e| format!("tone: {what} failed (0x{:08X})", code(&e) as u32)
}

/// Describe what the tone would write to the default output, without
/// playing anything: the negotiated mix format and the tone's peak in that
/// format's own units. An error says why the tone would be refused.
///
/// # Errors
///
/// The endpoint cannot be opened, or its mix format is not one the tone
/// writes exactly.
pub fn check() -> Result<String, String> {
    run(None)
}

/// Play the tone (440 Hz, peak -40 dBFS) on the default output for `dur`,
/// and return the same description as [`check`]. Nothing is played unless
/// the mix format is one the tone writes exactly.
///
/// # Errors
///
/// As [`check`], or a render call fails.
pub fn play(dur: Duration) -> Result<String, String> {
    run(Some(dur))
}

fn run(dur: Option<Duration>) -> Result<String, String> {
    // Declared first, dropped last: every COM object below goes before it.
    let _apartment = Apartment::enter_mta().map_err(|e| format!("tone: {e}"))?;
    let en = devices::enumerator().map_err(|e| format!("tone: {e}"))?;
    // SAFETY: plain COM call on a live enumerator, on this MTA thread.
    let device = unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole) }
        .map_err(failed("finding the default output"))?;
    // SAFETY: plain COM activation on a live device.
    let client: IAudioClient =
        unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(failed("opening the output"))?;
    // SAFETY: GetMixFormat returns a CoTaskMem block, owned (and freed on
    // every path) by `mix`.
    let mix =
        CoTaskMem(unsafe { client.GetMixFormat() }.map_err(failed("reading the mix format"))?);
    if mix.0.is_null() {
        return Err("tone: the output reported no mix format".into());
    }
    // SAFETY: `mix` is the live, non-null result of GetMixFormat.
    let raw = unsafe { read_mix_format(mix.0) };
    let plan =
        wasapi_core::tone_plan(&raw).map_err(|e| format!("tone: not playing anything: {e}"))?;
    let description = plan.describe();
    let Some(dur) = dur else {
        return Ok(description);
    };

    // SAFETY: shared mode with the engine's own mix format; `mix` is alive
    // across the call.
    unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, mix.0, None) }
        .map_err(failed("initializing the output stream"))?;
    // SAFETY: plain COM calls on an initialised client.
    let size = unsafe { client.GetBufferSize() }.map_err(failed("reading the buffer size"))?;
    // SAFETY: as above.
    let render: IAudioRenderClient =
        unsafe { client.GetService() }.map_err(failed("opening the render service"))?;
    let mut synth = ToneSynth::new(plan);
    let mut bytes = Vec::new();
    let mut fill = |frames: u32| -> Result<(), String> {
        // Everything fallible happens before GetBuffer, so a buffer obtained
        // is always released.
        let len = synth.render(frames, &mut bytes)?;
        // SAFETY: requests no more than the free space the caller measured.
        let p = unsafe { render.GetBuffer(frames) }.map_err(failed("getting a render buffer"))?;
        if !p.is_null() {
            // SAFETY: GetBuffer returned room for `frames * nBlockAlign`
            // bytes, which is `len` (the plan's block alignment was checked
            // against the format); a byte copy needs no alignment.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, len) };
        }
        // SAFETY: releases exactly the frames obtained above, on this thread;
        // a null buffer is released as silence.
        let flags = if p.is_null() {
            ::windows::Win32::Media::Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32
        } else {
            0
        };
        unsafe { render.ReleaseBuffer(frames, flags) }.map_err(failed("releasing a render buffer"))
    };
    fill(size)?;
    // SAFETY: plain COM call on an initialised, prefilled client.
    unsafe { client.Start() }.map_err(failed("starting the output stream"))?;
    let until = Instant::now() + dur;
    let played = (|| {
        while Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
            // SAFETY: plain COM call on a started client.
            let padding =
                unsafe { client.GetCurrentPadding() }.map_err(failed("reading the padding"))?;
            if size > padding {
                fill(size - padding)?;
            }
        }
        // Let the queued buffer drain.
        std::thread::sleep(Duration::from_millis(250));
        Ok::<(), String>(())
    })();
    // SAFETY: plain COM call; stopping an already-stopped stream just fails.
    let _ = unsafe { client.Stop() };
    played.map(|()| description)
}
