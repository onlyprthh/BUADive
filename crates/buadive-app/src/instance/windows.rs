//! A named event tells the running copy to show its window.
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
};
use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, SetEvent, WaitForSingleObject},
        UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow},
    },
    core::HSTRING,
};

/// Held by the running copy. Windows drops the event with the process, so a crash never blocks
/// the next launch.
pub struct Instance(Mutex<Option<OwnedHandle>>);

/// Copies that share a config file count as the same app. Separate profiles stay independent.
/// The hash input is the canonicalized config key, never the raw
/// spelling: relative, verbatim (`\\?\`), forward-slash and 8.3
/// short-name spellings of one profile must name one event, or
/// each spelling runs its own copy.
fn event_name(config: &Path) -> HSTRING {
    let hash = Sha256::digest(super::windows_config_key(config));
    HSTRING::from(format!("Local\\BUADive-{hash:x}"))
}

/// Silent claim attempt: `None` only when another copy holds the
/// event. Never signals the holder — an update successor retries
/// this while the old copy exits, and signalling a quitting copy
/// would lose the request and leave no copy running. A failure to
/// even check degrades to a held-but-empty instance (starting
/// twice is better than not starting), which also stops the
/// successor retrying a broken check until its deadline.
pub fn try_claim(config: &Path) -> Option<Instance> {
    let name = event_name(config);
    unsafe {
        match CreateEventW(None, false, false, &name) {
            Ok(event) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    // Drop our handle without setting the event.
                    drop(OwnedHandle::from_raw_handle(event.0));
                    None
                } else {
                    let handle = OwnedHandle::from_raw_handle(event.0);
                    Some(Instance(Mutex::new(Some(handle))))
                }
            }
            Err(e) => {
                tracing::warn!("Could not check for a running copy: {e}");
                Some(Instance(Mutex::new(None)))
            }
        }
    }
}

/// Asks the copy holding the event to show its window. Returns
/// whether a holder was actually signalled: `false` means the
/// holder exited first and this call created (then dropped) a
/// fresh event, so the caller must retry the claim instead of
/// exiting with no copy running.
pub fn signal_existing(config: &Path) -> bool {
    let name = event_name(config);
    unsafe {
        match CreateEventW(None, false, false, &name) {
            Ok(event) => {
                let handle = OwnedHandle::from_raw_handle(event.0);
                let existed = GetLastError() == ERROR_ALREADY_EXISTS;
                if existed {
                    // The user launched this process, so only it may
                    // pass on the right to come to the front.
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    if let Err(e) = SetEvent(event) {
                        tracing::warn!("Could not reach the running copy: {e}");
                    }
                }
                drop(handle);
                existed
            }
            Err(e) => {
                tracing::warn!("Could not reach the running copy: {e}");
                false
            }
        }
    }
}

/// Returns `None` after asking the copy that already runs to show its window.
pub fn claim(config: &Path) -> Option<Instance> {
    // The holder can exit between the failed claim and the
    // signal; signalling then creates a fresh event that nobody
    // holds, and exiting would leave no copy. Retry the claim
    // instead (bounded: each cycle needs a holder to exit).
    for _ in 0..8 {
        if let Some(instance) = try_claim(config) {
            return Some(instance);
        }
        if signal_existing(config) {
            return None;
        }
    }
    // Eight holders each exited mid-signal: the ninth holder (if
    // any) must still be signalled, or this launch vanishes
    // without showing the running copy.
    if signal_existing(config) {
        return None;
    }
    try_claim(config)
}

impl Instance {
    /// Whether another launch asked for the window since the last call.
    pub fn open_requested(&self) -> bool {
        self.0.lock().as_ref().is_some_and(|event| unsafe {
            WaitForSingleObject(HANDLE(event.as_raw_handle()), 0) == WAIT_OBJECT_0
        })
    }

    /// Lets the next launch start normally. Call before restarting for an update.
    pub fn release(&self) {
        self.0.lock().take();
    }
}
