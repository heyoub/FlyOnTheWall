//! Endpoint enumeration and resolution. Runs only on threads inside the MTA.

use ::windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use ::windows::Win32::Media::Audio::{
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eConsole, eRender,
};
use ::windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

use super::com::{code, take_pwstr};
use crate::error::TapError;
use crate::ids::{DeviceId, TapId};
use crate::platform::wasapi_core;

pub(super) fn enumerator() -> Result<IMMDeviceEnumerator, TapError> {
    // SAFETY: plain COM activation of the documented MMDeviceEnumerator class
    // on an MTA thread.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|e| {
        TapError::platform(format!(
            "cannot create the audio device enumerator (0x{:08X})",
            code(&e) as u32
        ))
    })
}

pub(super) fn device_id(device: &IMMDevice) -> Result<String, TapError> {
    // SAFETY: GetId returns a CoTaskMem string that take_pwstr frees.
    let id = unsafe { device.GetId() }.map_err(|e| {
        TapError::platform(format!(
            "cannot read an endpoint id (0x{:08X})",
            code(&e) as u32
        ))
    })?;
    take_pwstr(id)
}

/// Resolve the console role's default capture endpoint.
pub(super) fn resolve_mic(en: &IMMDeviceEnumerator, tap: &TapId) -> Result<IMMDevice, TapError> {
    // SAFETY: plain COM call on a live enumerator.
    unsafe { en.GetDefaultAudioEndpoint(eCapture, eConsole) }.map_err(|e| {
        let device = DeviceId::new(wasapi_core::DEFAULT_DEVICE);
        wasapi_core::open_error(code(&e), "default microphone", tap, Some(&device))
    })
}

pub(super) fn output_peak() -> Result<f32, TapError> {
    let en = enumerator()?;
    let err = |e: ::windows::core::Error| {
        wasapi_core::open_error(
            code(&e),
            "default output meter",
            &TapId::system_default(),
            None,
        )
    };
    // SAFETY: the enumerator and endpoint are live on this COM thread.
    let device = unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(err)?;
    // SAFETY: activates the endpoint's meter on the same thread.
    let meter: IAudioMeterInformation =
        unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(err)?;
    // SAFETY: plain call on a live meter.
    unsafe { meter.GetPeakValue() }.map_err(err)
}
