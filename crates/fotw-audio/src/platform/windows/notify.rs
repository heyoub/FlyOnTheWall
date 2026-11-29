//! Device-change notifications: `IMMNotificationClient` into the seam's
//! [`DeviceChangeSignal`], which the supervisor already turns into a debounced
//! rebuild. No parallel recovery path: this file only raises bits.
//!
//! The callbacks run on a thread the audio service owns and "must be
//! nonblocking" (the `IMMNotificationClient` contract), which is exactly
//! the contract [`DeviceChangeSignal::raise`] was written for: two atomic
//! read-modify-writes. The registration itself lives on a small thread of its
//! own that enters the MTA, registers, waits to be told to stop, unregisters
//! and leaves — so the enumerator and the client never cross a thread, and
//! unregistering never happens from inside a callback. The same thread
//! forwards default-output changes to the [`EventBus`] every
//! [`FORWARD_EVERY`], because publishing there allocates and locks and so
//! cannot happen in the callback.

use std::sync::Arc;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use ::windows::Win32::Foundation::PROPERTYKEY;
use ::windows::Win32::Media::Audio::{
    DEVICE_STATE, EDataFlow, ERole, IMMNotificationClient, IMMNotificationClient_Impl,
};
use ::windows::core::PCWSTR;
use windows_core::implement;

use super::com::{Apartment, code};
use super::devices;
use crate::device_change::{DeviceChangeKind, DeviceChangeSignal};
use crate::error::TapError;
use crate::events::{EventBus, PlatformEvent};
use crate::platform::wasapi_core;
use crate::tap::DeviceWatch;

/// How often the watcher thread forwards changes to the event bus.
const FORWARD_EVERY: Duration = Duration::from_millis(100);

#[implement(IMMNotificationClient)]
struct Notifier {
    /// The supervisor's mailbox.
    signal: Arc<DeviceChangeSignal>,
    /// Ours, drained by the watcher thread for the event bus.
    forward: Arc<DeviceChangeSignal>,
    /// Which default endpoint this watcher follows. None follows both.
    selected: Option<DeviceChangeKind>,
}

impl IMMNotificationClient_Impl for Notifier_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> ::windows::core::Result<()> {
        self.signal.raise(DeviceChangeKind::DeviceList);
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> ::windows::core::Result<()> {
        self.signal.raise(DeviceChangeKind::DeviceList);
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> ::windows::core::Result<()> {
        self.signal.raise(DeviceChangeKind::DeviceList);
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _: &PCWSTR,
    ) -> ::windows::core::Result<()> {
        wasapi_core::route_default_change(
            flow.0,
            role.0,
            self.selected,
            &self.signal,
            &self.forward,
        );
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> ::windows::core::Result<()> {
        // Deliberately ignored. A format change on a device we are capturing
        // disconnects its session ("preferred stream format changed") and the
        // stream then fails with AUDCLNT_E_DEVICE_INVALIDATED, which the tap
        // reports itself. Raising StreamFormat here would rebuild both legs
        // for property changes on unrelated devices.
        Ok(())
    }
}

/// Keeps the notification client registered. Dropping it unregisters.
pub struct DeviceWatcher {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for DeviceWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceWatcher")
            .field(
                "running",
                &self.thread.as_ref().is_some_and(|t| !t.is_finished()),
            )
            .finish()
    }
}

impl DeviceWatch for DeviceWatcher {}

impl Drop for DeviceWatcher {
    fn drop(&mut self) {
        // Hanging up the channel is the stop request.
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !thread.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

pub(super) fn watch(
    signal: Arc<DeviceChangeSignal>,
    bus: Arc<EventBus>,
    selected: Option<DeviceChangeKind>,
) -> Result<DeviceWatcher, TapError> {
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), TapError>>(1);
    let thread = std::thread::Builder::new()
        .name("fotw-wasapi-notify".into())
        .spawn(move || {
            let _apartment = match Apartment::enter_mta() {
                Ok(a) => a,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let en = match devices::enumerator() {
                Ok(en) => en,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let forward = Arc::new(DeviceChangeSignal::default());
            let client: IMMNotificationClient = Notifier {
                signal,
                forward: forward.clone(),
                selected,
            }
            .into();
            // SAFETY: registers a live interface; unregistered below on this
            // same thread, never from inside a callback.
            if let Err(e) = unsafe { en.RegisterEndpointNotificationCallback(&client) } {
                let _ = ready_tx.send(Err(TapError::platform(format!(
                    "cannot register for audio device notifications (0x{:08X})",
                    code(&e) as u32
                ))));
                return;
            }
            let _ = ready_tx.send(Ok(()));
            while let Err(mpsc::RecvTimeoutError::Timeout) = stop_rx.recv_timeout(FORWARD_EVERY) {
                if forward.take().contains(DeviceChangeKind::DefaultOutput) {
                    bus.emit(PlatformEvent::DefaultOutputChanged);
                }
            }
            // SAFETY: balances the registration above.
            let _ = unsafe { en.UnregisterEndpointNotificationCallback(&client) };
        })
        .map_err(|e| TapError::io("spawning the audio notification thread", e))?;
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(DeviceWatcher {
            stop: Some(stop_tx),
            thread: Some(thread),
        }),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(TapError::platform(
            "audio device notifications did not register in time",
        )),
    }
}
