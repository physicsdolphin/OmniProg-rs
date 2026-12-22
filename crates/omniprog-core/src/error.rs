// SPDX-License-Identifier: GPL-3.0-or-later
use std::fmt;

/// Stable error codes consumed by the UI (which owns localization).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    InvalidArgument,
    NotFound,
    Unsupported,
    DeviceNotFound,
    DriverUnavailable,
    Usb,
    Timeout,
    Cancelled,
    VerifyMismatch,
    WriteProtected,
    BadBlock,
    EccUncorrectable,
    ChipMismatch,
    Database,
    Io,
    Protocol,
    PartialState,
    Internal,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::NotFound => "not_found",
            Self::Unsupported => "unsupported",
            Self::DeviceNotFound => "device_not_found",
            Self::DriverUnavailable => "driver_unavailable",
            Self::Usb => "usb_error",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::VerifyMismatch => "verify_mismatch",
            Self::WriteProtected => "write_protected",
            Self::BadBlock => "bad_block",
            Self::EccUncorrectable => "ecc_uncorrectable",
            Self::ChipMismatch => "chip_mismatch",
            Self::Database => "database_error",
            Self::Io => "io_error",
            Self::Protocol => "protocol_error",
            Self::PartialState => "partial_state",
            Self::Internal => "internal_error",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("unsupported: {0}")]
    Unsupported(String),

    #[error("programmer not found: {0}")]
    DeviceNotFound(String),

    #[error("USB driver is not available for {device}: {hint}")]
    DriverUnavailable { device: String, hint: String },

    #[error("USB error: {0}")]
    Usb(String),

    #[error("timed out during {phase} after {timeout_ms} ms")]
    Timeout {
        phase: &'static str,
        timeout_ms: u64,
    },

    #[error("operation cancelled")]
    Cancelled,

    #[error("verify mismatch at 0x{offset:x}: expected 0x{expected:02x}, read 0x{actual:02x}")]
    VerifyMismatch {
        offset: u64,
        expected: u8,
        actual: u8,
    },

    #[error("verify CRC32 mismatch: expected 0x{expected:08x}, chip 0x{actual:08x}")]
    VerifyCrcMismatch { expected: u32, actual: u32 },

    #[error("blank check failed: first non-0xFF byte at 0x{address:x}")]
    BlankCheckFailed { address: u64 },

    #[error("pattern check failed at 0x{address:x}: expected {expected}")]
    PatternCheckFailed { address: u64, expected: String },

    #[error("chip is write protected (status 0x{status:02x}); unprotect explicitly before writing")]
    WriteProtected { status: u8 },

    #[error("bad block at 0x{offset:x}")]
    BadBlock { offset: u64 },

    #[error("uncorrectable ECC error at 0x{offset:x}")]
    EccUncorrectable { offset: u64 },

    #[error("chip mismatch: {0}")]
    ChipMismatch(String),

    #[error("database error: {0}")]
    Database(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("chip may be partially modified: {0}")]
    PartialState(String),

    #[error("internal error: {0}")]
    Internal(String),
}

impl Error {
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidArgument(_) => ErrorCode::InvalidArgument,
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::Unsupported(_) => ErrorCode::Unsupported,
            Self::DeviceNotFound(_) => ErrorCode::DeviceNotFound,
            Self::DriverUnavailable { .. } => ErrorCode::DriverUnavailable,
            Self::Usb(_) => ErrorCode::Usb,
            Self::Timeout { .. } => ErrorCode::Timeout,
            Self::Cancelled => ErrorCode::Cancelled,
            Self::VerifyMismatch { .. }
            | Self::VerifyCrcMismatch { .. }
            | Self::BlankCheckFailed { .. }
            | Self::PatternCheckFailed { .. } => ErrorCode::VerifyMismatch,
            Self::WriteProtected { .. } => ErrorCode::WriteProtected,
            Self::BadBlock { .. } => ErrorCode::BadBlock,
            Self::EccUncorrectable { .. } => ErrorCode::EccUncorrectable,
            Self::ChipMismatch(_) => ErrorCode::ChipMismatch,
            Self::Database(_) => ErrorCode::Database,
            Self::Io(_) => ErrorCode::Io,
            Self::Protocol(_) => ErrorCode::Protocol,
            Self::PartialState(_) => ErrorCode::PartialState,
            Self::Internal(_) => ErrorCode::Internal,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
