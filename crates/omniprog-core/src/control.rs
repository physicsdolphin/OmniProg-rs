// SPDX-License-Identifier: GPL-3.0-or-later
use crate::error::{Error, Result};
use crate::range::ByteRange;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a pause request may wait for the current command to finish and
/// reach a safe protocol checkpoint before it is abandoned.
pub const PAUSE_ACK_TIMEOUT: Duration = Duration::from_secs(10);

const PAUSE_RUNNING: u8 = 0;
const PAUSE_REQUESTED: u8 = 1;
const PAUSE_PAUSED: u8 = 2;

#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    pause_state: Arc<AtomicU8>,
    pause_deadline: Arc<Mutex<Option<Instant>>>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.clear_pause();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Requests a cooperative pause at the next safe `checkpoint()`.
    pub fn pause(&self) {
        self.pause_with_timeout(PAUSE_ACK_TIMEOUT);
    }

    /// Requests a cooperative pause that expires if no checkpoint acknowledges
    /// it in time. Once acknowledged the pause lasts until resumed or
    /// cancelled; the timeout only bounds entering the paused state.
    pub fn pause_with_timeout(&self, timeout: Duration) {
        if self.is_cancelled() {
            return;
        }
        if let Ok(mut deadline) = self.pause_deadline.lock() {
            *deadline = Some(Instant::now() + timeout);
        }
        if self
            .pause_state
            .compare_exchange(
                PAUSE_RUNNING,
                PAUSE_REQUESTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        if self.is_cancelled() {
            self.clear_pause();
        }
    }

    /// Cancels a pending pause request or resumes a paused worker.
    pub fn resume(&self) {
        self.clear_pause();
    }

    pub fn is_pause_requested(&self) -> bool {
        self.pause_state.load(Ordering::Acquire) == PAUSE_REQUESTED
    }

    /// True once a worker has actually reached a safe checkpoint and paused.
    pub fn is_paused(&self) -> bool {
        self.pause_state.load(Ordering::Acquire) == PAUSE_PAUSED
    }

    /// Non-blocking cancellation check used inside device polling loops.
    /// Pausing must never block mid-command while the programmer is still
    /// busy; use `checkpoint()` at completed-command boundaries instead.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Cancellation check plus a safe pause checkpoint. Call this only after
    /// the previous host command has fully completed and its result/progress
    /// has been reported, immediately before starting the next command.
    pub fn checkpoint(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if self
            .pause_state
            .compare_exchange(
                PAUSE_REQUESTED,
                PAUSE_PAUSED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            let expired = self
                .pause_deadline
                .lock()
                .ok()
                .and_then(|deadline| *deadline)
                .is_some_and(|deadline| Instant::now() >= deadline);
            if expired {
                let _ = self.pause_state.compare_exchange(
                    PAUSE_PAUSED,
                    PAUSE_RUNNING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            } else if let Ok(mut deadline) = self.pause_deadline.lock() {
                *deadline = None;
            }
            while self.pause_state.load(Ordering::Acquire) == PAUSE_PAUSED {
                if self.is_cancelled() {
                    self.clear_pause();
                    return Err(Error::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn reset(&self) {
        self.cancelled.store(false, Ordering::Release);
        self.clear_pause();
    }

    fn clear_pause(&self) {
        self.pause_state.store(PAUSE_RUNNING, Ordering::Release);
        if let Ok(mut deadline) = self.pause_deadline.lock() {
            *deadline = None;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Detecting,
    Reading,
    ReadingBackup,
    Erasing,
    Programming,
    Verifying,
    BlankChecking,
    Polling,
    Sfdp,
    Onfi,
    Copying,
}

impl Phase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Detecting => "detecting",
            Self::Reading => "reading",
            Self::ReadingBackup => "reading backup",
            Self::Erasing => "erasing",
            Self::Programming => "programming",
            Self::Verifying => "verifying",
            Self::BlankChecking => "checking blank",
            Self::Polling => "waiting for chip",
            Self::Sfdp => "reading SFDP",
            Self::Onfi => "reading ONFI",
            Self::Copying => "copying",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub phase: Phase,
    pub done: u64,
    pub total: u64,
    pub message: Option<String>,
    /// Absolute chip byte offset reached by the current operation/segment.
    #[serde(default)]
    pub offset: Option<u64>,
    /// Current differential RMW segment/cluster, for whole-chip highlighting.
    #[serde(default)]
    pub segment: Option<ByteRange>,
}

impl Progress {
    pub fn new(phase: Phase, done: u64, total: u64) -> Self {
        Self {
            phase,
            done,
            total,
            message: None,
            offset: None,
            segment: None,
        }
    }
}

pub type ProgressSink<'a> = &'a mut dyn FnMut(Progress);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_check_stays_non_blocking_while_pause_is_requested() {
        let token = CancelToken::new();
        token.pause();
        // Polling loops must be able to finish the in-flight command.
        assert!(token.check().is_ok());
        assert!(token.is_pause_requested());
        assert!(!token.is_paused());
    }

    #[test]
    fn checkpoint_pauses_after_ack_and_resumes_or_cancels() {
        let token = CancelToken::new();
        token.pause();
        let worker = token.clone();
        let waiter = std::thread::spawn(move || worker.checkpoint());
        let deadline = Instant::now() + Duration::from_secs(1);
        while !token.is_paused() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(token.is_paused(), "checkpoint must acknowledge the pause");
        assert!(!waiter.is_finished());
        token.resume();
        assert!(waiter.join().unwrap().is_ok());

        token.pause();
        let worker = token.clone();
        let waiter = std::thread::spawn(move || worker.checkpoint());
        let deadline = Instant::now() + Duration::from_secs(1);
        while !token.is_paused() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(token.is_paused());
        token.cancel();
        assert!(matches!(waiter.join().unwrap(), Err(Error::Cancelled)));
        token.reset();
        assert!(token.checkpoint().is_ok());
    }

    #[test]
    fn pause_that_never_reaches_a_checkpoint_expires_without_blocking_later() {
        let token = CancelToken::new();
        token.pause_with_timeout(Duration::from_millis(25));
        std::thread::sleep(Duration::from_millis(40));
        let started = Instant::now();
        assert!(token.checkpoint().is_ok());
        assert!(started.elapsed() < Duration::from_millis(20));
        assert!(!token.is_paused());
        assert!(!token.is_pause_requested());
    }

    #[test]
    fn acknowledged_pause_does_not_expire_while_waiting_for_resume() {
        let token = CancelToken::new();
        token.pause_with_timeout(Duration::from_millis(25));
        let worker = token.clone();
        let waiter = std::thread::spawn(move || worker.checkpoint());
        let deadline = Instant::now() + Duration::from_secs(1);
        while !token.is_paused() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(token.is_paused());
        std::thread::sleep(Duration::from_millis(60));
        assert!(token.is_paused());
        assert!(!waiter.is_finished());
        token.resume();
        assert!(waiter.join().unwrap().is_ok());
    }
}
