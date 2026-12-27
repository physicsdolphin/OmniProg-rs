// SPDX-License-Identifier: GPL-3.0-or-later
//! Semantic, locale-independent message identifiers and parameters.
//!
//! The engine never produces user-facing sentences. Every log entry and error
//! carries a stable [`MessageId`] plus structured [`Params`]; the front end
//! maps the id to localized text and formats the parameters.

use omniprog_core::bus::SpiChannelSetting;
use omniprog_core::error::ErrorCode;
use omniprog_core::range::ByteRange;
use std::fmt;

/// Stable message identifiers. The string form returned by [`MessageId::as_str`]
/// is part of the public engine contract: translation catalogues and tests key
/// on it, so existing values must not be renamed or reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageId {
    // Session and device enumeration.
    DatabaseLoaded,
    DatabaseLoadFailed,
    DevicesListed,
    DeviceListFailed,
    MockConnected,
    MockChipReady,
    MockChipNotCreated,
    MockNoChip,
    MockSessionFailed,
    HardwareConnected,
    ConnectionFailed,
    DeviceDisconnected,
    DeviceUnplugged,
    ProgrammerOffline,
    DeviceSessionInvalidated,

    // Device configuration.
    SpiSpeedChanged,
    SpiSpeedChangeFailed,
    SpiChannelChanged,
    SpiChannelChipLoaded,
    SpiChannelNoChip,
    SpiChannelPresenceHint,
    SpiChannelBoostDisabled,
    SpiChannelChangeFailed,
    SpiVccChanged,
    SpiVccChangeFailed,
    SpiWriteBoostChanged,
    SpiWriteBoostChangeFailed,
    SpiReadBoostChanged,
    SpiReadBoostChangeFailed,
    SpiTrainingFinished,
    SpiTrainingFailed,
    SpiTrainingLog,
    FirmwareUpdated,
    FirmwareUpdateFailed,

    // Chip search, selection and detection.
    ChipsFound,
    ChipSelected,
    ChipSelectionCleared,
    ChipSelectionFailed,
    ChipDetected,
    ChipDetectionStarted,
    ChipDetectionNote,
    ChipDetectionUniqueMatch,
    ChipDetectionMultipleCandidates,
    ChipDetectionNoMatch,
    ChipDetectionFailed,
    I2cDevicesFound,
    I2cNoDevicesFound,
    I2cProbeFailed,

    // Buffers and files.
    BufferCreated,
    BufferCleared,
    BufferEdited,
    BufferPasted,
    BufferInserted,
    BufferFilled,
    BufferEditFailed,
    BufferCopiedToWrite,
    BufferUnavailable,
    BufferRangeRead,
    BufferRangeFailed,
    FileLoaded,
    FileLoadFailed,
    FileSaved,
    FileSaveFailed,
    ReadBufferInvalidated,

    // Read-only operations.
    OperationStarted,
    OperationFinished,
    OperationFailed,
    ReadCompleted,
    ReadFailed,
    ReadBufferUpdated,
    SlowVerifyPassed,
    SlowVerifyFailed,
    SelectionReadAllFf,
    OperationNote,
    PostVerifyCrc,
    PostVerifySegmented,
    CopyAlreadyEqual,
    WriteRealtimeDiffDone,
    WriteFullDiffDone,
    WriteSkipBlankDone,
    WriteReadBufferStale,
    EraseDoneHint,
    VerifyPassed,
    VerifySkipped,
    VerifyFailed,
    ChipIdPassed,
    ChipIdSkipped,
    ChipIdFailed,
    BlankCheckPassed,
    BlankCheckFailed,
    PatternCheckPassed,
    PatternCheckFailed,
    SecurityRegisterRead,
    SecurityRegisterReadFailed,
    SecurityRegisterWritten,
    SecurityRegisterWriteFailed,
    SecurityRegisterErased,
    SecurityRegisterEraseFailed,
    SfdpRead,
    SfdpFailed,
    BadBlocksScanned,
    BadBlocksFailed,
    BenchmarkCompleted,
    BenchmarkFailed,
    BackupSaved,
    BackupSaveFailed,
    OperationCancelled,
    OperationTimedOut,

    // Prepared-operation safety gate.
    MutationPrepared,
    MutationCompleted,
    MutationFailed,
    MutationBlockedReadOnly,
    MutationBlockedIndeterminate,
    MutationBlockedNoSession,
    MutationBlockedNoChip,
    MutationBlockedChannelAuto,
    MutationBlockedUnsupportedChannel,
    MutationBlockedChipMismatch,
    MutationBlockedChipNotWritable,
    MutationBlockedChipIdentityUnverifiable,
    MutationBlockedTokenInvalid,
    MutationBlockedSessionChanged,
    MutationBlockedDeviceChanged,
    MutationBlockedChannelChanged,
    MutationBlockedChipChanged,
    MutationBlockedGeometryChanged,
    MutationBlockedSettingsChanged,
    MutationBlockedBufferChanged,
    MutationBlockedRangeInvalid,
    MutationBlockedUnsupported,
    MutationBlockedCopySource,
    MutationBlockedCopyDestination,
    MutationBlockedCopyGeometry,
    MutationBlockedCopySizeMismatch,
    TokenIssued,
    TokenConsumed,
    TokenInvalidated,
    IndeterminateStateEntered,
    IndeterminateStateCleared,
    ChipRedetected,
    ReadOnlyUnvalidatedFirmware,

    // Generic command rejection.
    UnsupportedOperation,
    NotImplemented,
    AlreadyRunning,
    NotConnected,
    NotFound,

    // Mutation completions/failures.
    WriteCompleted,
    WriteFailed,
    EraseCompleted,
    EraseFailed,
    CopyStartedLog,
    CopyCompleted,
    CopyFailed,
}

impl MessageId {
    /// Every message id, for catalogue completeness checks.
    pub const ALL: &'static [MessageId] = &[
        MessageId::DatabaseLoaded,
        MessageId::DatabaseLoadFailed,
        MessageId::DevicesListed,
        MessageId::DeviceListFailed,
        MessageId::MockConnected,
        MessageId::MockChipReady,
        MessageId::MockChipNotCreated,
        MessageId::MockNoChip,
        MessageId::MockSessionFailed,
        MessageId::HardwareConnected,
        MessageId::ConnectionFailed,
        MessageId::DeviceDisconnected,
        MessageId::DeviceUnplugged,
        MessageId::ProgrammerOffline,
        MessageId::DeviceSessionInvalidated,
        MessageId::SpiSpeedChanged,
        MessageId::SpiSpeedChangeFailed,
        MessageId::SpiChannelChanged,
        MessageId::SpiChannelChipLoaded,
        MessageId::SpiChannelNoChip,
        MessageId::SpiChannelPresenceHint,
        MessageId::SpiChannelBoostDisabled,
        MessageId::SpiChannelChangeFailed,
        MessageId::SpiVccChanged,
        MessageId::SpiVccChangeFailed,
        MessageId::SpiWriteBoostChanged,
        MessageId::SpiWriteBoostChangeFailed,
        MessageId::SpiReadBoostChanged,
        MessageId::SpiReadBoostChangeFailed,
        MessageId::SpiTrainingFinished,
        MessageId::SpiTrainingFailed,
        MessageId::SpiTrainingLog,
        MessageId::FirmwareUpdated,
        MessageId::FirmwareUpdateFailed,
        MessageId::ChipsFound,
        MessageId::ChipSelected,
        MessageId::ChipSelectionCleared,
        MessageId::ChipSelectionFailed,
        MessageId::ChipDetected,
        MessageId::ChipDetectionStarted,
        MessageId::ChipDetectionNote,
        MessageId::ChipDetectionUniqueMatch,
        MessageId::ChipDetectionMultipleCandidates,
        MessageId::ChipDetectionNoMatch,
        MessageId::ChipDetectionFailed,
        MessageId::I2cDevicesFound,
        MessageId::I2cNoDevicesFound,
        MessageId::I2cProbeFailed,
        MessageId::BufferCreated,
        MessageId::BufferCleared,
        MessageId::BufferEdited,
        MessageId::BufferPasted,
        MessageId::BufferInserted,
        MessageId::BufferFilled,
        MessageId::BufferEditFailed,
        MessageId::BufferCopiedToWrite,
        MessageId::BufferUnavailable,
        MessageId::BufferRangeRead,
        MessageId::BufferRangeFailed,
        MessageId::FileLoaded,
        MessageId::FileLoadFailed,
        MessageId::FileSaved,
        MessageId::FileSaveFailed,
        MessageId::ReadBufferInvalidated,
        MessageId::OperationStarted,
        MessageId::OperationFinished,
        MessageId::OperationFailed,
        MessageId::ReadCompleted,
        MessageId::ReadFailed,
        MessageId::ReadBufferUpdated,
        MessageId::SlowVerifyPassed,
        MessageId::SlowVerifyFailed,
        MessageId::SelectionReadAllFf,
        MessageId::OperationNote,
        MessageId::PostVerifyCrc,
        MessageId::PostVerifySegmented,
        MessageId::CopyAlreadyEqual,
        MessageId::WriteRealtimeDiffDone,
        MessageId::WriteFullDiffDone,
        MessageId::WriteSkipBlankDone,
        MessageId::WriteReadBufferStale,
        MessageId::EraseDoneHint,
        MessageId::VerifyPassed,
        MessageId::VerifySkipped,
        MessageId::VerifyFailed,
        MessageId::ChipIdPassed,
        MessageId::ChipIdSkipped,
        MessageId::ChipIdFailed,
        MessageId::BlankCheckPassed,
        MessageId::BlankCheckFailed,
        MessageId::PatternCheckPassed,
        MessageId::PatternCheckFailed,
        MessageId::SecurityRegisterRead,
        MessageId::SecurityRegisterReadFailed,
        MessageId::SecurityRegisterWritten,
        MessageId::SecurityRegisterWriteFailed,
        MessageId::SecurityRegisterErased,
        MessageId::SecurityRegisterEraseFailed,
        MessageId::SfdpRead,
        MessageId::SfdpFailed,
        MessageId::BadBlocksScanned,
        MessageId::BadBlocksFailed,
        MessageId::BenchmarkCompleted,
        MessageId::BenchmarkFailed,
        MessageId::BackupSaved,
        MessageId::BackupSaveFailed,
        MessageId::OperationCancelled,
        MessageId::OperationTimedOut,
        MessageId::MutationPrepared,
        MessageId::MutationCompleted,
        MessageId::MutationFailed,
        MessageId::MutationBlockedReadOnly,
        MessageId::MutationBlockedIndeterminate,
        MessageId::MutationBlockedNoSession,
        MessageId::MutationBlockedNoChip,
        MessageId::MutationBlockedChannelAuto,
        MessageId::MutationBlockedUnsupportedChannel,
        MessageId::MutationBlockedChipMismatch,
        MessageId::MutationBlockedChipNotWritable,
        MessageId::MutationBlockedChipIdentityUnverifiable,
        MessageId::MutationBlockedTokenInvalid,
        MessageId::MutationBlockedSessionChanged,
        MessageId::MutationBlockedDeviceChanged,
        MessageId::MutationBlockedChannelChanged,
        MessageId::MutationBlockedChipChanged,
        MessageId::MutationBlockedGeometryChanged,
        MessageId::MutationBlockedSettingsChanged,
        MessageId::MutationBlockedBufferChanged,
        MessageId::MutationBlockedRangeInvalid,
        MessageId::MutationBlockedUnsupported,
        MessageId::MutationBlockedCopySource,
        MessageId::MutationBlockedCopyDestination,
        MessageId::MutationBlockedCopyGeometry,
        MessageId::MutationBlockedCopySizeMismatch,
        MessageId::TokenIssued,
        MessageId::TokenConsumed,
        MessageId::TokenInvalidated,
        MessageId::IndeterminateStateEntered,
        MessageId::IndeterminateStateCleared,
        MessageId::ChipRedetected,
        MessageId::ReadOnlyUnvalidatedFirmware,
        MessageId::UnsupportedOperation,
        MessageId::NotImplemented,
        MessageId::AlreadyRunning,
        MessageId::NotConnected,
        MessageId::NotFound,
        MessageId::WriteCompleted,
        MessageId::WriteFailed,
        MessageId::EraseCompleted,
        MessageId::EraseFailed,
        MessageId::CopyStartedLog,
        MessageId::CopyCompleted,
        MessageId::CopyFailed,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DatabaseLoaded => "omniprog.session.database_loaded",
            Self::DatabaseLoadFailed => "omniprog.session.database_load_failed",
            Self::DevicesListed => "omniprog.session.devices_listed",
            Self::DeviceListFailed => "omniprog.session.device_list_failed",
            Self::MockConnected => "omniprog.session.mock_connected",
            Self::MockChipReady => "omniprog.session.mock_chip_ready",
            Self::MockChipNotCreated => "omniprog.session.mock_chip_not_created",
            Self::MockNoChip => "omniprog.session.mock_no_chip",
            Self::MockSessionFailed => "omniprog.session.mock_session_failed",
            Self::HardwareConnected => "omniprog.session.hardware_connected",
            Self::ConnectionFailed => "omniprog.session.connection_failed",
            Self::DeviceDisconnected => "omniprog.session.device_disconnected",
            Self::DeviceUnplugged => "omniprog.session.device_unplugged",
            Self::ProgrammerOffline => "omniprog.session.programmer_offline",
            Self::DeviceSessionInvalidated => "omniprog.session.invalidated",
            Self::SpiSpeedChanged => "omniprog.device.spi_speed_changed",
            Self::SpiSpeedChangeFailed => "omniprog.device.spi_speed_change_failed",
            Self::SpiChannelChanged => "omniprog.device.spi_channel_changed",
            Self::SpiChannelChipLoaded => "omniprog.device.spi_channel_chip_loaded",
            Self::SpiChannelNoChip => "omniprog.device.spi_channel_no_chip",
            Self::SpiChannelPresenceHint => "omniprog.device.spi_channel_presence_hint",
            Self::SpiChannelBoostDisabled => "omniprog.device.spi_channel_boost_disabled",
            Self::SpiChannelChangeFailed => "omniprog.device.spi_channel_change_failed",
            Self::SpiVccChanged => "omniprog.device.spi_vcc_changed",
            Self::SpiVccChangeFailed => "omniprog.device.spi_vcc_change_failed",
            Self::SpiWriteBoostChanged => "omniprog.device.spi_write_boost_changed",
            Self::SpiWriteBoostChangeFailed => "omniprog.device.spi_write_boost_change_failed",
            Self::SpiReadBoostChanged => "omniprog.device.spi_read_boost_changed",
            Self::SpiReadBoostChangeFailed => "omniprog.device.spi_read_boost_change_failed",
            Self::SpiTrainingFinished => "omniprog.device.spi_training_finished",
            Self::SpiTrainingFailed => "omniprog.device.spi_training_failed",
            Self::SpiTrainingLog => "omniprog.device.spi_training_log",
            Self::FirmwareUpdated => "omniprog.device.firmware_updated",
            Self::FirmwareUpdateFailed => "omniprog.device.firmware_update_failed",
            Self::ChipsFound => "omniprog.chip.search_results",
            Self::ChipSelected => "omniprog.chip.selected",
            Self::ChipSelectionCleared => "omniprog.chip.selection_cleared",
            Self::ChipSelectionFailed => "omniprog.chip.selection_failed",
            Self::ChipDetected => "omniprog.chip.detected",
            Self::ChipDetectionStarted => "omniprog.chip.detection_started",
            Self::ChipDetectionNote => "omniprog.chip.detection_note",
            Self::ChipDetectionUniqueMatch => "omniprog.chip.detection_unique_match",
            Self::ChipDetectionMultipleCandidates => "omniprog.chip.detection_multiple_candidates",
            Self::ChipDetectionNoMatch => "omniprog.chip.detection_no_match",
            Self::ChipDetectionFailed => "omniprog.chip.detection_failed",
            Self::I2cDevicesFound => "omniprog.probe.i2c_devices_found",
            Self::I2cNoDevicesFound => "omniprog.probe.i2c_no_devices",
            Self::I2cProbeFailed => "omniprog.probe.i2c_failed",
            Self::BufferCreated => "omniprog.buffer.created",
            Self::BufferCleared => "omniprog.buffer.cleared",
            Self::BufferEdited => "omniprog.buffer.edited",
            Self::BufferPasted => "omniprog.buffer.pasted",
            Self::BufferInserted => "omniprog.buffer.inserted",
            Self::BufferFilled => "omniprog.buffer.filled",
            Self::BufferEditFailed => "omniprog.buffer.edit_failed",
            Self::BufferCopiedToWrite => "omniprog.buffer.copied_read_to_write",
            Self::BufferUnavailable => "omniprog.buffer.unavailable",
            Self::BufferRangeRead => "omniprog.buffer.range_read",
            Self::BufferRangeFailed => "omniprog.buffer.range_failed",
            Self::FileLoaded => "omniprog.file.loaded",
            Self::FileLoadFailed => "omniprog.file.load_failed",
            Self::FileSaved => "omniprog.file.saved",
            Self::FileSaveFailed => "omniprog.file.save_failed",
            Self::ReadBufferInvalidated => "omniprog.buffer.read_invalidated",
            Self::OperationStarted => "omniprog.operation.started",
            Self::OperationFinished => "omniprog.operation.finished",
            Self::OperationFailed => "omniprog.operation.failed",
            Self::ReadCompleted => "omniprog.operation.read_completed",
            Self::ReadFailed => "omniprog.operation.read_failed",
            Self::ReadBufferUpdated => "omniprog.operation.read_buffer_updated",
            Self::SlowVerifyPassed => "omniprog.operation.slow_verify_passed",
            Self::SlowVerifyFailed => "omniprog.operation.slow_verify_failed",
            Self::SelectionReadAllFf => "omniprog.operation.selection_read_all_ff",
            Self::OperationNote => "omniprog.operation.note",
            Self::PostVerifyCrc => "omniprog.operation.post_verify_crc",
            Self::PostVerifySegmented => "omniprog.operation.post_verify_segmented",
            Self::CopyAlreadyEqual => "omniprog.operation.copy_already_equal",
            Self::WriteRealtimeDiffDone => "omniprog.operation.write_realtime_diff_done",
            Self::WriteFullDiffDone => "omniprog.operation.write_full_diff_done",
            Self::WriteSkipBlankDone => "omniprog.operation.write_skip_blank_done",
            Self::WriteReadBufferStale => "omniprog.operation.write_read_buffer_stale",
            Self::EraseDoneHint => "omniprog.operation.erase_done_hint",
            Self::VerifyPassed => "omniprog.operation.verify_passed",
            Self::VerifySkipped => "omniprog.operation.verify_skipped",
            Self::VerifyFailed => "omniprog.operation.verify_failed",
            Self::ChipIdPassed => "omniprog.operation.chip_id_passed",
            Self::ChipIdSkipped => "omniprog.operation.chip_id_skipped",
            Self::ChipIdFailed => "omniprog.operation.chip_id_failed",
            Self::BlankCheckPassed => "omniprog.operation.blank_check_passed",
            Self::BlankCheckFailed => "omniprog.operation.blank_check_failed",
            Self::PatternCheckPassed => "omniprog.operation.pattern_check_passed",
            Self::PatternCheckFailed => "omniprog.operation.pattern_check_failed",
            Self::SecurityRegisterRead => "omniprog.security_register.read_completed",
            Self::SecurityRegisterReadFailed => "omniprog.security_register.read_failed",
            Self::SecurityRegisterWritten => "omniprog.security_register.write_completed",
            Self::SecurityRegisterWriteFailed => "omniprog.security_register.write_failed",
            Self::SecurityRegisterErased => "omniprog.security_register.erase_completed",
            Self::SecurityRegisterEraseFailed => "omniprog.security_register.erase_failed",
            Self::SfdpRead => "omniprog.operation.sfdp_read",
            Self::SfdpFailed => "omniprog.operation.sfdp_failed",
            Self::BadBlocksScanned => "omniprog.operation.bad_blocks_scanned",
            Self::BadBlocksFailed => "omniprog.operation.bad_blocks_failed",
            Self::BenchmarkCompleted => "omniprog.operation.benchmark_completed",
            Self::BenchmarkFailed => "omniprog.operation.benchmark_failed",
            Self::BackupSaved => "omniprog.operation.backup_saved",
            Self::BackupSaveFailed => "omniprog.operation.backup_save_failed",
            Self::OperationCancelled => "omniprog.operation.cancelled",
            Self::OperationTimedOut => "omniprog.operation.timed_out",
            Self::MutationPrepared => "omniprog.safety.mutation_prepared",
            Self::MutationCompleted => "omniprog.safety.mutation_completed",
            Self::MutationFailed => "omniprog.safety.mutation_failed",
            Self::MutationBlockedReadOnly => "omniprog.safety.blocked_read_only",
            Self::MutationBlockedIndeterminate => "omniprog.safety.blocked_indeterminate",
            Self::MutationBlockedNoSession => "omniprog.safety.blocked_no_session",
            Self::MutationBlockedNoChip => "omniprog.safety.blocked_no_chip",
            Self::MutationBlockedChannelAuto => "omniprog.safety.blocked_channel_auto",
            Self::MutationBlockedUnsupportedChannel => {
                "omniprog.safety.blocked_unsupported_channel"
            }
            Self::MutationBlockedChipMismatch => "omniprog.safety.blocked_chip_mismatch",
            Self::MutationBlockedChipNotWritable => "omniprog.safety.blocked_chip_not_writable",
            Self::MutationBlockedChipIdentityUnverifiable => {
                "omniprog.safety.blocked_chip_identity_unverifiable"
            }
            Self::MutationBlockedTokenInvalid => "omniprog.safety.blocked_token_invalid",
            Self::MutationBlockedSessionChanged => "omniprog.safety.blocked_session_changed",
            Self::MutationBlockedDeviceChanged => "omniprog.safety.blocked_device_changed",
            Self::MutationBlockedChannelChanged => "omniprog.safety.blocked_channel_changed",
            Self::MutationBlockedChipChanged => "omniprog.safety.blocked_chip_changed",
            Self::MutationBlockedGeometryChanged => "omniprog.safety.blocked_geometry_changed",
            Self::MutationBlockedSettingsChanged => "omniprog.safety.blocked_settings_changed",
            Self::MutationBlockedBufferChanged => "omniprog.safety.blocked_buffer_changed",
            Self::MutationBlockedRangeInvalid => "omniprog.safety.blocked_range_invalid",
            Self::MutationBlockedUnsupported => "omniprog.safety.blocked_unsupported",
            Self::MutationBlockedCopySource => "omniprog.safety.blocked_copy_source",
            Self::MutationBlockedCopyDestination => "omniprog.safety.blocked_copy_destination",
            Self::MutationBlockedCopyGeometry => "omniprog.safety.blocked_copy_geometry",
            Self::MutationBlockedCopySizeMismatch => "omniprog.safety.blocked_copy_size_mismatch",
            Self::TokenIssued => "omniprog.safety.token_issued",
            Self::TokenConsumed => "omniprog.safety.token_consumed",
            Self::TokenInvalidated => "omniprog.safety.token_invalidated",
            Self::IndeterminateStateEntered => "omniprog.safety.indeterminate_entered",
            Self::IndeterminateStateCleared => "omniprog.safety.indeterminate_cleared",
            Self::ChipRedetected => "omniprog.safety.chip_redetected",
            Self::ReadOnlyUnvalidatedFirmware => "omniprog.policy.read_only_unvalidated_firmware",
            Self::UnsupportedOperation => "omniprog.command.unsupported",
            Self::NotImplemented => "omniprog.command.not_implemented",
            Self::AlreadyRunning => "omniprog.command.already_running",
            Self::NotConnected => "omniprog.command.not_connected",
            Self::NotFound => "omniprog.command.not_found",
            Self::WriteCompleted => "omniprog.operation.write_completed",
            Self::WriteFailed => "omniprog.operation.write_failed",
            Self::EraseCompleted => "omniprog.operation.erase_completed",
            Self::EraseFailed => "omniprog.operation.erase_failed",
            Self::CopyStartedLog => "omniprog.operation.copy_started",
            Self::CopyCompleted => "omniprog.operation.copy_completed",
            Self::CopyFailed => "omniprog.operation.copy_failed",
        }
    }
}

impl fmt::Display for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A structured parameter attached to a [`MessageId`]. Values are factual data
/// (numbers, identifiers, names, ranges) or compact technical detail; they are
/// never localized prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamValue {
    Text(String),
    UInt(u64),
    Int(i64),
    Bool(bool),
    Bytes(Vec<u8>),
    Range(ByteRange),
    TextList(Vec<String>),
    UintList(Vec<u64>),
    RangeList(Vec<ByteRange>),
    Channel(SpiChannelSetting),
    ErrorCode(ErrorCode),
    MessageId(MessageId),
}

impl ParamValue {
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::UInt(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_range(&self) -> Option<ByteRange> {
        match self {
            Self::Range(value) => Some(*value),
            _ => None,
        }
    }
}

/// Ordered key/value parameters. Keys are stable snake_case identifiers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Params {
    entries: Vec<(&'static str, ParamValue)>,
}

impl Params {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, key: &'static str, value: ParamValue) -> Self {
        self.entries.push((key, value));
        self
    }

    pub fn with_text(self, key: &'static str, value: impl Into<String>) -> Self {
        self.with(key, ParamValue::Text(value.into()))
    }

    pub fn with_u64(self, key: &'static str, value: u64) -> Self {
        self.with(key, ParamValue::UInt(value))
    }

    pub fn with_i64(self, key: &'static str, value: i64) -> Self {
        self.with(key, ParamValue::Int(value))
    }

    pub fn with_bool(self, key: &'static str, value: bool) -> Self {
        self.with(key, ParamValue::Bool(value))
    }

    pub fn with_bytes(self, key: &'static str, value: impl Into<Vec<u8>>) -> Self {
        self.with(key, ParamValue::Bytes(value.into()))
    }

    pub fn with_range(self, key: &'static str, value: ByteRange) -> Self {
        self.with(key, ParamValue::Range(value))
    }

    pub fn with_text_list(self, key: &'static str, value: Vec<String>) -> Self {
        self.with(key, ParamValue::TextList(value))
    }

    pub fn with_uint_list(self, key: &'static str, value: Vec<u64>) -> Self {
        self.with(key, ParamValue::UintList(value))
    }

    pub fn with_range_list(self, key: &'static str, value: Vec<ByteRange>) -> Self {
        self.with(key, ParamValue::RangeList(value))
    }

    pub fn with_channel(self, key: &'static str, value: SpiChannelSetting) -> Self {
        self.with(key, ParamValue::Channel(value))
    }

    pub fn with_error_code(self, key: &'static str, value: ErrorCode) -> Self {
        self.with(key, ParamValue::ErrorCode(value))
    }

    pub fn with_message_id(self, key: &'static str, value: MessageId) -> Self {
        self.with(key, ParamValue::MessageId(value))
    }

    pub fn get(&self, key: &str) -> Option<&ParamValue> {
        self.entries
            .iter()
            .find_map(|(candidate, value)| (*candidate == key).then_some(value))
    }

    /// Append all parameters from `other`, preserving this map's existing keys
    /// first.
    pub fn merge(mut self, other: Params) -> Self {
        self.entries.extend(other.entries);
        self
    }

    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &ParamValue)> {
        self.entries.iter().map(|(key, value)| (*key, value))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warning,
    Error,
}

/// One structured, localizable log record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub level: LogLevel,
    pub message_id: MessageId,
    pub params: Params,
    /// Raw OS/USB/protocol detail for expandable technical logs.
    pub technical_detail: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn message_ids_are_stable_unique_and_identifier_only() {
        assert_eq!(
            MessageId::MockConnected.as_str(),
            "omniprog.session.mock_connected"
        );
        assert_eq!(
            MessageId::MutationBlockedReadOnly.as_str(),
            "omniprog.safety.blocked_read_only"
        );
        assert_eq!(MessageId::ChipSelected.as_str(), "omniprog.chip.selected");
        let mut seen = HashSet::new();
        for id in MessageId::ALL {
            let text = id.as_str();
            assert!(
                text.starts_with("omniprog."),
                "{} should use the omniprog namespace",
                text
            );
            assert!(
                text.chars().all(|c| c.is_ascii_lowercase()
                    || c.is_ascii_digit()
                    || matches!(c, '.' | '_')),
                "{} must be a plain stable identifier",
                text
            );
            assert!(seen.insert(text), "duplicate message id {text}");
        }
        assert_eq!(seen.len(), MessageId::ALL.len());
    }

    #[test]
    fn params_keep_insertion_order_and_typed_access() {
        let range = ByteRange::new(4, 8);
        let params = Params::new()
            .with_text("chip", "W25Q64JV")
            .with_u64("offset", 4)
            .with_range("range", range)
            .with_bool("verify", true);
        let keys: Vec<&str> = params.iter().map(|(key, _)| key).collect();
        assert_eq!(keys, vec!["chip", "offset", "range", "verify"]);
        assert_eq!(
            params.get("chip").and_then(ParamValue::as_text),
            Some("W25Q64JV")
        );
        assert_eq!(params.get("offset").and_then(ParamValue::as_u64), Some(4));
        assert_eq!(
            params.get("range").and_then(ParamValue::as_range),
            Some(range)
        );
        assert_eq!(
            params.get("verify").and_then(ParamValue::as_bool),
            Some(true)
        );
    }
}
