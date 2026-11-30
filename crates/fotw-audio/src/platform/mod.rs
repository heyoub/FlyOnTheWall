//! Per-OS backends behind the seam.
//!
//! Real capture is cfg-gated so nothing macOS- or Windows-specific compiles on
//! Linux, and CI cross-checks this crate against `x86_64-pc-windows-msvc`.
//! Building the seam before any capture code costs a few days; retrofitting it
//! later costs weeks plus macOS regression risk (docs/REQUIREMENTS.md 6.5).

pub mod file;
pub mod stub;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "linux")]
pub mod linux;

// The hardware-free half of the Windows backend: compiled into every test
// build so its decisions are exercised on all three CI platforms.
#[cfg(any(target_os = "windows", test))]
mod query;
#[cfg(any(target_os = "windows", test))]
mod wasapi_core;

pub use crate::platform::stub::StubPlatform;

#[cfg(target_os = "macos")]
pub use crate::platform::macos::MacOsPlatform;

#[cfg(target_os = "windows")]
pub use crate::platform::windows::WindowsPlatform;

/// The backend for the OS this binary was built for.
///
/// Callers never gain an `#[cfg]`: the type differs per platform but the
/// trait does not.
#[cfg(target_os = "macos")]
#[must_use]
pub fn host() -> MacOsPlatform {
    MacOsPlatform::new()
}

/// The backend for the OS this binary was built for.
#[cfg(target_os = "windows")]
#[must_use]
pub fn host() -> WindowsPlatform {
    WindowsPlatform::new()
}

/// The backend for the OS this binary was built for.
///
/// Linux resolves to [`StubPlatform`], which refuses to open anything with a
/// typed error rather than recording silence.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[must_use]
pub fn host() -> StubPlatform {
    StubPlatform::new()
}

/// Whether persistent application exclusions are available, without opening audio.
#[must_use]
pub fn application_exclusions_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::application_exclusions::supported()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Resolve installed application and helper identities without launching it.
///
/// # Errors
/// Unsupported runtime, missing installation or unconfirmed helper identity.
pub fn application_exclusion_family(
    bundle_id: &str,
) -> Result<Vec<crate::AppRef>, crate::TapError> {
    #[cfg(target_os = "macos")]
    {
        macos::application_exclusions::family(bundle_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = bundle_id;
        Err(crate::TapError::unsupported(
            "application exclusions are unavailable on this platform",
        ))
    }
}
