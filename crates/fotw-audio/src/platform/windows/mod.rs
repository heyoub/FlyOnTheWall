//! Windows capture through WASAPI shared mode.
//!
//! **This directory and `platform/wasapi_core.rs` are the only places in the
//! tree that know about Windows audio.** Every decision that does not need a
//! Windows API — format decoding, sample conversion, flag and timestamp
//! mapping, gap padding, `HRESULT` classification, and scope refusal — lives in `wasapi_core` with
//! tests that run on every platform. The files here are the thin native layer over it:
//!
//! * `capture.rs` — one tap = one capture thread that owns every COM object
//!   it touches (see its module docs for threads, timing and the keepalive);
//! * `devices.rs` — default endpoint resolution;
//! * `notify.rs` — `IMMNotificationClient` into [`DeviceChangeSignal`];
//! * `com.rs` — RAII owners for the apartment, events, MMCSS and CoTaskMem;
//! * `tone.rs` — the hardware smoke example's quiet test tone (never used by
//!   the daemon).
//!
//! # What this backend does and does not do
//!
//! * The **mic leg** is a shared-mode capture stream on the default input
//!   (console role), re-resolved at every start so a rebuild follows a new
//!   default.
//! * The **system leg** is endpoint loopback of the default output (console
//!   role): the full mix, including Fly's own playback, because Windows
//!   endpoint loopback cannot exclude anything.
//! * **Per-application capture and exclusions are not implemented.** Windows
//!   process loopback (10 build 20348+) exists, but it names one process tree
//!   per stream by PID; fitting that to the seam's lists of app identities is a
//!   design of its own. Both scoped requests are refused with
//!   [`TapError::Unsupported`], never widened, and [`PlatformCaps`] says so.
//! * Formats are the engine's shared-mode mix format, reported verbatim after
//!   `start()`. The hint is not honoured; the pipeline above resamples and
//!   downmixes, as it does for macOS taps.
//! * Packet timestamps use the shared host clock, but independent device clocks
//!   can still drift apart in long recordings because the archive converter uses nominal rates.

mod capture;
mod com;
mod devices;
mod notify;
pub mod tone;

use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use crate::activity::{ActivityProbe, ActivitySnapshot};
use crate::device_change::{DeviceChangeKind, DeviceChangeSignal};
use crate::error::TapError;
use crate::events::{EventBus, PlatformEvent};
use crate::format::FormatRequest;
use crate::ids::{AppInfo, DeviceId, DeviceInfo, TapId};
use crate::permission::{Permission, PermissionState, PlatformCaps};
use crate::platform::wasapi_core;
use crate::tap::{AudioPlatform, AudioTap, BoxFuture, DeviceWatch, SystemScope};
use crate::watchdog::OutputActivity;

pub use crate::platform::wasapi_core::{CaptureCounters, CaptureStats};
use capture::Leg;
pub use capture::WasapiTap;
pub use notify::DeviceWatcher;

/// How long a device query may take before it is reported as a failure.
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// The Windows backend.
#[derive(Debug, Default)]
pub struct WindowsPlatform {
    bus: Arc<EventBus>,
}

impl WindowsPlatform {
    /// Construct the backend. Opens nothing until asked.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish a platform event.
    pub fn emit(&self, event: PlatformEvent) {
        self.bus.emit(event);
    }

    /// [`AudioPlatform::open_mic`], returning the concrete tap (for its
    /// [`WasapiTap::stats`]).
    ///
    /// The device must be the system default input.
    pub fn open_mic_typed(
        &self,
        device: &DeviceId,
        hint: FormatRequest,
    ) -> Result<WasapiTap, TapError> {
        if device.as_str() != wasapi_core::DEFAULT_DEVICE {
            return Err(TapError::DeviceNotFound(device.clone()));
        }
        // The worker resolves and publishes its endpoint after activation.
        Ok(WasapiTap::new(
            TapId::mic(wasapi_core::DEFAULT_DEVICE),
            Leg::Mic,
            hint,
            self.bus.clone(),
        ))
    }

    /// [`AudioPlatform::open_system`], returning the concrete tap.
    pub fn open_system_typed(
        &self,
        scope: SystemScope,
        hint: FormatRequest,
    ) -> Result<WasapiTap, TapError> {
        wasapi_core::check_scope(&scope)?;
        Ok(WasapiTap::new(
            TapId::system_default(),
            Leg::Loopback,
            hint,
            self.bus.clone(),
        ))
    }
}

impl AudioPlatform for WindowsPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            system_mix: true,
            endpoint_bound_system_mix: true,
            // Process loopback is not implemented (module docs): advertising
            // either would make the UI offer a control that cannot be honoured.
            app_scoped: false,
            exclude_scope: false,
            // Raw endpoint loopback goes quiet while nothing renders. The
            // system tap opens a silent render stream (the keepalive in
            // capture.rs) so the engine keeps running and loopback should keep
            // delivering through quiet stretches. That is *designed*, not
            // observed: in every hardware run so far another application had
            // a render session open on the endpoint, so the case where the
            // keepalive alone keeps it running has never been seen. Observed:
            // with another session open, loopback delivered a packet every
            // 10 ms with the keepalive running, through both tone and silence.
            // Not observed: the same with no other session.
            //
            // So this says `false`, the value that is safe if the claim were
            // wrong. Read with WatchdogConfig::for_caps: `true` makes 5 s
            // without buffers a fault on its own, so a keepalive that did not
            // hold an idle endpoint would rebuild the tap at every pause, and
            // PlatformCaps tells the layer above it need not synthesise idle
            // gaps, so the system leg would come out short. `false` costs only
            // corroboration before a starvation fault (a dead endpoint still
            // fails its reads with an invalidation, which rebuilds at once)
            // and gap synthesis that finds nothing to do while packets flow.
            // Flip it when the idle case has been observed.
            emits_silence_when_idle: false,
            // Endpoint loopback has no consent gate on Windows.
            needs_consent_for_system: false,
        }
    }

    fn permission(&self, permission: Permission) -> PermissionState {
        match permission {
            // No gate exists for loopback, so no consent step is shown.
            Permission::SystemAudio | Permission::ScreenRecording => PermissionState::NotApplicable,
            // Windows' microphone privacy switches have no WASAPI query for an
            // unpackaged desktop app; a block surfaces only as E_ACCESSDENIED
            // when the stream is opened, which the tap reports as
            // TapError::PermissionDenied. Saying anything definite here would
            // make onboarding lie.
            Permission::Microphone => PermissionState::Unobservable,
        }
    }

    fn request_permission(&self, permission: Permission) -> BoxFuture<'static, PermissionState> {
        let state = self.permission(permission);
        Box::pin(async move { state })
    }

    fn mics(&self) -> Vec<DeviceInfo> {
        let available = com::on_com_thread(
            super::query::QueryPurpose::Enumeration,
            QUERY_TIMEOUT,
            || {
                let en = devices::enumerator()?;
                devices::resolve_mic(&en, &TapId::mic(wasapi_core::DEFAULT_DEVICE))?;
                Ok(())
            },
        );
        if available.is_ok() {
            vec![DeviceInfo::new(
                DeviceId::new(wasapi_core::DEFAULT_DEVICE),
                "Default input",
                true,
            )]
        } else {
            Vec::new()
        }
    }

    fn capturable_apps(&self) -> Vec<AppInfo> {
        Vec::new()
    }

    fn open_mic(
        &self,
        device: &DeviceId,
        hint: FormatRequest,
    ) -> Result<Box<dyn AudioTap>, TapError> {
        Ok(Box::new(self.open_mic_typed(device, hint)?))
    }

    fn open_system(
        &self,
        scope: SystemScope,
        hint: FormatRequest,
    ) -> Result<Box<dyn AudioTap>, TapError> {
        Ok(Box::new(self.open_system_typed(scope, hint)?))
    }

    fn events(&self) -> Receiver<PlatformEvent> {
        self.bus.subscribe()
    }

    fn output_activity(&self) -> OutputActivity {
        // Only positive evidence qualifies. Zero can also mean exclusive
        // playback bypassed the software meter, or a quiet render period.
        // The keepalive writes digital zero and contributes no signal.
        let peak = com::on_com_thread(
            super::query::QueryPurpose::Meter,
            Duration::from_millis(100),
            devices::output_peak,
        );
        if peak.is_ok_and(|value| value.is_finite() && value > 0.0) {
            OutputActivity::Active
        } else {
            OutputActivity::Unknown
        }
    }

    fn watch_devices(
        &self,
        signal: Arc<DeviceChangeSignal>,
    ) -> Result<Box<dyn DeviceWatch>, TapError> {
        Ok(Box::new(notify::watch(signal, self.bus.clone(), None)?))
    }

    fn watch_devices_for(
        &self,
        tap: &TapId,
        signal: Arc<DeviceChangeSignal>,
    ) -> Result<Box<dyn DeviceWatch>, TapError> {
        let selected = if tap.is_mic() {
            Some(DeviceChangeKind::DefaultInput)
        } else if tap.is_system() {
            Some(DeviceChangeKind::DefaultOutput)
        } else {
            None
        };
        Ok(Box::new(notify::watch(signal, self.bus.clone(), selected)?))
    }
}

/// Meeting detection's probe is not implemented on Windows. It reports a
/// failure, never an empty machine (see `StubPlatform` for why).
impl ActivityProbe for WindowsPlatform {
    fn snapshot(&self) -> Result<ActivitySnapshot, TapError> {
        Err(TapError::unsupported(
            "the audio activity probe is not implemented on Windows yet",
        ))
    }
}

#[cfg(test)]
mod tests;
