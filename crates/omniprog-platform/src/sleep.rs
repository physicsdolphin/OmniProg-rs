// SPDX-License-Identifier: GPL-3.0-or-later
//! Sleep inhibition for the duration of real chip/programmer mutations.
//!
//! Only the engine may arm a guard, and only around operations that actually
//! change chip or programmer state (erase, program, security-register writes,
//! etc.). Read-only inspection, reads and idle waiting must use
//! [`SleepGuard::inactive`] so the machine can sleep normally.
//!
//! The guard is RAII: dropping an active guard releases the OS request. It is
//! intentionally `!Send` because Windows' `SetThreadExecutionState` is
//! per-thread; create and drop the guard on the worker thread that performs
//! the mutation. Guards must not overlap; the engine serializes mutations.
//!
//! Platform support:
//!
//! * Windows: `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)`.
//! * macOS: `IOPMAssertionCreateWithName` with
//!   `PreventUserIdleSystemSleep`, released with `IOPMAssertionRelease`.
//! * Linux and other platforms: typed [`SleepInhibitError::Unsupported`] no-op.
//!   A logind D-Bus inhibitor is deliberately not implemented here to avoid
//!   pulling a D-Bus stack into this crate.

use std::fmt;
use std::marker::PhantomData;
use std::rc::Rc;

/// Operating system family reported in typed status/errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPlatform {
    Linux,
    Windows,
    MacOs,
    Other,
}

impl TargetPlatform {
    /// Platform this crate was compiled for.
    pub const fn current() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            Self::Other
        }
    }
}

/// Typed failure to acquire sleep inhibition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepInhibitError {
    /// This platform has no sleep-inhibition backend; the guard is a no-op.
    Unsupported(TargetPlatform),
    /// The OS API was present but rejected the request.
    OsFailure,
}

impl fmt::Display for SleepInhibitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(platform) => {
                write!(f, "sleep inhibition unsupported on {platform:?}")
            }
            Self::OsFailure => f.write_str("sleep inhibition OS call failed"),
        }
    }
}

impl std::error::Error for SleepInhibitError {}

/// Resulting state of a [`SleepGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepInhibitStatus {
    /// Guard was not armed; nothing is inhibited and dropping it does nothing.
    Inactive,
    /// The OS accepted the inhibit request; dropping the guard releases it.
    Active,
    /// Platform has no backend; the guard is inert.
    Unsupported(TargetPlatform),
    /// OS call failed; the guard is inert.
    Failed,
}

impl SleepInhibitStatus {
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }
}

/// An acquired inhibit request that must be released exactly once.
pub trait SleepLease {
    fn release(&mut self);
}

/// Platform backend that can acquire a sleep-inhibit lease.
///
/// Injectable so tests can use a recording backend without touching OS state.
pub trait SleepInhibitor {
    fn acquire(&self, reason: &str) -> Result<Box<dyn SleepLease>, SleepInhibitError>;
}

/// System sleep inhibitor using the native backend when available.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemSleepInhibitor;

impl SystemSleepInhibitor {
    pub const fn new() -> Self {
        Self
    }
}

impl SleepInhibitor for SystemSleepInhibitor {
    fn acquire(&self, reason: &str) -> Result<Box<dyn SleepLease>, SleepInhibitError> {
        platform::acquire(reason)
    }
}

/// RAII sleep-inhibition guard.
///
/// Inert guards ([`SleepGuard::inactive`] or a failed/unsupported acquire)
/// never call the backend on drop.
pub struct SleepGuard {
    lease: Option<Box<dyn SleepLease>>,
    status: SleepInhibitStatus,
    // Windows' SetThreadExecutionState applies to the calling thread, so an
    // active guard must be released on the thread that acquired it.
    _not_send: PhantomData<Rc<()>>,
}

impl SleepGuard {
    /// Arms sleep inhibition using the system backend.
    ///
    /// Use only around real mutations. If unsupported or the OS call fails,
    /// the returned guard is inert and its status says why.
    pub fn inhibit(reason: &str) -> Self {
        Self::inhibit_with(&SystemSleepInhibitor::new(), reason)
    }

    /// Arms sleep inhibition using an injected backend.
    pub fn inhibit_with(inhibitor: &dyn SleepInhibitor, reason: &str) -> Self {
        match inhibitor.acquire(reason) {
            Ok(lease) => Self {
                lease: Some(lease),
                status: SleepInhibitStatus::Active,
                _not_send: PhantomData,
            },
            Err(SleepInhibitError::Unsupported(platform)) => Self {
                lease: None,
                status: SleepInhibitStatus::Unsupported(platform),
                _not_send: PhantomData,
            },
            Err(SleepInhibitError::OsFailure) => Self {
                lease: None,
                status: SleepInhibitStatus::Failed,
                _not_send: PhantomData,
            },
        }
    }

    /// Creates an inert guard for code paths that do not mutate hardware.
    pub const fn inactive() -> Self {
        Self {
            lease: None,
            status: SleepInhibitStatus::Inactive,
            _not_send: PhantomData,
        }
    }

    pub const fn status(&self) -> SleepInhibitStatus {
        self.status
    }

    pub fn is_active(&self) -> bool {
        self.status.is_active() && self.lease.is_some()
    }

    /// True when no OS inhibit request is held (inactive, unsupported or failed).
    pub fn is_inert(&self) -> bool {
        self.lease.is_none()
    }
}

impl fmt::Debug for SleepGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SleepGuard")
            .field("status", &self.status)
            .field("inert", &self.is_inert())
            .finish()
    }
}

impl Drop for SleepGuard {
    fn drop(&mut self) {
        if let Some(mut lease) = self.lease.take() {
            lease.release();
        }
    }
}

/// Convenience wrapper for [`SleepGuard::inhibit`].
pub fn inhibit_sleep(reason: &str) -> SleepGuard {
    SleepGuard::inhibit(reason)
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{SleepInhibitError, SleepLease};
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };

    pub(super) fn acquire(_reason: &str) -> Result<Box<dyn SleepLease>, SleepInhibitError> {
        // SAFETY: SetThreadExecutionState takes only bitflags and has no
        // pointer arguments; failures are reported as a zero return value.
        let previous = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        if previous == 0 {
            Err(SleepInhibitError::OsFailure)
        } else {
            Ok(Box::new(WindowsLease))
        }
    }

    struct WindowsLease;

    impl SleepLease for WindowsLease {
        fn release(&mut self) {
            // SAFETY: ES_CONTINUOUS clears the thread's execution state; no
            // pointers are involved.
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{SleepInhibitError, SleepLease};
    use std::ffi::{CString, c_char, c_void};

    type CFStringRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type IOReturn = i32;
    type IOPMAssertionID = u32;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
    const K_IOPM_ASSERTION_TYPE_PREVENT_USER_IDLE_SYSTEM_SLEEP: &str = "PreventUserIdleSystemSleep";

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: CFAllocatorRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            assertion_level: u32,
            assertion_name: CFStringRef,
            assertion_id: *mut IOPMAssertionID,
        ) -> IOReturn;
        fn IOPMAssertionRelease(assertion_id: IOPMAssertionID) -> IOReturn;
    }

    struct CfString(CFStringRef);

    impl CfString {
        fn new(text: &str) -> Option<Self> {
            let c_string = CString::new(text).ok()?;
            // SAFETY: c_string is NUL-terminated and valid for the call; null
            // allocator selects kCFAllocatorDefault.
            let raw = unsafe {
                CFStringCreateWithCString(
                    std::ptr::null(),
                    c_string.as_ptr(),
                    K_CF_STRING_ENCODING_UTF8,
                )
            };
            if raw.is_null() { None } else { Some(Self(raw)) }
        }
    }

    impl Drop for CfString {
        fn drop(&mut self) {
            // SAFETY: self.0 was returned by CFStringCreateWithCString and is
            // released exactly once here.
            unsafe { CFRelease(self.0) };
        }
    }

    pub(super) fn acquire(reason: &str) -> Result<Box<dyn SleepLease>, SleepInhibitError> {
        let assertion_type = CfString::new(K_IOPM_ASSERTION_TYPE_PREVENT_USER_IDLE_SYSTEM_SLEEP)
            .ok_or(SleepInhibitError::OsFailure)?;
        let name_text = if reason.trim().is_empty() {
            "OmniProg"
        } else {
            reason
        };
        let assertion_name = CfString::new(name_text).ok_or(SleepInhibitError::OsFailure)?;
        let mut id: IOPMAssertionID = 0;
        // SAFETY: both CFStrings are live for the duration of the call and
        // the out-pointer is valid; IOPMAssertionCreateWithName copies what it
        // needs and returns non-zero on failure.
        let status = unsafe {
            IOPMAssertionCreateWithName(
                assertion_type.0,
                K_IOPM_ASSERTION_LEVEL_ON,
                assertion_name.0,
                &mut id,
            )
        };
        if status != 0 {
            return Err(SleepInhibitError::OsFailure);
        }
        Ok(Box::new(MacLease { id }))
    }

    struct MacLease {
        id: IOPMAssertionID,
    }

    impl SleepLease for MacLease {
        fn release(&mut self) {
            // SAFETY: self.id was returned by IOPMAssertionCreateWithName and
            // is released exactly once when the guard drops.
            unsafe {
                IOPMAssertionRelease(self.id);
            }
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    use super::{SleepInhibitError, SleepLease, TargetPlatform};

    pub(super) fn acquire(_reason: &str) -> Result<Box<dyn SleepLease>, SleepInhibitError> {
        Err(SleepInhibitError::Unsupported(TargetPlatform::current()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Default)]
    struct Recording {
        acquires: Vec<String>,
        releases: usize,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Outcome {
        Grant,
        Unsupported(TargetPlatform),
        OsFailure,
    }

    struct RecordingInhibitor {
        state: Arc<Mutex<Recording>>,
        outcome: Outcome,
    }

    struct RecordingLease {
        state: Arc<Mutex<Recording>>,
    }

    impl SleepLease for RecordingLease {
        fn release(&mut self) {
            self.state.lock().unwrap().releases += 1;
        }
    }

    impl SleepInhibitor for RecordingInhibitor {
        fn acquire(&self, reason: &str) -> Result<Box<dyn SleepLease>, SleepInhibitError> {
            self.state.lock().unwrap().acquires.push(reason.to_owned());
            match self.outcome {
                Outcome::Grant => Ok(Box::new(RecordingLease {
                    state: Arc::clone(&self.state),
                })),
                Outcome::Unsupported(platform) => Err(SleepInhibitError::Unsupported(platform)),
                Outcome::OsFailure => Err(SleepInhibitError::OsFailure),
            }
        }
    }

    fn inhibitor(outcome: Outcome) -> (RecordingInhibitor, Arc<Mutex<Recording>>) {
        let state = Arc::new(Mutex::new(Recording::default()));
        (
            RecordingInhibitor {
                state: Arc::clone(&state),
                outcome,
            },
            state,
        )
    }

    #[test]
    fn inactive_guard_is_inert_and_touches_no_backend() {
        let guard = SleepGuard::inactive();
        assert_eq!(guard.status(), SleepInhibitStatus::Inactive);
        assert!(!guard.is_active());
        assert!(guard.is_inert());
        drop(guard);
    }

    #[test]
    fn active_guard_acquires_once_and_releases_on_drop() {
        let (backend, state) = inhibitor(Outcome::Grant);
        {
            let guard = SleepGuard::inhibit_with(&backend, "flash_mutation");
            assert_eq!(guard.status(), SleepInhibitStatus::Active);
            assert!(guard.is_active());
            assert!(!guard.is_inert());
            let recorded = state.lock().unwrap();
            assert_eq!(recorded.acquires, vec!["flash_mutation"]);
            assert_eq!(recorded.releases, 0);
        }
        let recorded = state.lock().unwrap();
        assert_eq!(recorded.acquires, vec!["flash_mutation"]);
        assert_eq!(recorded.releases, 1);
    }

    #[test]
    fn unsupported_and_failed_guards_are_inert() {
        let (backend, state) = inhibitor(Outcome::Unsupported(TargetPlatform::Linux));
        {
            let guard = SleepGuard::inhibit_with(&backend, "erase");
            assert_eq!(
                guard.status(),
                SleepInhibitStatus::Unsupported(TargetPlatform::Linux)
            );
            assert!(!guard.is_active());
            assert!(guard.is_inert());
        }
        assert_eq!(state.lock().unwrap().acquires, vec!["erase"]);
        assert_eq!(state.lock().unwrap().releases, 0);

        let (backend, state) = inhibitor(Outcome::OsFailure);
        {
            let guard = SleepGuard::inhibit_with(&backend, "program");
            assert_eq!(guard.status(), SleepInhibitStatus::Failed);
            assert!(!guard.is_active());
            assert!(guard.is_inert());
        }
        assert_eq!(state.lock().unwrap().acquires, vec!["program"]);
        assert_eq!(state.lock().unwrap().releases, 0);
    }

    #[test]
    fn platform_support_is_typed() {
        assert_eq!(TargetPlatform::current(), platform_family());
        if cfg!(target_os = "linux") {
            let guard = inhibit_sleep("test");
            assert_eq!(
                guard.status(),
                SleepInhibitStatus::Unsupported(TargetPlatform::Linux)
            );
            assert!(guard.is_inert());
        }
    }

    fn platform_family() -> TargetPlatform {
        if cfg!(target_os = "linux") {
            TargetPlatform::Linux
        } else if cfg!(target_os = "windows") {
            TargetPlatform::Windows
        } else if cfg!(target_os = "macos") {
            TargetPlatform::MacOs
        } else {
            TargetPlatform::Other
        }
    }
}
