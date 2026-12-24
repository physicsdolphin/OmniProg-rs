// SPDX-License-Identifier: GPL-3.0-or-later
//! Structured engine errors.
//!
//! Every error carries a stable [`ErrorCode`] (shared with `omniprog-core`), a
//! [`MessageId`] plus structured [`Params`] for localization, and an optional
//! raw technical detail string from the OS, USB stack or protocol layer. The
//! detail string is diagnostic only and is never treated as a localized
//! message.

use crate::message::{MessageId, Params};
use omniprog_core::error::{Error, ErrorCode};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineError {
    pub code: ErrorCode,
    pub message_id: MessageId,
    pub params: Params,
    /// Raw technical detail (OS/USB/protocol text). Untranslated and not meant
    /// as a primary user-facing sentence.
    pub detail: Option<String>,
}

impl EngineError {
    pub fn new(code: ErrorCode, message_id: MessageId) -> Self {
        Self {
            code,
            message_id,
            params: Params::new(),
            detail: None,
        }
    }

    pub fn with_params(mut self, params: Params) -> Self {
        self.params = params;
        self
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn with_error_code_param(mut self) -> Self {
        self.params = self.params.with_error_code("cause_code", self.code);
        self
    }

    /// Convert a core/protocol error into a structured engine error, keeping
    /// structured fields from known variants and preserving the raw text as
    /// technical detail.
    pub fn from_core(message_id: MessageId, mut params: Params, err: &Error) -> Self {
        let code = err.code();
        params = params.with_error_code("cause_code", code);
        match err {
            Error::VerifyMismatch {
                offset,
                expected,
                actual,
            } => {
                params = params
                    .with_u64("offset", *offset)
                    .with_u64("expected", u64::from(*expected))
                    .with_u64("actual", u64::from(*actual));
            }
            Error::VerifyCrcMismatch { expected, actual } => {
                params = params
                    .with_u64("expected_crc32", u64::from(*expected))
                    .with_u64("actual_crc32", u64::from(*actual));
            }
            Error::BlankCheckFailed { address } | Error::PatternCheckFailed { address, .. } => {
                params = params.with_u64("offset", *address);
                if let Error::PatternCheckFailed { expected, .. } = err {
                    params = params.with_text("expected_pattern", expected.clone());
                }
            }
            Error::WriteProtected { status } => {
                params = params.with_u64("status", u64::from(*status));
            }
            Error::BadBlock { offset } | Error::EccUncorrectable { offset } => {
                params = params.with_u64("offset", *offset);
            }
            Error::Timeout { phase, timeout_ms } => {
                params = params
                    .with_text("phase", *phase)
                    .with_u64("timeout_ms", *timeout_ms);
            }
            Error::ChipMismatch(_) => {}
            Error::DriverUnavailable { device, hint } => {
                params = params
                    .with_text("device", device.clone())
                    .with_text("hint", hint.clone());
            }
            Error::DeviceNotFound(detail)
            | Error::Unsupported(detail)
            | Error::InvalidArgument(detail)
            | Error::NotFound(detail)
            | Error::Usb(detail)
            | Error::Database(detail)
            | Error::Protocol(detail)
            | Error::PartialState(detail)
            | Error::Internal(detail) => {
                let _ = detail;
            }
            Error::Cancelled | Error::Io(_) => {}
        }
        Self {
            code,
            message_id,
            params,
            detail: match err {
                Error::Cancelled => None,
                _ => Some(err.to_string()),
            },
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.code == ErrorCode::Cancelled
    }

    pub fn is_indeterminate_risk(&self) -> bool {
        matches!(
            self.code,
            ErrorCode::Cancelled
                | ErrorCode::Timeout
                | ErrorCode::Usb
                | ErrorCode::Io
                | ErrorCode::Protocol
                | ErrorCode::PartialState
                | ErrorCode::DeviceNotFound
                | ErrorCode::DriverUnavailable
        )
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message_id)?;
        for (key, value) in self.params.iter() {
            write!(f, " {key}={value:?}")?;
        }
        if let Some(detail) = &self.detail {
            write!(f, " ({detail})")?;
        }
        Ok(())
    }
}

impl std::error::Error for EngineError {}
