// SPDX-License-Identifier: GPL-3.0-or-later
//! Platform integration abstractions shared by the engine and frontends.
//!
//! The crate exposes three small, UI-independent facilities:
//!
//! * [`hotplug`]: USB hotplug notifications as an injectable polled watcher,
//!   with a `nusb` backend, a sysfs/enumeration polling fallback and a fake
//!   watcher for tests. Events are availability hints only; they never
//!   authorize reconnecting to a device or resuming an interrupted operation.
//! * [`sleep`]: an RAII guard that inhibits system sleep only while a real
//!   mutation is armed. Unsupported platforms return a typed status instead
//!   of failing silently or pretending to be active.
//! * [`diagnostics`]: typed, stable diagnostic IDs and parameters derived from
//!   the read-only USB inspection in `omniprog-transport`, with no localized
//!   sentences.
//!
//! A minimal monotonic clock helper lives in [`time`].

pub mod diagnostics;
pub mod hotplug;
pub mod sleep;
pub mod time;

pub use diagnostics::{
    Diagnostic, DiagnosticId, DiagnosticParamKey, DiagnosticParams, DiagnosticSeverity,
    EXPECTED_XTW5_ENDPOINTS, diagnose_device, diagnose_devices, diagnose_open_error,
    diagnose_open_problem, diagnose_usb, open_problem_tag,
};
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub use hotplug::NusbHotplugWatcher;
pub use hotplug::{
    FakeHotplugWatcher, HOTPLUG_POLL_INTERVAL, HotplugBackend, HotplugDevice, HotplugEvent,
    HotplugWatcher, PollingHotplugWatcher, system_hotplug_watcher,
};
pub use sleep::{
    SleepGuard, SleepInhibitError, SleepInhibitStatus, SleepInhibitor, SleepLease,
    SystemSleepInhibitor, TargetPlatform, inhibit_sleep,
};
pub use time::{monotonic_elapsed_between, monotonic_elapsed_since, monotonic_now};
