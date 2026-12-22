// SPDX-License-Identifier: GPL-3.0-or-later
use crate::error::{Error, Result};
use crate::range::ByteRange;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn reset(&self) {
        self.0.store(false, Ordering::Release);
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
