//! Windows-only checks that need the native headers but no audio hardware.

use ::windows::Win32::Foundation::{E_ACCESSDENIED, ERROR_NOT_FOUND};
use ::windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_BUFFER_ERROR,
    AUDCLNT_E_BUFFER_OPERATION_PENDING, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_OUT_OF_ORDER, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
    AUDCLNT_E_UNSUPPORTED_FORMAT, DisconnectReasonFormatChanged, eCapture, eConsole, eRender,
};

use super::*;
use crate::platform::wasapi_core as core;
use crate::tap::AudioTap;
use crate::{AppRef, FrameFlags};

#[test]
fn the_cores_constants_are_the_windows_headers_values() {
    for (ours, theirs) in [
        (
            core::AUDCLNT_E_DEVICE_INVALIDATED,
            AUDCLNT_E_DEVICE_INVALIDATED,
        ),
        (core::AUDCLNT_E_OUT_OF_ORDER, AUDCLNT_E_OUT_OF_ORDER),
        (
            core::AUDCLNT_E_UNSUPPORTED_FORMAT,
            AUDCLNT_E_UNSUPPORTED_FORMAT,
        ),
        (core::AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_IN_USE),
        (
            core::AUDCLNT_E_BUFFER_OPERATION_PENDING,
            AUDCLNT_E_BUFFER_OPERATION_PENDING,
        ),
        (
            core::AUDCLNT_E_SERVICE_NOT_RUNNING,
            AUDCLNT_E_SERVICE_NOT_RUNNING,
        ),
        (core::AUDCLNT_E_BUFFER_ERROR, AUDCLNT_E_BUFFER_ERROR),
        (
            core::AUDCLNT_E_RESOURCES_INVALIDATED,
            AUDCLNT_E_RESOURCES_INVALIDATED,
        ),
        (core::E_ACCESSDENIED, E_ACCESSDENIED),
        (core::E_NOTFOUND, ERROR_NOT_FOUND.to_hresult()),
    ] {
        assert_eq!(ours, theirs.0, "0x{:08X}", theirs.0 as u32);
    }
    assert_eq!(core::AUDCLNT_SILENT, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
    assert_eq!(
        core::AUDCLNT_DISCONTINUITY,
        AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32
    );
    assert_eq!(
        core::AUDCLNT_TIMESTAMP_ERROR,
        AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32
    );
    // frames.rs describes FrameFlags as "WASAPI-compatible bit values". That
    // holds for TIMESTAMP_ERROR only: audioclient.h has DATA_DISCONTINUITY = 1
    // and SILENT = 2, the reverse of the seam. Pin the fact, so nobody "fixes"
    // the core into a raw pass-through.
    assert_eq!(
        FrameFlags::TIMESTAMP_ERROR.bits(),
        AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32
    );
    assert_ne!(
        FrameFlags::SILENT.bits(),
        AUDCLNT_BUFFERFLAGS_SILENT.0 as u32
    );
    assert_ne!(
        FrameFlags::DISCONTINUITY.bits(),
        AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32
    );
    assert_eq!(
        core::DISCONNECT_REASON_FORMAT_CHANGED,
        DisconnectReasonFormatChanged.0
    );
    assert_eq!(core::FLOW_RENDER, eRender.0);
    assert_eq!(core::FLOW_CAPTURE, eCapture.0);
    assert_eq!(core::ROLE_CONSOLE, eConsole.0);
}

#[test]
fn caps_and_permissions_say_what_this_backend_does() {
    let p = WindowsPlatform::new();
    let caps = p.caps();
    assert!(caps.system_mix);
    assert!(!caps.app_scoped && !caps.exclude_scope);
    assert!(!caps.needs_consent_for_system);
    assert!(
        !caps.emits_silence_when_idle,
        "unproven on an idle endpoint, so the claim is the one that is safe if wrong"
    );
    assert_eq!(
        p.permission(Permission::SystemAudio),
        PermissionState::NotApplicable
    );
    assert_eq!(
        p.permission(Permission::Microphone),
        PermissionState::Unobservable
    );
}

#[test]
fn scoped_system_capture_is_refused_through_the_platform() {
    let p = WindowsPlatform::new();
    for scope in [
        SystemScope::Apps(vec![AppRef::Pid(std::process::id())]),
        SystemScope::AllExcept(vec![AppRef::Pid(std::process::id())]),
    ] {
        assert!(
            p.open_system(scope, FormatRequest::any())
                .unwrap_err()
                .is_unsupported()
        );
    }
}

#[test]
fn an_unsupported_microphone_id_is_refused() {
    let p = WindowsPlatform::new();
    let requested = DeviceId::new("{0.0.1.00000000}.{00000000-0000-0000-0000-000000000000}");
    match p.open_mic(&requested, FormatRequest::any()) {
        Err(TapError::DeviceNotFound(id)) => assert_eq!(id, requested),
        other => panic!("expected DeviceNotFound, got {other:?}"),
    }
}

#[test]
fn an_unstarted_tap_stops_idempotently_and_echoes_its_hint() {
    let p = WindowsPlatform::new();
    let mut tap = p
        .open_system_typed(SystemScope::DefaultOutputMix, FormatRequest::any())
        .unwrap();
    assert!(!tap.format_is_authoritative());
    assert!(tap.stop().is_ok());
    assert!(tap.stop().is_ok());
    assert_eq!(tap.stats(), CaptureStats::default());
}

/// QA finding 9: once a query has been given up on and is still stuck in
/// the audio service, later queries are refused at once instead of each
/// leaving another stuck thread; when it returns, queries run again.
#[test]
fn a_wedged_query_is_not_joined_by_more_stuck_threads() {
    use std::sync::mpsc::{self, TryRecvError};
    use std::time::Instant;

    static GATE: com::QueryGate = com::QueryGate::new(1);
    let (first_started, first) = mpsc::channel();
    let (release, wedged) = mpsc::channel::<()>();
    let r = GATE.run(Duration::from_millis(50), move || {
        first_started.send(()).unwrap();
        let _ = wedged.recv();
        Ok(1)
    });
    let timeout = r.expect_err("the wedged query answered");
    assert_eq!(GATE.outstanding(), 1);
    // The caller can time out before the worker reaches the query.
    first
        .recv_timeout(Duration::from_secs(5))
        .expect("the first query never entered the wedge");

    let (second_started, second) = mpsc::channel();
    let asked = Instant::now();
    let r = GATE.run(Duration::from_secs(5), move || {
        let _ = second_started.send(());
        Ok(2)
    });
    assert_eq!(r.unwrap_err().to_string(), timeout.to_string());
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "the refusal waited for its own timeout"
    );
    // A worker would either send a message or still own the sender.
    assert_eq!(
        second.try_recv(),
        Err(TryRecvError::Disconnected),
        "the second query was handed to a worker"
    );

    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while GATE.outstanding() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(GATE.outstanding(), 0);
    assert_eq!(GATE.run(Duration::from_secs(5), || Ok(3)).unwrap(), 3);
}

/// A panic inside a query that was given up on still releases the gate.
#[test]
fn an_abandoned_query_that_panics_still_releases_the_gate() {
    use std::time::Instant;

    static GATE: com::QueryGate = com::QueryGate::new(1);
    let (release, wedged) = std::sync::mpsc::channel::<()>();
    let r: Result<(), TapError> = GATE.run(Duration::from_millis(20), move || {
        let _ = wedged.recv();
        panic!("simulated failure inside the audio service call");
    });
    assert!(r.is_err());
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while GATE.outstanding() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(GATE.outstanding(), 0);
}
