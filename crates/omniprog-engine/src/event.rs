// SPDX-License-Identifier: GPL-3.0-or-later
//! Events emitted by the engine worker.

use crate::buffer::{BufferSnapshot, BufferUpdate};
use crate::error::EngineError;
use crate::message::{LogEntry, MessageId};
use crate::policy::{DeviceIdentity, DevicePolicy};
use crate::token::OperationToken;
use crate::types::{
    BufferStateInfo, ChannelBinding, ChipFingerprint, ChipRow, ChipSelectionSource,
    DetectionSummary, DeviceSessionInfo, EngineState, IndeterminateState, MutationKind,
    MutationRequest, OperationSettings,
};
use omniprog_core::bus::{BusStats, SpiSpeed, SpiVcc};
use omniprog_core::control::Phase;
use omniprog_core::model::ChipFamily;
use omniprog_core::operation::{DifferentialMode, OperationKind, OperationReport, VerifyResult};
use omniprog_core::plan::{PlanMode, PlanPreview};
use omniprog_core::range::ByteRange;
use omniprog_core::sfdp::Sfdp;
use omniprog_transport::DriverBackend;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub backend: DriverBackend,
    pub index: usize,
    pub id: String,
    pub name: String,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectReason {
    Requested,
    DeviceUnplugged,
    SessionReplaced,
    EnumerationEmpty,
    ConnectionFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferResetReason {
    ChipSelected,
    CopiedReadToWrite,
    Swapped,
    AfterMutation,
    Cleared,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenInvalidationReason {
    StateChanged,
    SessionChanged,
    BufferChanged,
    SettingsChanged,
    ChipChanged,
    DeviceConfigChanged,
    Disconnected,
}

impl TokenInvalidationReason {
    pub const fn message_id(self) -> MessageId {
        match self {
            Self::StateChanged => MessageId::TokenInvalidated,
            Self::SessionChanged | Self::Disconnected => MessageId::DeviceSessionInvalidated,
            Self::BufferChanged => MessageId::MutationBlockedBufferChanged,
            Self::SettingsChanged | Self::DeviceConfigChanged => {
                MessageId::MutationBlockedSettingsChanged
            }
            Self::ChipChanged => MessageId::MutationBlockedChipChanged,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StateChanged => "state_changed",
            Self::SessionChanged => "session_changed",
            Self::BufferChanged => "buffer_changed",
            Self::SettingsChanged => "settings_changed",
            Self::ChipChanged => "chip_changed",
            Self::DeviceConfigChanged => "device_config_changed",
            Self::Disconnected => "disconnected",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationId {
    Read,
    Verify,
    VerifyChipId,
    BlankCheck,
    PatternCheck,
    Write,
    Erase,
    SecurityRegisterRead,
    SecurityRegisterWrite,
    SecurityRegisterErase,
    CopyToSecondChip,
    Sfdp,
    ScanBadBlocks,
    Benchmark,
    SpiTrain,
    FirmwareUpdate,
}

impl OperationId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Verify => "verify",
            Self::VerifyChipId => "verify_chip_id",
            Self::BlankCheck => "blank_check",
            Self::PatternCheck => "pattern_check",
            Self::Write => "write",
            Self::Erase => "erase",
            Self::SecurityRegisterRead => "security_register_read",
            Self::SecurityRegisterWrite => "security_register_write",
            Self::SecurityRegisterErase => "security_register_erase",
            Self::CopyToSecondChip => "copy_to_second_chip",
            Self::Sfdp => "sfdp",
            Self::ScanBadBlocks => "scan_bad_blocks",
            Self::Benchmark => "benchmark",
            Self::SpiTrain => "spi_train",
            Self::FirmwareUpdate => "firmware_update",
        }
    }

    pub const fn from_mutation(kind: MutationKind) -> Self {
        match kind {
            MutationKind::Write => Self::Write,
            MutationKind::Erase => Self::Erase,
            MutationKind::RawSpi | MutationKind::OtpProgram => Self::Write,
            MutationKind::SecurityRegisterWrite => Self::SecurityRegisterWrite,
            MutationKind::SecurityRegisterErase => Self::SecurityRegisterErase,
            MutationKind::CopyToSecondChip => Self::CopyToSecondChip,
        }
    }

    pub const fn from_operation_kind(kind: OperationKind) -> Self {
        match kind {
            OperationKind::Read => Self::Read,
            OperationKind::Write => Self::Write,
            OperationKind::Erase => Self::Erase,
            OperationKind::Verify => Self::Verify,
            OperationKind::BlankCheck => Self::BlankCheck,
            OperationKind::PatternCheck => Self::PatternCheck,
            OperationKind::Copy => Self::CopyToSecondChip,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OperationProgress {
    pub operation: OperationId,
    pub phase: Phase,
    pub done: u64,
    pub total: u64,
    pub message: Option<String>,
    pub elapsed_ms: u64,
    pub eta_ms: Option<u64>,
    pub rate_bytes_per_sec: Option<f64>,
    pub offset: Option<u64>,
    pub segment: Option<ByteRange>,
    pub chip_size: u64,
}

/// Structured result summary; operation notes from the core layer are carried
/// verbatim so the front end can render the full legacy report.
#[derive(Debug, Clone)]
pub struct OperationSummary {
    pub kind: OperationKind,
    pub target: ByteRange,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub bytes_erased: u64,
    pub skipped_units: u64,
    pub skipped_blank_pages: u64,
    pub skipped_blank_bytes: u64,
    pub bad_blocks: Vec<u64>,
    pub ecc_corrected_pages: u64,
    pub verified: bool,
    pub verify_crc32: Option<u32>,
    pub verify_result: Option<VerifyResult>,
    pub differential_mode: Option<DifferentialMode>,
    pub partial: bool,
    pub stats: BusStats,
    pub elapsed_ms: u64,
    pub backup_main_bytes: u64,
    pub backup_spare_bytes: u64,
    pub backup_blocks: usize,
    pub backup_captured: bool,
    pub notes: Vec<String>,
}

impl OperationSummary {
    pub fn from_report(report: &OperationReport) -> Self {
        let (backup_main_bytes, backup_spare_bytes, backup_blocks) = report
            .backup
            .as_ref()
            .map(|backup| {
                (
                    backup.main_bytes(),
                    backup.spare_bytes(),
                    backup.blocks.len(),
                )
            })
            .unwrap_or((0, 0, 0));
        Self {
            kind: report.kind,
            target: report.target,
            bytes_read: report.bytes_read,
            bytes_written: report.bytes_written,
            bytes_erased: report.bytes_erased,
            skipped_units: report.skipped_units,
            skipped_blank_pages: report.skipped_blank_pages,
            skipped_blank_bytes: report.skipped_blank_bytes,
            bad_blocks: report.bad_blocks.clone(),
            ecc_corrected_pages: report.ecc_corrected_pages,
            verified: report.verified,
            verify_crc32: report.verify_crc32,
            verify_result: report.verify_result,
            differential_mode: report.differential_mode,
            partial: report.partial,
            stats: report.stats,
            elapsed_ms: report.elapsed_ms,
            backup_main_bytes,
            backup_spare_bytes,
            backup_blocks,
            backup_captured: report.backup.is_some(),
            notes: report.notes.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct OperationResult {
    pub operation: OperationId,
    pub channel: u8,
    pub simulator: bool,
    pub ok: bool,
    pub summary: Option<OperationSummary>,
    pub error: Option<EngineError>,
    pub elapsed_ms: u64,
    pub has_backup: bool,
    pub rate_bytes_per_sec: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityRegisterTarget {
    pub index: usize,
    pub number: u8,
    pub address: u16,
    pub size: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityRegisterView {
    pub index: usize,
    pub number: u8,
    pub address: u16,
    pub data: Arc<[u8]>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanSummary {
    pub mode: PlanMode,
    pub target: ByteRange,
    pub affected_units: u64,
    pub unit_bytes: u64,
    pub backup_bytes: u64,
    pub program_bytes_estimate: u64,
    pub verify_bytes_estimate: u64,
    pub preserve_outside: bool,
    pub notes: Vec<String>,
}

impl From<&PlanPreview> for PlanSummary {
    fn from(preview: &PlanPreview) -> Self {
        Self {
            mode: preview.mode,
            target: preview.target,
            affected_units: preview.affected_units,
            unit_bytes: preview.unit_bytes,
            backup_bytes: preview.backup_bytes,
            program_bytes_estimate: preview.program_bytes_estimate,
            verify_bytes_estimate: preview.verify_bytes_estimate,
            preserve_outside: preview.preserve_outside,
            notes: preview.notes.clone(),
        }
    }
}

/// Structured confirmation details for a write or erase preparation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferDiffSummary {
    pub range: ByteRange,
    pub changed_bytes: u64,
    pub changed_ranges: Vec<ByteRange>,
    pub differential_mode: Option<DifferentialMode>,
    pub skip_blank: bool,
    /// Number of non-0xFF bytes in the write buffer over the target range for
    /// skip-blank writes.
    pub non_ff_bytes: Option<u64>,
    /// Erase-unit segment count for realtime differential previews.
    pub segment_count: Option<u64>,
}

/// Everything the confirmation dialog needs, produced by `Prepare`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedOperation {
    pub token: OperationToken,
    pub mutation: MutationKind,
    pub request: MutationRequest,
    pub simulator: bool,
    pub device: DeviceIdentity,
    pub policy: DevicePolicy,
    pub channel: ChannelBinding,
    pub chip: ChipRow,
    pub chip_fingerprint: ChipFingerprint,
    pub detected: DetectedIdentity,
    pub source_chip: Option<ChipRow>,
    pub range: Option<ByteRange>,
    pub settings: OperationSettings,
    pub buffer_revision: Option<u64>,
    pub plan: Option<PlanSummary>,
    pub buffer_diff: Option<BufferDiffSummary>,
    pub security_register: Option<SecurityRegisterTarget>,
}

/// Structured confirmation data produced by `Command::PreviewPlan` without
/// issuing a token or re-detecting hardware. Front ends localize the lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPreviewEvent {
    pub kind: MutationKind,
    pub request: MutationRequest,
    pub plan: Option<PlanSummary>,
    pub buffer_diff: Option<BufferDiffSummary>,
    pub range: Option<ByteRange>,
    pub preserve_outside: bool,
    pub verify: bool,
    pub differential: bool,
    pub skip_blank: bool,
}

/// Fresh detection identity re-exported for prepared-operation consumers.
pub use crate::types::DetectedIdentity;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpiTrainingAttemptSummary {
    pub speed: SpiSpeed,
    pub read_boost: bool,
    pub passed: bool,
    pub matched_reads: u32,
    pub total_reads: u32,
    pub technical_error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Event {
    /// Structured log line; front ends localize by `message_id` + `params`.
    Log(LogEntry),
    /// Operation or command error. Also accompanied by an error-level log entry.
    Error(EngineError),
    /// Response to `Command::GetState`.
    State(Box<EngineState>),
    DevicesListed {
        backend: DriverBackend,
        devices: Vec<DeviceInfo>,
    },
    Connected {
        session: Box<DeviceSessionInfo>,
        chip: Option<ChipRow>,
        buffer: Option<BufferStateInfo>,
    },
    Disconnected {
        reason: DisconnectReason,
    },
    SpiSpeedApplied {
        speed: SpiSpeed,
        ok: bool,
    },
    SpiChannelApplied {
        binding: ChannelBinding,
        ok: bool,
    },
    SpiVccApplied {
        vcc: Option<SpiVcc>,
        ok: bool,
    },
    SpiWriteBoostApplied {
        enabled: bool,
        ok: bool,
    },
    SpiReadBoostApplied {
        enabled: bool,
        ok: bool,
    },
    SpiTrainingFinished {
        speed: SpiSpeed,
        read_boost: bool,
        reference_offset: u64,
        reference_len: u64,
        reference_crc32: u32,
        attempts: Vec<SpiTrainingAttemptSummary>,
    },
    ChipSearchResults {
        query: String,
        family: Option<ChipFamily>,
        total: usize,
        items: Vec<ChipRow>,
    },
    ChipSelected {
        channel: u8,
        chip: ChipRow,
        source: ChipSelectionSource,
    },
    ChipSelectionCleared {
        channel: u8,
    },
    Detection {
        channel: u8,
        summary: DetectionSummary,
    },
    I2cProbe {
        addresses: Vec<u8>,
    },
    /// Result of `Command::PreviewPlan` (read-only, no token issued).
    PlanPreview(PlanPreviewEvent),
    /// Result of flashing an XTW-5 firmware package.
    FirmwareUpdated {
        ok: bool,
        firmware: Option<String>,
        path: PathBuf,
        error: Option<EngineError>,
        elapsed_ms: u64,
        reconnected: bool,
    },
    OperationStarted {
        operation: OperationId,
        channel: u8,
    },
    Progress(OperationProgress),
    OperationFinished(OperationResult),
    BufferReset {
        channel: u8,
        reason: BufferResetReason,
        snapshot: BufferSnapshot,
    },
    BufferUpdated {
        update: BufferUpdate,
    },
    BufferSnapshot {
        snapshot: BufferSnapshot,
    },
    SecurityRegisterRead {
        data: SecurityRegisterView,
    },
    SecurityRegisterWritten {
        data: SecurityRegisterView,
    },
    SecurityRegisterErased {
        data: SecurityRegisterView,
    },
    SfdpRead {
        sfdp: Sfdp,
        applied: bool,
        apply_error: Option<String>,
        refined_chip: Option<ChipRow>,
    },
    BadBlocks {
        blocks: Vec<u64>,
    },
    /// A mutation passed all preconditions and a single-use token was issued.
    Prepared(Box<PreparedOperation>),
    TokenConsumed {
        token: OperationToken,
    },
    TokensInvalidated {
        tokens: Vec<OperationToken>,
        reason: TokenInvalidationReason,
    },
    IndeterminateChanged {
        state: Option<IndeterminateState>,
    },
}

impl Event {
    pub fn as_log(&self) -> Option<&LogEntry> {
        match self {
            Self::Log(entry) => Some(entry),
            _ => None,
        }
    }

    pub fn as_error(&self) -> Option<&EngineError> {
        match self {
            Self::Error(error) => Some(error),
            _ => None,
        }
    }
}

/// Re-exported for event consumers matching channel labels without touching
/// localized strings.
pub use omniprog_core::bus::SpiChannelSetting as ChannelSetting;
