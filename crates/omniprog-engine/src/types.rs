// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared semantic data types exchanged between the engine and front ends.
//!
//! These types carry factual data only (names, ids, geometry, flags, ranges);
//! localized prose is owned by the front end.

use crate::buffer::{BufferLayoutInfo, BufferUpdate};
use crate::message::{MessageId, Params};
use crate::policy::{CapabilityFlags, DeviceIdentity, DevicePolicy};
use omniprog_core::bus::{MemoryPattern, SpiChannelSetting, SpiSpeed, SpiVcc};
use omniprog_core::model::{ChipFamily, ChipGeometry, ChipSpec, Voltage};
use omniprog_core::operation::OperationKind;
use omniprog_core::range::ByteRange;
use omniprog_core::security::{SecurityRegisterSpec, security_register_profile};

/// Structured chip description suitable for a list row and detail pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChipRow {
    pub id: usize,
    pub family: ChipFamily,
    pub manufacturer: String,
    pub name: String,
    pub aliases: Vec<String>,
    pub size_bytes: u64,
    pub voltage: Voltage,
    pub jedec_id: Option<[u8; 3]>,
    pub supported: bool,
    pub writable: bool,
    pub geometry: ChipGeometry,
    /// Factual source labels (for example `IMSProg.Dat`).
    pub source_labels: Vec<String>,
    /// Raw metadata lines from imported databases.
    pub source_details: Vec<String>,
    pub security_registers: Vec<SecurityRegisterSpec>,
    pub security_erase_supported: bool,
}

impl ChipRow {
    pub fn from_chip(chip: &ChipSpec) -> Self {
        let profile = security_register_profile(chip);
        let security_erase_supported = profile
            .as_ref()
            .is_some_and(|profile| profile.opcodes.erase != 0);
        let security_registers = profile.map(|profile| profile.registers).unwrap_or_default();
        Self {
            id: chip.id,
            family: chip.family,
            manufacturer: chip.manufacturer.clone(),
            name: chip.name.clone(),
            aliases: chip.aliases().into_iter().map(str::to_string).collect(),
            size_bytes: chip.size_bytes,
            voltage: chip.voltage,
            jedec_id: chip.jedec_id,
            supported: chip.is_supported(),
            writable: chip.writable,
            geometry: chip.geometry.clone(),
            source_labels: source_labels(&chip.source),
            source_details: chip.metadata.clone(),
            security_registers,
            security_erase_supported,
        }
    }

    pub fn display_name(&self) -> String {
        format!("{} {}", self.manufacturer, self.name)
    }
}

fn source_labels(source: &str) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    for part in source.split(" + ").map(str::trim) {
        if part.is_empty() {
            continue;
        }
        let label = match part {
            "bundled IMSProg.Dat" | "IMSProg.Dat" => "IMSProg.Dat",
            other => other,
        };
        if !labels.iter().any(|existing| existing == label) {
            labels.push(label.to_string());
        }
    }
    labels
}

/// Identity/geometry fingerprint of the selected chip used in operation tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChipFingerprint {
    pub id: usize,
    pub manufacturer: String,
    pub name: String,
    pub family: ChipFamily,
    pub jedec_id: Option<[u8; 3]>,
    pub size_bytes: u64,
    pub voltage: Voltage,
    pub geometry: ChipGeometry,
}

impl From<&ChipSpec> for ChipFingerprint {
    fn from(chip: &ChipSpec) -> Self {
        Self {
            id: chip.id,
            manufacturer: chip.manufacturer.clone(),
            name: chip.name.clone(),
            family: chip.family,
            jedec_id: chip.jedec_id,
            size_bytes: chip.size_bytes,
            voltage: chip.voltage,
            geometry: chip.geometry.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectionOutcome {
    UniqueMatch,
    MultipleCandidates,
    NoMatch,
    NoChip,
}

/// Structured detection note. Legacy note strings are classified here so the
/// engine logs can stay locale-independent and the workbench can re-render
/// each note in the active language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectionNote {
    SpiBlankId,
    SpiNotDetected,
    JedecMissing,
    JedecMultiple { count: usize },
    NandNotInDatabase,
    AutoNoNorOrNand,
    AutoNorMissing,
    AutoNandNoMatch,
    AutoNorNoResponse,
    AutoNorNandNoMatch,
    AutoBothIds { nor: String, nand: String },
    HighLevelEmptyResponse,
    DualChannelChip,
    ChipOnChannel1,
    ChannelEmpty { channel: u8 },
    ExplicitChannel { channel: u8 },
    Eeprom24,
    Text(String),
}

fn channel_from_label(label: &str) -> u8 {
    if label.starts_with("通道 0") {
        0
    } else if label.starts_with("通道 1") {
        1
    } else {
        255
    }
}

impl DetectionNote {
    pub fn from_legacy(text: &str) -> Self {
        match text {
            "没有检测到 SPI 芯片（JEDEC ID 全 0 或全 FF）" => Self::SpiBlankId,
            "没有检测到 SPI 芯片" => Self::SpiNotDetected,
            "JEDEC ID 不在数据库中，请手动选择或更新数据库" => Self::JedecMissing,
            "NAND ID 不在数据库中；NAND 还需要明确的几何参数，不能自动写入"
            | "SPI NAND ID 不在数据库中；NAND 还需要明确的几何参数，不能自动写入" => {
                Self::NandNotInDatabase
            }
            "未检测到 SPI NOR 或 SPI NAND 芯片（0x9F 返回全 0 或全 FF）" => {
                Self::AutoNoNorOrNand
            }
            "SPI NOR ID 不在数据库中，请手动选择或更新数据库" => {
                Self::AutoNorMissing
            }
            "已尝试 SPI NAND，无匹配" => Self::AutoNandNoMatch,
            "SPI NOR 无响应" => Self::AutoNorNoResponse,
            "SPI NOR 与 SPI NAND 均未匹配到数据库芯片" => Self::AutoNorNandNoMatch,
            "未检测到芯片（0x31 返回空）" => Self::HighLevelEmptyResponse,
            "检测到通道 0 与通道 1 均有芯片（双通道）" => Self::DualChannelChip,
            "芯片位于 XTW-5 通道 1（SPI2）" => Self::ChipOnChannel1,
            "检测到 24 EEPROM（无标准 ID，请手动选择型号）" => Self::Eeprom24,
            other => {
                if let Some(rest) = other.strip_prefix("JEDEC ID 对应 ")
                    && let Some(count) = rest.strip_suffix(" 个候选，请确认具体型号")
                    && let Ok(count) = count.parse::<usize>()
                {
                    return Self::JedecMultiple { count };
                }
                if let Some(rest) = other.strip_prefix("NOR ID ")
                    && let Some((nor, nand)) = rest.split_once(" / NAND ID ")
                {
                    return Self::AutoBothIds {
                        nor: nor.to_string(),
                        nand: nand.to_string(),
                    };
                }
                if let Some(rest) = other.strip_prefix("XTW-5 ")
                    && let Some(label) =
                        rest.strip_suffix("未检测到芯片（请检查显式通道选择与接线）")
                {
                    return Self::ChannelEmpty {
                        channel: channel_from_label(label),
                    };
                }
                if let Some(label) = other.strip_prefix("正在使用显式选择的 ") {
                    return Self::ExplicitChannel {
                        channel: channel_from_label(label),
                    };
                }
                Self::Text(other.to_string())
            }
        }
    }

    /// Locale-independent encoding used in engine log parameters.
    pub fn code(&self) -> String {
        match self {
            Self::SpiBlankId => "spi_blank_id".into(),
            Self::SpiNotDetected => "spi_not_detected".into(),
            Self::JedecMissing => "jedec_missing".into(),
            Self::JedecMultiple { count } => format!("jedec_multiple|{count}"),
            Self::NandNotInDatabase => "nand_not_in_database".into(),
            Self::AutoNoNorOrNand => "auto_no_nor_or_nand".into(),
            Self::AutoNorMissing => "auto_nor_missing".into(),
            Self::AutoNandNoMatch => "auto_nand_no_match".into(),
            Self::AutoNorNoResponse => "auto_nor_no_response".into(),
            Self::AutoNorNandNoMatch => "auto_nor_nand_no_match".into(),
            Self::AutoBothIds { nor, nand } => format!("auto_both_ids|{nor}|{nand}"),
            Self::HighLevelEmptyResponse => "high_level_empty_response".into(),
            Self::DualChannelChip => "dual_channel_chip".into(),
            Self::ChipOnChannel1 => "chip_on_channel1".into(),
            Self::ChannelEmpty { channel } => format!("channel_empty|{channel}"),
            Self::ExplicitChannel { channel } => format!("explicit_channel|{channel}"),
            Self::Eeprom24 => "eeprom24".into(),
            Self::Text(text) => format!("text|{text}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectionSummary {
    pub family: ChipFamily,
    /// Raw ID bytes reported by the programmer, when any.
    pub id: Option<Vec<u8>>,
    pub candidates: Vec<ChipRow>,
    pub outcome: DetectionOutcome,
    pub notes: Vec<DetectionNote>,
}

impl DetectionSummary {
    pub fn from_parts(family: ChipFamily, id: Option<Vec<u8>>, candidates: Vec<ChipRow>) -> Self {
        let outcome = if candidates.len() == 1 {
            DetectionOutcome::UniqueMatch
        } else if candidates.is_empty() {
            let id_blank = id
                .as_deref()
                .is_none_or(|bytes| bytes.iter().all(|b| *b == 0 || *b == 0xFF));
            if id_blank {
                DetectionOutcome::NoChip
            } else {
                DetectionOutcome::NoMatch
            }
        } else {
            DetectionOutcome::MultipleCandidates
        };
        Self {
            family,
            id,
            candidates,
            outcome,
            notes: Vec::new(),
        }
    }

    pub fn with_notes(mut self, notes: Vec<DetectionNote>) -> Self {
        self.notes = notes;
        self
    }

    /// Fingerprint of the freshly detected chip identity (family + raw ID).
    pub fn detected_identity(&self) -> DetectedIdentity {
        DetectedIdentity {
            family: self.family,
            id: self.id.clone(),
        }
    }
}

/// What a fresh read-only detection observed on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedIdentity {
    pub family: ChipFamily,
    pub id: Option<Vec<u8>>,
}

/// Source of the currently selected chip model.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ChipSelectionSource {
    #[default]
    None,
    Manual,
    Detected {
        family: ChipFamily,
        id: Option<Vec<u8>>,
    },
}

/// Resolved physical SPI channel and availability flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelBinding {
    /// True when the programmer exposes explicit channel selection.
    pub capable: bool,
    pub setting: SpiChannelSetting,
    /// Physical channel used by high-level operations (0 for single-channel).
    pub resolved: u8,
    pub active: Option<u8>,
    pub available: [bool; 2],
    pub boost_capable: bool,
}

impl ChannelBinding {
    pub fn single_channel() -> Self {
        Self {
            capable: false,
            setting: SpiChannelSetting::Auto,
            resolved: 0,
            active: None,
            available: [false; 2],
            boost_capable: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationSettings {
    pub spi_speed: SpiSpeed,
    pub vcc_override: Option<SpiVcc>,
    pub write_boost: bool,
    pub read_boost: bool,
}

impl Default for OperationSettings {
    fn default() -> Self {
        Self {
            spi_speed: SpiSpeed::Mhz18,
            vcc_override: None,
            write_boost: false,
            read_boost: false,
        }
    }
}

/// Summary of the currently opened programmer session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSessionInfo {
    pub identity: DeviceIdentity,
    pub policy: DevicePolicy,
    pub capabilities: CapabilityFlags,
    pub channel: ChannelBinding,
    pub settings: OperationSettings,
}

/// Semantic class of an operation. Mutations must be prepared and executed
/// through a single-use token; read-only operations never pass through the
/// mutation path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MutationKind {
    Write,
    Erase,
    RawSpi,
    SecurityRegisterWrite,
    SecurityRegisterErase,
    OtpProgram,
    CopyToSecondChip,
}

impl MutationKind {
    pub const ALL: [Self; 7] = [
        Self::Write,
        Self::Erase,
        Self::RawSpi,
        Self::SecurityRegisterWrite,
        Self::SecurityRegisterErase,
        Self::OtpProgram,
        Self::CopyToSecondChip,
    ];

    pub const fn is_chip_mutation(self) -> bool {
        // Every variant in this enum is a chip mutation by definition.
        true
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Erase => "erase",
            Self::RawSpi => "raw_spi",
            Self::SecurityRegisterWrite => "security_register_write",
            Self::SecurityRegisterErase => "security_register_erase",
            Self::OtpProgram => "otp_program",
            Self::CopyToSecondChip => "copy_to_second_chip",
        }
    }

    pub const fn is_otp(self) -> bool {
        matches!(
            self,
            Self::SecurityRegisterWrite | Self::SecurityRegisterErase | Self::OtpProgram
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationClass {
    ReadOnly,
    Mutation(MutationKind),
}

impl OperationClass {
    pub const fn is_mutation(self) -> bool {
        matches!(self, Self::Mutation(_))
    }
}

/// A mutation request's semantic classification; raw SPI and OTP paths are
/// mutations even when a particular transport exposes no UI command for them.
pub fn classify_operation(kind: OperationKind) -> OperationClass {
    match kind {
        OperationKind::Read
        | OperationKind::Verify
        | OperationKind::BlankCheck
        | OperationKind::PatternCheck => OperationClass::ReadOnly,
        OperationKind::Write => OperationClass::Mutation(MutationKind::Write),
        OperationKind::Erase => OperationClass::Mutation(MutationKind::Erase),
        OperationKind::Copy => OperationClass::Mutation(MutationKind::CopyToSecondChip),
    }
}

/// Classification of a raw SPI frame. A frame that only clocks data in (no
/// write payload beyond the command/address phase) is still classified as a
/// raw-SPI mutation by the engine because raw SPI is never allowed in
/// read-only verification paths.
pub fn classify_raw_spi(write_payload: &[u8], read_len: usize) -> OperationClass {
    if write_payload.is_empty() && read_len > 0 {
        OperationClass::ReadOnly
    } else {
        OperationClass::Mutation(MutationKind::RawSpi)
    }
}

/// Programmer identity presented by an explicit simulator connection.
///
/// Mock mode is always marked `simulator = true`; the profile only selects
/// which model/firmware identity the simulator reports, so the UI can exercise
/// XTW-5F and CH341A flows without physical hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum MockProfile {
    /// Generic in-memory simulator (`mock`), writable.
    #[default]
    Generic,
    /// Reports an XTW-5F with XTW-5F firmware; treating all XTW-5 models as
    /// supported, this profile is writable like the hardware it simulates.
    Xtw5f,
    /// Reports a CH341A 3.3V programmer profile, writable.
    Ch341a,
}

impl MockProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Generic => "generic",
            Self::Xtw5f => "xtw5f",
            Self::Ch341a => "ch341a",
        }
    }

    pub const fn model_label(self) -> &'static str {
        match self {
            Self::Generic => "Mock",
            Self::Xtw5f => "XTW-5F",
            Self::Ch341a => "CH341A 3.3V",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndeterminateCause {
    Cancelled,
    Timeout,
    Disconnected,
    PartialWrite,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndeterminateScope {
    Range(ByteRange),
    SecurityRegister { index: usize },
    WholeChip,
}

/// Chip state that may have changed even though the operation did not report
/// success. Automatic retries are blocked until a re-detection succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndeterminateState {
    pub cause: IndeterminateCause,
    pub operation: MutationKind,
    pub scope: IndeterminateScope,
    pub channel: u8,
    pub chip: Option<ChipFingerprint>,
    pub error_message_id: MessageId,
    pub error_params: Params,
}

impl IndeterminateState {
    pub fn affected_range(&self) -> Option<ByteRange> {
        match self.scope {
            IndeterminateScope::Range(range) => Some(range),
            IndeterminateScope::SecurityRegister { .. } | IndeterminateScope::WholeChip => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferStateInfo {
    pub revision: u64,
    pub layout: BufferLayoutInfo,
}

/// Snapshot of engine state, returned by `Command::GetState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineState {
    pub session: Option<DeviceSessionInfo>,
    pub chip: Option<ChipRow>,
    pub selection_source: ChipSelectionSource,
    pub last_detection: Option<DetectionSummary>,
    pub buffer: Option<BufferStateInfo>,
    pub indeterminate: Option<IndeterminateState>,
    pub pending_tokens: usize,
    pub busy: bool,
}

/// Request accepted by the `prepare` step of the mutation gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationRequest {
    Write(WriteRequest),
    Erase(EraseRequest),
    WriteSecurityRegister {
        index: usize,
        data: Vec<u8>,
    },
    EraseSecurityRegister {
        index: usize,
    },
    CopyToSecondChip {
        source_channel: u8,
        destination_channel: u8,
        verify: bool,
    },
    /// Raw SPI mutation path. Classified as a mutation and rejected unless
    /// explicitly supported in a future pass.
    RawSpi {
        write: Vec<u8>,
        read_len: usize,
    },
    /// Future OTP programming path; classified as a mutation today.
    OtpProgram {
        range: ByteRange,
        data: Vec<u8>,
    },
}

impl MutationRequest {
    pub fn kind(&self) -> MutationKind {
        match self {
            Self::Write(_) => MutationKind::Write,
            Self::Erase(_) => MutationKind::Erase,
            Self::WriteSecurityRegister { .. } => MutationKind::SecurityRegisterWrite,
            Self::EraseSecurityRegister { .. } => MutationKind::SecurityRegisterErase,
            Self::CopyToSecondChip { .. } => MutationKind::CopyToSecondChip,
            Self::RawSpi { .. } => MutationKind::RawSpi,
            Self::OtpProgram { .. } => MutationKind::OtpProgram,
        }
    }

    pub fn class(&self) -> OperationClass {
        OperationClass::Mutation(self.kind())
    }

    pub fn range(&self) -> Option<ByteRange> {
        match self {
            Self::Write(request) => Some(request.range),
            Self::Erase(request) => Some(request.range),
            Self::OtpProgram { range, .. } => Some(*range),
            Self::WriteSecurityRegister { .. }
            | Self::EraseSecurityRegister { .. }
            | Self::CopyToSecondChip { .. }
            | Self::RawSpi { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteRequest {
    pub range: ByteRange,
    pub verify: bool,
    pub differential: bool,
    pub skip_blank: bool,
    pub fast_verify: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EraseRequest {
    pub range: ByteRange,
    pub verify: bool,
    pub preserve_outside: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternCheckRequest {
    pub range: ByteRange,
    pub pattern: MemoryPattern,
}

/// Buffer update type re-exported for convenience in events.
pub type IncrementalBufferUpdate = BufferUpdate;
