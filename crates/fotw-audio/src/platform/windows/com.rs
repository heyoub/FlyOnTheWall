//! RAII owners for the native resources this backend touches, and the small
//! helpers every other file uses. Each `unsafe` block here is one call.

use std::marker::PhantomData;
use std::sync::OnceLock;
use std::time::Duration;

use ::windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE};
use ::windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use ::windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use ::windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
};
use ::windows::core::{PWSTR, w};

use crate::error::TapError;

/// The `HRESULT` of a failed call, as the plain integer the core classifies.
pub(super) fn code(e: &::windows::core::Error) -> i32 {
    e.code().0
}

/// This thread's membership of the COM multithreaded apartment.
///
/// Every thread in this backend that touches an audio object is one we
/// spawned, enters the MTA first and leaves it last, so the objects it
/// creates never cross an apartment. Not `Send`: `CoUninitialize` must run on
/// the thread that initialised.
pub(super) struct Apartment {
    uninitialize: bool,
    _thread_bound: PhantomData<*const ()>,
}

impl Apartment {
    pub(super) fn enter_mta() -> Result<Self, TapError> {
        // SAFETY: plain FFI call with no pointers; reserved argument is None.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            // S_OK and S_FALSE both take a reference that must be released.
            Ok(Self {
                uninitialize: true,
                _thread_bound: PhantomData,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Already in an STA (not one of our threads). The audio objects
            // are free-threaded, so carry on, but do not uninitialise what
            // we did not initialise.
            Ok(Self {
                uninitialize: false,
                _thread_bound: PhantomData,
            })
        } else {
            Err(TapError::platform(format!(
                "CoInitializeEx failed (0x{:08X})",
                hr.0 as u32
            )))
        }
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.uninitialize {
            // SAFETY: balances the successful CoInitializeEx on this same
            // thread (the type is !Send); every COM object created under it
            // is owned by values declared after it and therefore dropped first.
            unsafe { CoUninitialize() };
        }
    }
}

/// A `CoTaskMemAlloc`ed pointer handed out by an API (a `WAVEFORMATEX`).
pub(super) struct CoTaskMem<T>(pub(super) *mut T);

impl<T> Drop for CoTaskMem<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from an API documented to allocate it
            // with CoTaskMemAlloc, and it is freed exactly once, here.
            unsafe { CoTaskMemFree(Some(self.0.cast_const().cast())) };
        }
    }
}

/// Copy a `CoTaskMemAlloc`ed wide string (an endpoint id) and free it.
pub(super) fn take_pwstr(p: PWSTR) -> Result<String, TapError> {
    let owned = CoTaskMem(p.0);
    if owned.0.is_null() {
        return Err(TapError::platform("an endpoint returned a null id"));
    }
    // SAFETY: a non-null, NUL-terminated wide string owned by `owned`, which
    // outlives this read.
    unsafe { p.to_string() }.map_err(|_| TapError::platform("an endpoint id is not valid UTF-16"))
}

/// An auto-reset Win32 event, closed on drop.
pub(super) struct Event(pub(super) HANDLE);

impl Event {
    pub(super) fn auto_reset() -> Result<Self, TapError> {
        // SAFETY: no security attributes, unnamed, auto-reset, unsignalled.
        let h = unsafe { CreateEventW(None, false, false, None) }.map_err(|e| {
            TapError::platform(format!("CreateEventW failed (0x{:08X})", code(&e) as u32))
        })?;
        Ok(Self(h))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateEventW and is closed once. The
        // stream that signalled it has been stopped and released by then
        // (the owning struct orders its fields accordingly).
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// MMCSS registration of the current thread, reverted on drop.
///
/// Best effort: a thread that cannot register still captures, at normal
/// priority, which is what a shared-mode client gets anyway on a quiet box.
pub(super) struct Mmcss(Option<HANDLE>);

impl Mmcss {
    pub(super) fn register() -> Self {
        let mut index = 0u32;
        // SAFETY: a static task name and a live out-pointer.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) }.ok();
        Self(handle)
    }

    pub(super) fn registered(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for Mmcss {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            // SAFETY: the handle came from AvSetMmThreadCharacteristicsW on
            // this thread (Mmcss lives on the capture thread's stack).
            let _ = unsafe { AvRevertMmThreadCharacteristics(h) };
        }
    }
}

/// The QPC counter in nanoseconds.
///
/// `GetBuffer` reports positions on this counter (in 100 ns units), and
/// Rust's `Instant` — the base of [`crate::clock::host_ns`] off macOS — is
/// also QPC on Windows, so the two differ by a constant the core measures.
pub(super) fn qpc_ns() -> u64 {
    static FREQ: OnceLock<u64> = OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: live out-pointer. Documented never to fail on XP and later.
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        u64::try_from(f).unwrap_or(0).max(1)
    });
    let mut c = 0i64;
    // SAFETY: live out-pointer. Documented never to fail on XP and later.
    let _ = unsafe { QueryPerformanceCounter(&mut c) };
    let c = u128::from(u64::try_from(c).unwrap_or(0));
    u64::try_from(c * 1_000_000_000 / u128::from(freq)).unwrap_or(u64::MAX)
}

#[cfg(test)]
pub(super) use super::super::query::QueryGate;
use super::super::query::{QueryPurpose, run_query};

pub(super) fn on_com_thread<T: Send + 'static>(
    purpose: QueryPurpose,
    timeout: Duration,
    f: impl FnOnce() -> Result<T, TapError> + Send + 'static,
) -> Result<T, TapError> {
    run_query(purpose, timeout, move || {
        Apartment::enter_mta().and_then(|_apartment| f())
    })
}
