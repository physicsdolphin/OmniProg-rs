//! Core domain logic for OmniProg-rs.
//!
//! SPDX-License-Identifier: GPL-3.0-or-later

pub mod buffer;
pub mod bus;
pub mod control;
pub mod crc32;
pub mod database;
pub mod error;
pub mod image;
pub mod model;
pub mod operation;
pub mod plan;
pub mod protocols;
pub mod range;
pub mod security;
pub mod sfdp;
pub mod training;

pub use buffer::{BufferDiff, DualBuffer, ReadBuffer, WriteBuffer};
pub use bus::{
    BusStats, FastBlankCheckResult, MemoryDetection, MemoryPattern, MemoryPatternCheckResult,
    MicrowireRequest, Programmer, ProgrammerCapabilities, ProgrammerInfo, ProgrammerProfile,
    SocketMode, SocketState, SpeedIndexTrainingAttempt, SpeedIndexTrainingResult,
    SpiChannelSetting, SpiChannelState, SpiMode, SpiSpeed, SpiTrainingAttempt, SpiTrainingResult,
    SpiVcc, spi_channel_label,
};
pub use control::{CancelToken, PAUSE_ACK_TIMEOUT, Phase, Progress};
pub use crc32::{Crc32, crc32};
pub use database::ChipDatabase;
pub use error::{Error, ErrorCode, Result};
pub use image::{FillPattern, Image, ImageLayout, fill_pattern_bytes};
pub use model::{
    ChipFamily, ChipGeometry, ChipSpec, EraseMap, EraseOp, EraseUnit, FourByteStyle, Voltage,
};
pub use operation::{
    Backup, BackupBlock, BufferVerifyStatus, ChipIdCheck, DetectionResult, DifferentialMode,
    OperationKind, OperationOptions, OperationOutcome, OperationReport, ProgrammerSession,
    VerifyMismatchInfo, VerifyResult, WriteMode, differential_segments,
};
pub use plan::{PlanMode, PlanPreview};
pub use range::ByteRange;
pub use security::{
    SecurityOpcodes, SecurityRegisterData, SecurityRegisterProfile, SecurityRegisterSpec,
    erase_security_register, read_security_register, security_erase_command, security_read_command,
    security_register_profile, security_write_command, write_security_register,
};
pub use sfdp::Sfdp;

pub fn fmt_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}
