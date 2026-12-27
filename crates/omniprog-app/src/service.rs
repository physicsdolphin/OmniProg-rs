// SPDX-License-Identifier: GPL-3.0-or-later
//! Background core service.
//!
//! The worker thread exclusively owns the programmer session, the selected
//! chip description and the working image. The UI sends commands over an mpsc
//! channel and receives [`Event`] values through a thread-safe sink. All USB,
//! protocol and file I/O happens here, never on the UI thread.

use omniprog_core::buffer::DualBuffer;
use omniprog_core::bus::{
    MemoryPattern, SocketMode, SocketState, SpiChannelSetting, SpiChannelState, SpiMode, SpiSpeed,
    SpiVcc, spi_channel_label,
};
use omniprog_core::control::{CancelToken, Progress};
use omniprog_core::database::ChipDatabase;
use omniprog_core::error::Error;
use omniprog_core::fmt_size;
use omniprog_core::image::{FillPattern, ImageLayout};
use omniprog_core::model::{ChipFamily, ChipGeometry, ChipSpec, Voltage};
use omniprog_core::operation::{
    Backup, BufferVerifyStatus, DetectionResult, DifferentialMode, OperationKind, OperationOptions,
    OperationOutcome, OperationReport, ProgrammerSession, WriteMode, differential_segments,
};
use omniprog_core::plan::{PlanMode, PlanPreview};
use omniprog_core::range::ByteRange;
use omniprog_core::security::{SecurityRegisterSpec, security_register_profile};
use omniprog_core::sfdp::Sfdp;
use omniprog_testkit::MockProgrammer;
use omniprog_transport::{DriverBackend, FirmwareFlashPhase};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;

/// Number of independent programmer tabs kept by the application.
pub const PROGRAMMER_TAB_COUNT: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmAction {
    Write,
    Erase,
}

/// Which buffer a read-only UI operation (such as saving a file) uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferSource {
    Read,
    Write,
}

/// Which plane of the editable write buffer an edit command targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferRegion {
    Main,
    Spare,
}

/// EZP2025 fuse/lock byte group addressed by the raw fuse commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuseKind {
    Fuse,
    Lock,
}

enum TrainingOutcome {
    Speed(omniprog_core::SpiTrainingResult),
    SpeedIndex(omniprog_core::SpeedIndexTrainingResult),
}

/// One physical programmer discovered by the multi-tab auto probe scan.
/// The UI connects these candidates in order and assigns each successful
/// connection to the next programmer tab (tab 1, tab 2, ...).
#[derive(Debug, Clone)]
pub struct AutoProbeDevice {
    /// Backend that owns this device; the UI connects with this directly
    /// instead of reconstructing it from the transport selector index.
    pub backend: DriverBackend,
    /// Board profile resolved for this backend. Compatible active profile
    /// selections (for example EZP2025 1.8 V adapter) are preserved.
    pub profile_id: String,
    /// Stable `DeviceEntry.id` used to open this exact device even when
    /// several identical programmers share one backend.
    pub device_id: String,
    /// Device index passed as a fallback to `open_device_with`.
    pub device_index: usize,
    /// Position in `devices` (dropdown index = position + 1).
    pub device_position: usize,
    /// Formatted device entries for the UI device selector.
    pub devices: Vec<String>,
    /// Short label for logs/tooltips.
    pub summary: String,
}

#[derive(Debug, Clone)]
pub enum Command {
    RefreshDevices {
        backend: DriverBackend,
    },
    Connect {
        mock: bool,
        backend: DriverBackend,
        profile_id: String,
        /// Numeric fallback index for manual connections and older backends.
        device: Option<usize>,
        /// Stable device identity from `DeviceEntry.id`; preferred when set.
        device_id: Option<String>,
    },
    /// Probe real CH341A driver backends in turn and connect once; fall back
    /// to the mock programmer when no physical device is accessible.
    AutoConnect {
        profile_id: String,
    },
    Disconnect,
    /// Switch the active programmer tab. Each tab owns its session, chip,
    /// buffers, options and channel contexts.
    SwitchTab {
        tab: usize,
    },
    /// Change the connected XTW-5's target SPI clock.
    SetSpiSpeed {
        speed: SpiSpeed,
    },
    /// Select the connected CH347's target SPI mode (CPOL/CPHA).
    SetSpiMode {
        mode: SpiMode,
    },
    /// Select the EZP2025 vendor programming speed index (0..7).
    SetSpeedIndex {
        index: u8,
    },
    /// Select the XTW-5 SPI channel explicitly (auto or fixed channel 0/1).
    SetXtwChannel {
        setting: SpiChannelSetting,
    },
    /// Select the XTW-3 socket mode (普通 / 一拖二).
    SetXtw3Mode {
        mode: SocketMode,
    },
    /// Query XTW-3 per-channel chip presence (cmd 0x38) for the selected chip.
    RefreshXtw3Sockets,
    /// Query XTW-5 per-channel chip presence (cmd 0x38) for the selected chip.
    RefreshXtw5Channels,
    /// Override the XTW-5 `0x39` voltage_code byte (None = follow chip).
    SetXtwVcc {
        vcc: Option<SpiVcc>,
    },
    /// Auto-train the target SPI clock/speed using non-FF reference blocks
    /// across the chip's eight equal partitions (whole-chip for tiny chips),
    /// testing rates fastest-first with sustained reads (XTW-5 / XTW100 /
    /// CH347 / EZP2025, host-side) and selecting the highest stable rate.
    TrainSpi,
    /// Enable/disable doubling the write-data SPI clock (XTW-5 firmware
    /// v14 `.8B`; CH347 host-managed write/erase phase).
    SetWriteBoost {
        enabled: bool,
    },
    /// Enable/disable doubling the read-data SPI clock (XTW-5 firmware
    /// v16 `.8R`; CH347 host-managed data-read phase).
    SetReadBoost {
        enabled: bool,
    },
    /// Flash an XTW-5 `.iap` application firmware package via BOOT mode.
    FlashXtw5Firmware {
        path: PathBuf,
    },
    /// Flash an XTW-3 `.iap` firmware package via BOOT mode.
    FlashXtw3Firmware {
        path: PathBuf,
    },
    /// Production copy the full chip from one XTW-5 SPI channel to the other
    /// using a differential RMW write on the destination chip.
    ProductionCopy {
        source_channel: u8,
        destination_channel: u8,
    },
    /// CH341A, XTW-5, XTW100/Minpro-I, CH347, XTW-3 or EZP2025 USB/HID device
    /// arrived or was removed (from OS notifications).
    UsbDeviceChanged {
        arrived: bool,
        ch341a: bool,
        xtw5: bool,
        xtw100: bool,
        ch347: bool,
        xtw3: bool,
        ezp2025: bool,
    },
    SearchChips {
        query: String,
        family: Option<ChipFamily>,
        limit: usize,
    },
    SelectChip(usize),
    /// Resolve a chip-shrink prompt: keep the leading part of the existing
    /// read/write buffers or clear both to 0xFF.
    ResolveBufferShrink {
        keep_prefix: bool,
    },
    DetectChip,
    DetectNor,
    DetectNand,
    ProbeI2c,
    /// Quiet chip-presence probe used by the EZP2025 batch burn-on-insert
    /// timer; does not select a chip or emit log lines.
    ProbePresence,
    Read {
        range: ByteRange,
    },
    ReadSecurityRegister {
        index: usize,
    },
    /// Program one SPI NOR security register with the supplied full-register data.
    WriteSecurityRegister {
        index: usize,
        data: Vec<u8>,
    },
    /// Erase one SPI NOR security register when the chip profile supports it.
    EraseSecurityRegister {
        index: usize,
    },
    LoadFile {
        path: PathBuf,
        offset: u64,
    },
    /// Load a file into the write buffer at an explicit offset, either
    /// overwriting or inserting (shifting the tail right and truncating).
    LoadFileAtOffset {
        path: PathBuf,
        offset: u64,
        insert: bool,
    },
    SaveFile {
        path: PathBuf,
        range: ByteRange,
        source: BufferSource,
        full_length_ff: bool,
    },
    CopyReadToWrite,
    /// Overwrite bytes in the write buffer at an absolute offset.
    WriteBuffer {
        region: BufferRegion,
        offset: u64,
        data: Vec<u8>,
    },
    /// Paste bytes at an absolute offset, either overwriting or inserting
    /// (shifting the remaining bytes right and truncating at the plane end).
    PasteBuffer {
        region: BufferRegion,
        offset: u64,
        data: Vec<u8>,
        insert: bool,
    },
    /// Fill a range of the write buffer with a byte, little-endian word or
    /// random non-0xFF pattern.
    FillBuffer {
        region: BufferRegion,
        range: ByteRange,
        pattern: FillPattern,
        seed: u64,
    },
    /// Patch a 32-bit little-endian serial number into the write buffer at an
    /// absolute offset (vendor Extend/SN behavior).
    WriteSerialNumber {
        offset: u64,
        value: u32,
    },
    /// Read the target's raw ID through the programmer read-ID command.
    ReadChipId,
    /// Read EZP2025 fuse or lock bytes.
    ReadFuse {
        kind: FuseKind,
        length: u8,
    },
    /// Write EZP2025 fuse bytes.
    WriteFuse {
        data: Vec<u8>,
    },
    /// Write EZP2025 lock bytes.
    WriteLock {
        data: Vec<u8>,
    },
    /// Write EZP2025 fuse and/or lock bytes in one operation (auto flow).
    WriteFuseLock {
        fuse: Option<Vec<u8>>,
        lock: Option<Vec<u8>>,
    },
    Verify {
        range: ByteRange,
        fast_verify: bool,
    },
    VerifyChipId,
    BlankCheck {
        range: ByteRange,
    },
    PatternCheck {
        range: ByteRange,
        pattern: MemoryPattern,
    },
    PatternFill {
        range: ByteRange,
        pattern: Vec<u8>,
        verify: bool,
        fast_verify: bool,
    },
    ConfirmRequest {
        action: ConfirmAction,
        range: ByteRange,
        preserve_outside: bool,
        verify: bool,
        differential: bool,
        skip_blank: bool,
    },
    Write {
        range: ByteRange,
        verify: bool,
        differential: bool,
        skip_blank: bool,
        fast_verify: bool,
    },
    Erase {
        range: ByteRange,
        verify: bool,
        preserve_outside: bool,
        skip_blank: bool,
    },
    ReadSfdp,
    ScanBadBlocks,
    Benchmark,
}

#[derive(Debug, Clone)]
pub struct ChipRow {
    pub id: usize,
    pub family: ChipFamily,
    pub size: u64,
    pub voltage: Voltage,
    pub supported: bool,
    pub writable: bool,
    pub detail: String,
    /// Raw per-source metadata lines and aliases, shown in a collapsed
    /// expandable panel instead of the default chip details.
    pub source_details: Vec<String>,
    pub summary: String,
    pub security_registers: Vec<SecurityRegisterSpec>,
    pub security_erase_supported: bool,
}

impl ChipRow {
    pub fn from_chip(chip: &ChipSpec) -> Self {
        let jedec = chip
            .jedec_id
            .map(|j| format!("{:02X} {:02X} {:02X}", j[0], j[1], j[2]))
            .unwrap_or_else(|| "-".to_string());
        let aliases = chip.aliases();
        let summary = if aliases.is_empty() {
            format!(
                "{} · {} · {} · {}",
                chip.name,
                chip.family.label(),
                fmt_size(chip.size_bytes),
                chip.voltage.label()
            )
        } else if aliases.len() == 1 {
            format!(
                "{} / {} · {} · {} · {}",
                chip.name,
                aliases[0],
                chip.family.label(),
                fmt_size(chip.size_bytes),
                chip.voltage.label()
            )
        } else {
            format!(
                "{} 等{}款 · {} · {} · {}",
                chip.name,
                aliases.len() + 1,
                chip.family.label(),
                fmt_size(chip.size_bytes),
                chip.voltage.label()
            )
        };
        let security_profile = security_register_profile(chip);
        let security_erase_supported = security_profile
            .as_ref()
            .is_some_and(|profile| profile.opcodes.erase != 0);
        let security_registers = security_profile
            .map(|profile| profile.registers)
            .unwrap_or_default();
        let security_line = if security_registers.is_empty() {
            "安全寄存器: 无".to_string()
        } else {
            let sizes: Vec<usize> = security_registers.iter().map(|r| r.size).collect();
            let uniform = sizes.iter().all(|s| *s == sizes[0]);
            if uniform {
                format!("安全寄存器: {} 个 × {} B", sizes.len(), sizes[0])
            } else {
                format!(
                    "安全寄存器: {} 个（{} B）",
                    sizes.len(),
                    sizes
                        .iter()
                        .map(|s| s.to_string())
                        .collect::<Vec<_>>()
                        .join("/")
                )
            }
        };
        let mut detail = vec![
            format!("型号: {} {}", chip.manufacturer, chip.name),
            format!("系列: {}", chip.family.label()),
            format!(
                "容量: 0x{:X} ({})",
                chip.size_bytes,
                fmt_size(chip.size_bytes)
            ),
            format!("电压: {}", chip.voltage.label()),
            format!("JEDEC ID: {jedec}"),
            format!(
                "可写: {}",
                if chip.writable {
                    "是"
                } else {
                    "否（只读/不支持）"
                }
            ),
        ];
        detail.push(format!("来源: {}", source_summary(chip)));
        detail.extend(geometry_lines(chip));
        detail.push(security_line);
        Self {
            id: chip.id,
            family: chip.family,
            size: chip.size_bytes,
            voltage: chip.voltage,
            supported: chip.is_supported(),
            writable: chip.writable,
            detail: detail.join("\n"),
            source_details: chip.metadata.clone(),
            summary,
            security_registers,
            security_erase_supported,
        }
    }
}

fn source_label(part: &str) -> &str {
    match part.trim() {
        "bundled IMSProg.Dat" | "IMSProg.Dat" => "IMSProg.Dat",
        other => other,
    }
}

fn source_summary(chip: &ChipSpec) -> String {
    let mut labels: Vec<&str> = Vec::new();
    for part in chip
        .source
        .split(" + ")
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let label = source_label(part);
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    labels
        .into_iter()
        .map(|label| format!("{label} 1 条"))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn geometry_lines(chip: &ChipSpec) -> Vec<String> {
    match &chip.geometry {
        ChipGeometry::SpiNor {
            page_size,
            addressing,
            erase_map,
            erase_ops,
            chip_erase,
        } => {
            let bands = erase_map
                .bands()
                .iter()
                .map(|b| format!("{} × {}", fmt_size(b.unit_size), b.count))
                .collect::<Vec<_>>()
                .join(", ");
            let ops = erase_ops
                .iter()
                .map(|op| format!("{} @ 0x{:02X}", fmt_size(op.size), op.opcode))
                .collect::<Vec<_>>()
                .join(", ");
            vec![
                format!("页大小: {page_size} B"),
                format!(
                    "地址模式: {}",
                    if addressing.is_four_byte() {
                        format!("4 字节 ({:?})", addressing)
                    } else {
                        "3 字节".to_string()
                    }
                ),
                format!("擦除映射: {bands}"),
                format!("擦除指令: {ops}"),
                format!("支持整片擦除: {}", if *chip_erase { "是" } else { "否" }),
            ]
        }
        ChipGeometry::I2cEeprom {
            address_bytes,
            page_size,
            device_address_mask,
            high_address,
        } => vec![
            format!("字地址字节: {address_bytes}"),
            format!("页大小: {page_size} B"),
            format!("设备地址掩码: 0x{device_address_mask:02X}"),
            format!("高地址映射: {high_address:?}"),
        ],
        ChipGeometry::Microwire {
            org_bits,
            address_bits,
        } => vec![
            format!("字组织: {org_bits} 位"),
            format!("字宽: {} B", org_bits / 8),
            format!("地址位数: {address_bits}"),
        ],
        ChipGeometry::SpiEeprom25 {
            page_size,
            address_bytes,
            a8_command,
            chip_erase,
        } => vec![
            format!("页大小: {page_size} B"),
            format!("字地址字节: {address_bytes}"),
            format!("A8 指令模式: {}", if *a8_command { "是" } else { "否" }),
            format!("支持整片擦除: {}", if *chip_erase { "是" } else { "否" }),
        ],
        ChipGeometry::SpiEeprom95 {
            page_size,
            address_bytes,
            a8_command,
        } => vec![
            format!("页大小: {page_size} B"),
            format!("字地址字节: {address_bytes}"),
            format!("A8 指令模式: {}", if *a8_command { "是" } else { "否" }),
        ],
        ChipGeometry::DataFlash45 {
            page_size,
            page_address_bits,
            full_erase,
        } => {
            let pages = chip.size_bytes / u64::from(*page_size);
            vec![
                format!("页大小: {page_size} B（含保留字节）"),
                format!("页数: {pages}"),
                format!("页地址位宽: {page_address_bits}"),
                format!(
                    "整片擦除模式: {}",
                    if *full_erase {
                        "整片擦除指令"
                    } else {
                        "扇区擦除（8 页/扇区）"
                    }
                ),
            ]
        }
        ChipGeometry::SwdArm { page_size } => vec![format!("编程页大小: {page_size} B")],
        ChipGeometry::SpiNand {
            page_size,
            oob_size,
            pages_per_block,
            ecc_bytes,
            on_die_ecc,
        } => {
            let block = u64::from(*page_size) * u64::from(*pages_per_block);
            vec![
                format!("页大小: {page_size} B + {oob_size} B OOB"),
                format!("每块页数: {pages_per_block}"),
                format!("块大小: 0x{block:X} ({})", fmt_size(block)),
                format!("片上 ECC 字节: {ecc_bytes}"),
                format!("片上 ECC: {}", if *on_die_ecc { "支持" } else { "不支持" }),
            ]
        }
        ChipGeometry::Unsupported { reason } => vec![format!("不支持的几何: {reason}")],
    }
}

#[derive(Debug, Clone)]
pub struct BufferSideSnapshot {
    pub data: Arc<Vec<u8>>,
    pub spare: Arc<Vec<u8>>,
    pub segments: Vec<ByteRange>,
    pub crc32: u32,
    pub spare_crc32: u32,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct BufferSnapshot {
    pub read: BufferSideSnapshot,
    pub write: BufferSideSnapshot,
    pub chip_size: u64,
    pub spare_size: u64,
    pub revision: u64,
    pub diff_ranges: Vec<ByteRange>,
    pub diff_bytes: u64,
}

#[derive(Debug, Clone)]
pub enum Event {
    Devices(Vec<String>),
    Connected {
        summary: String,
        write_boost_supported: bool,
        read_boost_supported: bool,
        fast_verify_supported: bool,
        vcc_override_supported: bool,
        channel_supported: bool,
        channel_setting: SpiChannelSetting,
        channel_active: Option<u8>,
        channel_available: [bool; 2],
        /// Connected XTW-5 firmware takes 0x3A speed codes 6/7, so the rate
        /// selector may offer 562.5 and 281.25 kHz below 1.125 MHz.
        low_spi_speed_supported: bool,
        /// Connected programmer exposes selectable SPI modes (CH347).
        spi_mode_supported: bool,
        /// Current target SPI mode active on the programmer, when supported.
        spi_mode: Option<SpiMode>,
    },
    Disconnected,
    /// Active programmer tab switched in the worker; `connected` reflects
    /// whether the target tab still owns a live session (hotplug can release
    /// an inactive tab's handle before it is shown again).
    TabSwitched {
        tab: usize,
        connected: bool,
    },
    /// Result of scanning all programmer backends from the green 自动探测
    /// button. The UI connects each entry sequentially and assigns successful
    /// devices to tabs 1..4 in order.
    AutoProbeDevices {
        devices: Vec<AutoProbeDevice>,
        total: usize,
    },
    SpiSpeedApplied {
        speed: SpiSpeed,
        ok: bool,
    },
    SpiModeApplied {
        mode: SpiMode,
        ok: bool,
    },
    XtwVccApplied {
        vcc: Option<SpiVcc>,
        ok: bool,
    },
    SpiTrainingFinished {
        speed: SpiSpeed,
        /// Whether the optional read-boost candidate passed (XTW-5 36 MHz
        /// from 18 MHz; CH347 60 MHz from 30 MHz).
        read_boost: bool,
    },
    /// EZP2025 speed-index training finished; the best vendor speed index is
    /// now active on the programmer and selected in the UI.
    SpeedIndexTrainingFinished {
        index: u8,
    },
    /// Auto training failed or was cancelled, so the UI must leave Auto train
    /// mode and return to the previous manual speed.
    SpiTrainingFailed,
    WriteBoostApplied {
        enabled: bool,
        ok: bool,
    },
    ReadBoostApplied {
        enabled: bool,
        ok: bool,
    },
    XtwChannelApplied {
        setting: SpiChannelSetting,
        active: u8,
        available: [bool; 2],
        boost_capable: bool,
        read_boost_supported: bool,
        write_boost_supported: bool,
        ok: bool,
    },
    Xtw3ModeApplied {
        mode: SocketMode,
        state: Option<SocketState>,
        ok: bool,
    },
    Xtw3SocketStatus {
        state: SocketState,
    },
    /// Emitted after an XTW-5 firmware update attempt so the UI can re-apply
    /// the selected SPI speed and refresh device-dependent state.
    XtwFirmwareUpdated {
        ok: bool,
    },
    Error {
        title: String,
        message: String,
    },
    Log(String),
    Chips {
        items: Vec<ChipRow>,
        total: usize,
    },
    ChipSelected {
        channel: u8,
        chip: ChipRow,
    },
    ChipCleared {
        channel: u8,
    },
    /// The newly selected chip is smaller than the existing read/write
    /// buffers, so the UI asks whether to keep the leading part or clear both.
    BufferShrinkPrompt {
        channel: u8,
        chip_name: String,
        old_size: u64,
        new_size: u64,
    },
    Detection {
        channel: u8,
        family: String,
        id: String,
        candidates: Vec<ChipRow>,
        notes: Vec<String>,
    },
    PresenceProbe {
        present: bool,
    },
    FuseRead {
        kind: FuseKind,
        data: Vec<u8>,
    },
    ChipIdRead {
        data: Vec<u8>,
    },
    I2cProbe {
        summary: String,
    },
    Buffer {
        channel: u8,
        snapshot: BufferSnapshot,
    },
    SecurityRegister {
        index: usize,
        number: u8,
        address: u16,
        data: Arc<Vec<u8>>,
        elapsed_ms: u64,
    },
    SecurityRegisterWritten {
        index: usize,
        number: u8,
        address: u16,
        data: Arc<Vec<u8>>,
        elapsed_ms: u64,
    },
    SecurityRegisterErased {
        index: usize,
        number: u8,
        address: u16,
        data: Arc<Vec<u8>>,
        elapsed_ms: u64,
    },
    OperationStarted {
        label: String,
    },
    Progress {
        phase: String,
        done: u64,
        total: u64,
        message: String,
        elapsed_ms: u64,
        eta_ms: Option<u64>,
        rate_bytes_per_sec: Option<f64>,
        /// Absolute chip byte offset reached by this progress event, when known.
        offset: Option<u64>,
        /// Current differential RMW segment/cluster, when applicable.
        segment: Option<ByteRange>,
        /// Target chip capacity for mapping offset onto the whole-chip bar.
        chip_size: u64,
    },
    OperationFinished {
        ok: bool,
        title: String,
        lines: Vec<String>,
        error: Option<String>,
        has_backup: bool,
        elapsed_ms: u64,
        rate_bytes_per_sec: Option<f64>,
    },
    /// Emitted for each write operation before OperationFinished so the UI can
    /// produce a concise completion summary / background notification.
    WriteCompleted(WriteNotice),
    ConfirmPreview {
        action: ConfirmAction,
        lines: Vec<String>,
    },
    Sfdp {
        lines: Vec<String>,
    },
    BadBlocks {
        blocks: Vec<u64>,
        summary: String,
    },
}

/// Compact summary of a completed write operation for background feedback.
#[derive(Debug, Clone)]
pub struct WriteNotice {
    pub ok: bool,
    pub chip_name: String,
    pub chip_size: u64,
    pub image_name: String,
    pub crc32: Option<u32>,
    /// `Some(true)` = verification passed, `Some(false)` = failed,
    /// `None` = verification was not requested/not applicable.
    pub verify_pass: Option<bool>,
    pub elapsed_ms: u64,
}

#[derive(Clone)]
pub struct ServiceHandle {
    tx: Sender<Command>,
    cancel_slot: Arc<Mutex<Option<CancelToken>>>,
}

impl ServiceHandle {
    pub fn spawn(sink: EventSink) -> Self {
        let (tx, rx) = mpsc::channel();
        let cancel_slot = Arc::new(Mutex::new(None::<CancelToken>));
        let slot = Arc::clone(&cancel_slot);
        let _ = thread::Builder::new()
            .name("omniprog-core".into())
            .spawn(move || {
                let mut worker = Worker::new(sink, slot);
                worker.run(rx);
            });
        register_usb_notifications(tx.clone());
        Self { tx, cancel_slot }
    }

    pub fn send(&self, command: Command) -> bool {
        self.tx.send(command).is_ok()
    }

    /// Requests cancellation of the current operation. The token is checked
    /// at protocol and block boundaries by the worker.
    pub fn cancel(&self) {
        if let Ok(guard) = self.cancel_slot.lock()
            && let Some(token) = guard.as_ref()
        {
            token.cancel();
        }
    }

    /// Requests a pause at the worker's next safe protocol checkpoint. The
    /// worker finishes the in-flight host command and reports progress before
    /// acknowledging via `is_pause_acknowledged`.
    pub fn pause(&self) {
        if let Ok(guard) = self.cancel_slot.lock()
            && let Some(token) = guard.as_ref()
        {
            token.pause();
        }
    }

    /// True only after the worker has reached a safe checkpoint and actually
    /// paused.
    pub fn is_pause_acknowledged(&self) -> bool {
        self.cancel_slot
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|token| token.is_paused()))
            .unwrap_or(false)
    }

    /// Resumes a paused operation, or aborts an unacknowledged pause request
    /// so the worker continues without stopping.
    pub fn resume(&self) {
        if let Ok(guard) = self.cancel_slot.lock()
            && let Some(token) = guard.as_ref()
        {
            token.resume();
        }
    }
}

struct NotificationContext {
    tx: Sender<Command>,
}

#[cfg(windows)]
fn register_usb_notifications(tx: Sender<Command>) {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL,
        CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_EVENT_DATA_0,
        CM_NOTIFY_EVENT_DATA_0_0, CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_0, CM_NOTIFY_FILTER_0_0,
        CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, CM_Register_Notification, HCMNOTIFICATION,
    };
    use windows_sys::core::GUID;

    const USB_DEVICE_INTERFACE_GUID: GUID = GUID {
        data1: 0xA5DC_BF10,
        data2: 0x6530,
        data3: 0x11D2,
        data4: [0x90, 0x1F, 0x00, 0xC0, 0x4F, 0xB9, 0x51, 0xED],
    };
    const HID_DEVICE_INTERFACE_GUID: GUID = GUID {
        data1: 0x4D1E_55B2,
        data2: 0xF16F,
        data3: 0x11CF,
        data4: [0x88, 0xCB, 0x00, 0x11, 0x11, 0x00, 0x00, 0x30],
    };
    const SYMBOLIC_LINK_OFFSET: usize = std::mem::offset_of!(CM_NOTIFY_EVENT_DATA, u)
        + std::mem::offset_of!(CM_NOTIFY_EVENT_DATA_0, DeviceInterface)
        + std::mem::offset_of!(CM_NOTIFY_EVENT_DATA_0_0, SymbolicLink);

    unsafe extern "system" fn callback(
        _hnotify: HCMNOTIFICATION,
        context: *const std::ffi::c_void,
        action: CM_NOTIFY_ACTION,
        eventdata: *const CM_NOTIFY_EVENT_DATA,
        eventdatasize: u32,
    ) -> u32 {
        if context.is_null() || eventdata.is_null() {
            return 0;
        }
        let arrived = match action {
            CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL => true,
            CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL => false,
            _ => return 0,
        };
        let data_len = eventdatasize as usize;
        if data_len < SYMBOLIC_LINK_OFFSET + 2 {
            return 0;
        }
        // SAFETY: the OS guarantees eventdata points to eventdatasize bytes of
        // CM_NOTIFY_EVENT_DATA with a NUL-terminated SymbolicLink string.
        let link_bytes = unsafe {
            std::slice::from_raw_parts(
                (eventdata as *const u8).add(SYMBOLIC_LINK_OFFSET),
                data_len - SYMBOLIC_LINK_OFFSET,
            )
        };
        let mut units = Vec::with_capacity(link_bytes.len() / 2);
        for pair in link_bytes.as_chunks::<2>().0 {
            let unit = u16::from_le_bytes([pair[0], pair[1]]);
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        if units.is_empty() {
            return 0;
        }
        let link = String::from_utf16_lossy(&units).to_ascii_uppercase();
        // The callback runs on an OS thread; mpsc::Sender::send is non-blocking.
        let context = unsafe { &*(context as *const NotificationContext) };
        if link.contains("VID_C251") && link.contains("PID_1C01") {
            let _ = context.tx.send(Command::UsbDeviceChanged {
                arrived,
                ch341a: false,
                xtw5: false,
                xtw100: false,
                ch347: false,
                xtw3: false,
                ezp2025: true,
            });
            return 0;
        }
        if link.contains("VID_1FC8") && link.contains("PID_300B") {
            let _ = context.tx.send(Command::UsbDeviceChanged {
                arrived,
                ch341a: false,
                xtw5: false,
                xtw100: true,
                ch347: false,
                xtw3: false,
                ezp2025: false,
            });
            return 0;
        }
        if !link.contains("VID_1A86") {
            return 0;
        }
        let ch341a = link.contains("PID_5512");
        let xtw5 = link.contains("PID_1001");
        let ch347 =
            link.contains("PID_55DB") || link.contains("PID_55DD") || link.contains("PID_55DE");
        let xtw3 = link.contains("PID_5722");
        if !(ch341a || xtw5 || ch347 || xtw3) {
            return 0;
        }
        let _ = context.tx.send(Command::UsbDeviceChanged {
            arrived,
            ch341a,
            xtw5,
            xtw100: false,
            ch347,
            xtw3,
            ezp2025: false,
        });
        0
    }

    let context = Box::into_raw(Box::new(NotificationContext { tx })) as *const std::ffi::c_void;
    let mut registered = false;
    for guid in [USB_DEVICE_INTERFACE_GUID, HID_DEVICE_INTERFACE_GUID] {
        let filter = CM_NOTIFY_FILTER {
            cbSize: std::mem::size_of::<CM_NOTIFY_FILTER>() as u32,
            Flags: 0,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
            Reserved: 0,
            u: CM_NOTIFY_FILTER_0 {
                DeviceInterface: CM_NOTIFY_FILTER_0_0 { ClassGuid: guid },
            },
        };
        let mut notify = std::ptr::null_mut();
        let rc = unsafe { CM_Register_Notification(&filter, context, Some(callback), &mut notify) };
        if rc == 0 && !notify.is_null() {
            registered = true;
        }
    }
    if !registered {
        // Registration failed, so the callback can never run.
        unsafe {
            drop(Box::from_raw(context as *mut NotificationContext));
        }
    }
    // On success the context and notification handles live for the process
    // lifetime; the OS reclaims them at exit.
}

#[cfg(not(windows))]
fn register_usb_notifications(_tx: Sender<Command>) {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transport {
    Mock,
    Real,
}

struct ChannelSlot {
    chip: Option<ChipSpec>,
    buffers: Option<DualBuffer>,
    read_source: String,
    write_source: String,
    last_backup: Option<Backup>,
}

impl Default for ChannelSlot {
    fn default() -> Self {
        Self {
            chip: None,
            buffers: None,
            read_source: "空白缓冲区 (0xFF)".into(),
            write_source: "空白缓冲区 (0xFF)".into(),
            last_backup: None,
        }
    }
}

struct WorkerTabState {
    transport: Option<Transport>,
    last_backend: Option<DriverBackend>,
    connected_backend: Option<DriverBackend>,
    /// Stable identity of the physical device owned by this tab, when known.
    connected_device_id: Option<String>,
    profile_id: String,
    session: Option<ProgrammerSession>,
    chip: Option<ChipSpec>,
    buffers: Option<DualBuffer>,
    read_source: String,
    write_source: String,
    image_rev: u64,
    last_backup: Option<Backup>,
    mock_seed: bool,
    read_boost_active: bool,
    write_boost_active: bool,
    programmer_speed_index: u8,
    channel_slots: [ChannelSlot; 2],
    active_channel: u8,
}

impl WorkerTabState {
    fn new() -> Self {
        Self {
            transport: None,
            last_backend: None,
            connected_backend: None,
            connected_device_id: None,
            profile_id: "ch341a_3v3".into(),
            session: None,
            chip: None,
            buffers: None,
            read_source: "空白缓冲区 (0xFF)".into(),
            write_source: "空白缓冲区 (0xFF)".into(),
            image_rev: 0,
            last_backup: None,
            mock_seed: true,
            read_boost_active: false,
            write_boost_active: false,
            programmer_speed_index: 0,
            channel_slots: [ChannelSlot::default(), ChannelSlot::default()],
            active_channel: 0,
        }
    }

    fn clear_session(&mut self) {
        if let Some(mut session) = self.session.take() {
            let _ = session.close();
        }
        self.transport = None;
        self.connected_backend = None;
        self.connected_device_id = None;
        self.read_boost_active = false;
        self.write_boost_active = false;
    }
}

struct Worker {
    sink: EventSink,
    cancel_slot: Arc<Mutex<Option<CancelToken>>>,
    db: Option<ChipDatabase>,
    transport: Option<Transport>,
    /// Backend last used for device enumeration/connection, if any real
    /// backend has been selected. Used to refresh automatically on hotplug.
    last_backend: Option<DriverBackend>,
    connected_backend: Option<DriverBackend>,
    connected_device_id: Option<String>,
    profile_id: String,
    session: Option<ProgrammerSession>,
    chip: Option<ChipSpec>,
    buffers: Option<DualBuffer>,
    read_source: String,
    write_source: String,
    image_rev: u64,
    last_backup: Option<Backup>,
    mock_seed: bool,
    /// Last read-boost state successfully applied to the connected XTW-5.
    read_boost_active: bool,
    /// Last write-boost state successfully applied to the connected XTW-5.
    write_boost_active: bool,
    /// Selected EZP2025 programming-speed index, applied on connect/configure.
    programmer_speed_index: u8,
    /// Per-channel chip selection and read/write buffers (XTW-5 SPI1/SPI2).
    channel_slots: [ChannelSlot; 2],
    /// Logical channel index whose state is currently mirrored in the fields above.
    active_channel: u8,
    /// Saved state for the programmer tabs other than the active one.
    saved_tabs: [WorkerTabState; PROGRAMMER_TAB_COUNT],
    active_tab: usize,
}

impl Worker {
    fn new(sink: EventSink, cancel_slot: Arc<Mutex<Option<CancelToken>>>) -> Self {
        let db = match ChipDatabase::bundled() {
            Ok(db) => Some(db),
            Err(err) => {
                sink(Event::Error {
                    title: "芯片数据库加载失败".into(),
                    message: err.to_string(),
                });
                None
            }
        };
        Self {
            sink,
            cancel_slot,
            db,
            transport: None,
            last_backend: None,
            connected_backend: None,
            connected_device_id: None,
            profile_id: "ch341a_3v3".into(),
            session: None,
            chip: None,
            buffers: None,
            read_source: "空白缓冲区 (0xFF)".into(),
            write_source: "空白缓冲区 (0xFF)".into(),
            image_rev: 0,
            last_backup: None,
            mock_seed: true,
            read_boost_active: false,
            write_boost_active: false,
            programmer_speed_index: 0,
            channel_slots: [ChannelSlot::default(), ChannelSlot::default()],
            active_channel: 0,
            saved_tabs: std::array::from_fn(|_| WorkerTabState::new()),
            active_tab: 0,
        }
    }

    fn emit(&self, event: Event) {
        (self.sink)(event);
    }

    fn log(&self, text: impl Into<String>) {
        self.emit(Event::Log(text.into()));
    }

    fn error(&self, title: &str, message: &str) {
        self.emit(Event::Error {
            title: title.into(),
            message: message.into(),
        });
        self.log(format!("{title}: {message}"));
    }

    fn event_channel(&self) -> u8 {
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_spi_channel_selection())
        {
            self.active_channel
        } else {
            0
        }
    }

    fn switch_channel_context(&mut self, channel: u8) -> bool {
        let target = channel.min(1);
        if target == self.active_channel {
            return false;
        }
        let old = usize::from(self.active_channel.min(1));
        {
            let slot = &mut self.channel_slots[old];
            slot.chip = self.chip.take();
            slot.buffers = self.buffers.take();
            slot.read_source = std::mem::take(&mut self.read_source);
            slot.write_source = std::mem::take(&mut self.write_source);
            slot.last_backup = self.last_backup.take();
        }
        self.active_channel = target;
        let slot = &mut self.channel_slots[usize::from(target)];
        self.chip = slot.chip.take();
        self.buffers = slot.buffers.take();
        self.read_source = std::mem::take(&mut slot.read_source);
        self.write_source = std::mem::take(&mut slot.write_source);
        self.last_backup = slot.last_backup.take();
        true
    }

    fn chip_for_channel(&self, channel: u8) -> Option<ChipSpec> {
        let channel = channel.min(1);
        if self.event_channel() == channel && self.active_channel == channel {
            self.chip.clone()
        } else {
            self.channel_slots[usize::from(channel)].chip.clone()
        }
    }

    fn emit_current_chip_event(&mut self) {
        let channel = self.event_channel();
        if let Some(chip) = self.chip.clone() {
            self.emit(Event::ChipSelected {
                channel,
                chip: ChipRow::from_chip(&chip),
            });
        } else {
            self.emit(Event::ChipCleared { channel });
        }
    }

    fn take_active_tab_state(&mut self) -> WorkerTabState {
        WorkerTabState {
            transport: self.transport.take(),
            last_backend: self.last_backend.take(),
            connected_backend: self.connected_backend.take(),
            connected_device_id: self.connected_device_id.take(),
            profile_id: std::mem::take(&mut self.profile_id),
            session: self.session.take(),
            chip: self.chip.take(),
            buffers: self.buffers.take(),
            read_source: std::mem::take(&mut self.read_source),
            write_source: std::mem::take(&mut self.write_source),
            image_rev: std::mem::replace(&mut self.image_rev, 0),
            last_backup: self.last_backup.take(),
            mock_seed: std::mem::replace(&mut self.mock_seed, true),
            read_boost_active: std::mem::replace(&mut self.read_boost_active, false),
            write_boost_active: std::mem::replace(&mut self.write_boost_active, false),
            programmer_speed_index: std::mem::replace(&mut self.programmer_speed_index, 0),
            channel_slots: std::mem::take(&mut self.channel_slots),
            active_channel: std::mem::replace(&mut self.active_channel, 0),
        }
    }

    fn install_active_tab_state(&mut self, state: WorkerTabState) {
        self.transport = state.transport;
        self.last_backend = state.last_backend;
        self.connected_backend = state.connected_backend;
        self.connected_device_id = state.connected_device_id;
        self.profile_id = state.profile_id;
        self.session = state.session;
        self.chip = state.chip;
        self.buffers = state.buffers;
        self.read_source = state.read_source;
        self.write_source = state.write_source;
        self.image_rev = state.image_rev;
        self.last_backup = state.last_backup;
        self.mock_seed = state.mock_seed;
        self.read_boost_active = state.read_boost_active;
        self.write_boost_active = state.write_boost_active;
        self.programmer_speed_index = state.programmer_speed_index;
        self.channel_slots = state.channel_slots;
        self.active_channel = state.active_channel;
    }

    fn cmd_switch_tab(&mut self, tab: usize) {
        if tab >= PROGRAMMER_TAB_COUNT || tab == self.active_tab {
            self.emit(Event::TabSwitched {
                tab: self.active_tab,
                connected: self.transport.is_some(),
            });
            return;
        }
        // A long device operation must not have its active context swapped out
        // from under it. The UI also disables tab switches while busy; this is
        // the worker-side safety net.
        if self
            .cancel_slot
            .lock()
            .ok()
            .is_some_and(|slot| slot.is_some())
        {
            self.emit(Event::TabSwitched {
                tab: self.active_tab,
                connected: self.transport.is_some(),
            });
            return;
        }
        let old_state = self.take_active_tab_state();
        let target_state = std::mem::replace(&mut self.saved_tabs[tab], WorkerTabState::new());
        self.saved_tabs[self.active_tab] = old_state;
        self.install_active_tab_state(target_state);
        self.active_tab = tab;
        if let Ok(mut slot) = self.cancel_slot.lock() {
            *slot = None;
        }
        self.emit(Event::TabSwitched {
            tab,
            connected: self.transport.is_some(),
        });
    }

    fn run(&mut self, rx: Receiver<Command>) {
        while let Ok(command) = rx.recv() {
            let _sleep_guard = SleepInhibitor::acquire();
            self.handle(command);
        }
        if let Some(session) = self.session.as_mut() {
            let _ = session.close();
        }
        for tab in &mut self.saved_tabs {
            if let Some(session) = tab.session.as_mut() {
                let _ = session.close();
            }
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::RefreshDevices { backend } => self.cmd_refresh_devices(backend),
            Command::Connect {
                mock,
                backend,
                profile_id,
                device,
                device_id,
            } => self.cmd_connect(mock, backend, profile_id, device, device_id),
            Command::AutoConnect { profile_id } => self.cmd_auto_connect(profile_id),
            Command::Disconnect => self.cmd_disconnect(),
            Command::SwitchTab { tab } => self.cmd_switch_tab(tab),
            Command::SetSpiSpeed { speed } => self.cmd_set_spi_speed(speed),
            Command::SetSpiMode { mode } => self.cmd_set_spi_mode(mode),
            Command::SetSpeedIndex { index } => self.cmd_set_speed_index(index),
            Command::SetXtwChannel { setting } => self.cmd_set_xtw_channel(setting),
            Command::SetXtw3Mode { mode } => self.cmd_set_xtw3_mode(mode),
            Command::RefreshXtw3Sockets => self.cmd_refresh_xtw3_sockets(),
            Command::RefreshXtw5Channels => self.cmd_refresh_xtw5_channels(),
            Command::SetXtwVcc { vcc } => self.cmd_set_xtw_vcc(vcc),
            Command::TrainSpi => self.cmd_train_spi(),
            Command::SetWriteBoost { enabled } => self.cmd_set_write_boost(enabled),
            Command::SetReadBoost { enabled } => self.cmd_set_read_boost(enabled),
            Command::FlashXtw5Firmware { path } => self.cmd_flash_xtw5_firmware(&path),
            Command::FlashXtw3Firmware { path } => self.cmd_flash_xtw3_firmware(&path),
            Command::ProductionCopy {
                source_channel,
                destination_channel,
            } => self.cmd_production_copy(source_channel, destination_channel),
            Command::UsbDeviceChanged {
                arrived,
                ch341a,
                xtw5,
                xtw100,
                ch347,
                xtw3,
                ezp2025,
            } => self.cmd_usb_device_changed(arrived, ch341a, xtw5, xtw100, ch347, xtw3, ezp2025),
            Command::SearchChips {
                query,
                family,
                limit,
            } => self.cmd_search(&query, family, limit),
            Command::SelectChip(id) => self.select_chip_by_id(id),
            Command::ResolveBufferShrink { keep_prefix } => {
                self.cmd_resolve_buffer_shrink(keep_prefix)
            }
            Command::DetectChip => self.cmd_detect_chip(),
            Command::DetectNor => self.cmd_detect(ChipFamily::SpiNor),
            Command::DetectNand => self.cmd_detect(ChipFamily::SpiNand),
            Command::ProbeI2c => self.cmd_probe_i2c(),
            Command::ProbePresence => self.cmd_probe_presence(),
            Command::Read { range } => self.cmd_read(range),
            Command::ReadSecurityRegister { index } => self.cmd_read_security_register(index),
            Command::WriteSecurityRegister { index, data } => {
                self.cmd_write_security_register(index, &data)
            }
            Command::EraseSecurityRegister { index } => self.cmd_erase_security_register(index),
            Command::LoadFile { path, offset } => self.cmd_load_file(&path, offset),
            Command::LoadFileAtOffset {
                path,
                offset,
                insert,
            } => self.cmd_load_file_at_offset(&path, offset, insert),
            Command::SaveFile {
                path,
                range,
                source,
                full_length_ff,
            } => self.cmd_save_file(&path, range, source, full_length_ff),
            Command::CopyReadToWrite => self.cmd_copy_read_to_write(),
            Command::WriteBuffer {
                region,
                offset,
                data,
            } => self.cmd_write_buffer(region, offset, &data),
            Command::PasteBuffer {
                region,
                offset,
                data,
                insert,
            } => self.cmd_paste_buffer(region, offset, &data, insert),
            Command::FillBuffer {
                region,
                range,
                pattern,
                seed,
            } => self.cmd_fill_buffer(region, range, pattern, seed),
            Command::WriteSerialNumber { offset, value } => {
                self.cmd_write_serial_number(offset, value)
            }
            Command::ReadChipId => self.cmd_read_chip_id(),
            Command::ReadFuse { kind, length } => self.cmd_read_fuse(kind, length),
            Command::WriteFuse { data } => self.cmd_write_fuse_lock("写入熔丝", Some(&data), None),
            Command::WriteLock { data } => {
                self.cmd_write_fuse_lock("写入加密位", None, Some(&data))
            }
            Command::WriteFuseLock { fuse, lock } => {
                let label = if fuse.is_some() && lock.is_some() {
                    "写入熔丝/加密位"
                } else if fuse.is_some() {
                    "写入熔丝"
                } else {
                    "写入加密位"
                };
                self.cmd_write_fuse_lock(label, fuse.as_deref(), lock.as_deref())
            }
            Command::Verify { range, fast_verify } => self.cmd_verify(range, fast_verify),
            Command::VerifyChipId => self.cmd_verify_chip_id(),
            Command::BlankCheck { range } => self.cmd_blank_check(range),
            Command::PatternCheck { range, pattern } => self.cmd_pattern_check(range, pattern),
            Command::PatternFill {
                range,
                pattern,
                verify,
                fast_verify,
            } => self.cmd_pattern_fill(range, pattern, verify, fast_verify),
            Command::ConfirmRequest {
                action,
                range,
                preserve_outside,
                verify,
                differential,
                skip_blank,
            } => self.cmd_confirm_request(
                action,
                range,
                preserve_outside,
                verify,
                differential,
                skip_blank,
            ),
            Command::Write {
                range,
                verify,
                differential,
                skip_blank,
                fast_verify,
            } => self.cmd_write(range, verify, differential, skip_blank, fast_verify),
            Command::Erase {
                range,
                verify,
                preserve_outside,
                skip_blank,
            } => self.cmd_erase(range, verify, preserve_outside, skip_blank),
            Command::ReadSfdp => self.cmd_read_sfdp(),
            Command::ScanBadBlocks => self.cmd_scan_bad_blocks(),
            Command::Benchmark => self.cmd_benchmark(),
        }
    }

    fn cmd_refresh_devices(&mut self, backend: DriverBackend) {
        self.last_backend = Some(backend);
        match omniprog_transport::list_devices_with(backend) {
            Ok(devices) => {
                // Drop only tabs whose recorded physical device is gone. Other
                // devices of the same model/backend remain connected.
                for tab in &mut self.saved_tabs {
                    if tab.transport == Some(Transport::Real)
                        && tab.connected_backend == Some(backend)
                        && !device_still_present(tab.connected_device_id.as_deref(), &devices)
                    {
                        tab.clear_session();
                    }
                }
                if self.transport == Some(Transport::Real)
                    && self.connected_backend == Some(backend)
                    && !device_still_present(self.connected_device_id.as_deref(), &devices)
                {
                    self.clear_session();
                    self.emit(Event::Disconnected);
                    self.log("当前连接的编程器已不在线，已断开连接");
                }
                self.emit(Event::Devices(format_device_entries(devices)));
            }
            Err(err) => self.error("枚举设备失败", &err.to_string()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn cmd_usb_device_changed(
        &mut self,
        arrived: bool,
        ch341a: bool,
        xtw5: bool,
        xtw100: bool,
        ch347: bool,
        xtw3: bool,
        ezp2025: bool,
    ) {
        let backend_affected = |backend: DriverBackend| {
            if xtw5 {
                matches!(backend, DriverBackend::Xtw5)
            } else if xtw100 {
                matches!(backend, DriverBackend::Xtw100 | DriverBackend::MinproI)
            } else if ch347 {
                matches!(backend, DriverBackend::Ch347)
            } else if xtw3 {
                matches!(backend, DriverBackend::Xtw3)
            } else if ezp2025 {
                matches!(backend, DriverBackend::Ezp2025)
            } else if ch341a {
                matches!(
                    backend,
                    DriverBackend::WinUsb | DriverBackend::Libusb | DriverBackend::Wch
                )
            } else {
                false
            }
        };
        if arrived {
            // Let the driver finish publishing the new device interface
            // before enumerating. USB mass-storage volumes take longer to
            // mount a drive letter than raw USB device interfaces.
            if self.last_backend.is_some_and(backend_affected) {
                thread::sleep(Duration::from_millis(if xtw3 { 900 } else { 250 }));
                if let Some(backend) = self.last_backend {
                    self.cmd_refresh_devices(backend);
                }
            }
            return;
        }
        // Cache one fresh enumeration per backend for this notification so
        // every tab can be matched against its recorded device identity.
        let mut probed: Vec<(DriverBackend, Option<Vec<omniprog_transport::DeviceEntry>>)> =
            Vec::new();
        let mut still_present = |backend: DriverBackend, device_id: Option<&str>| -> bool {
            // XTW-3 is a mass-storage device whose drive letter can briefly
            // linger after USB removal, so tear it down directly.
            if xtw3 {
                return false;
            }
            let index = match probed.iter().position(|(cached, _)| *cached == backend) {
                Some(index) => index,
                None => {
                    let devices = omniprog_transport::list_devices_with(backend).ok();
                    probed.push((backend, devices));
                    probed.len() - 1
                }
            };
            probed[index]
                .1
                .as_deref()
                .is_some_and(|devices| device_still_present(device_id, devices))
        };
        for tab in &mut self.saved_tabs {
            if tab.transport != Some(Transport::Real)
                || !tab.connected_backend.is_some_and(backend_affected)
            {
                continue;
            }
            let present = tab
                .connected_backend
                .is_some_and(|backend| still_present(backend, tab.connected_device_id.as_deref()));
            if !present {
                tab.clear_session();
            }
        }
        if self.transport == Some(Transport::Real)
            && self.connected_backend.is_some_and(backend_affected)
        {
            // A firmware-update reset or USB re-enumeration can queue a
            // removal notification that arrives after the device is already
            // back. Only tear down the session if its device is really gone.
            let present = self
                .connected_backend
                .is_some_and(|backend| still_present(backend, self.connected_device_id.as_deref()));
            if present {
                if let Some(backend) = self.connected_backend {
                    self.cmd_refresh_devices(backend);
                }
                return;
            }
            // Release the old handle promptly; some drivers (WCH WDM in
            // particular) leave the device interface unusable after a
            // surprise removal while a handle is still open.
            self.clear_session();
            self.emit(Event::Disconnected);
            self.log("检测到编程器已拔出，已断开连接");
        }
    }

    fn clear_session(&mut self) {
        if let Some(mut session) = self.session.take() {
            let _ = session.close();
        }
        self.transport = None;
        self.connected_backend = None;
        self.connected_device_id = None;
        self.read_boost_active = false;
        self.write_boost_active = false;
        if let Ok(mut slot) = self.cancel_slot.lock() {
            *slot = None;
        }
    }

    fn cmd_disconnect(&mut self) {
        self.clear_session();
        self.emit(Event::Disconnected);
        self.log("已断开编程器");
    }

    fn cmd_set_spi_speed(&mut self, speed: SpiSpeed) {
        let result = if !matches!(
            self.connected_backend,
            Some(DriverBackend::Xtw5 | DriverBackend::Xtw100 | DriverBackend::Ch347)
        ) {
            Err("当前连接的编程器不支持修改 SPI 速率".to_string())
        } else {
            match self.session.as_mut() {
                None => Err("编程器会话尚未建立".to_string()),
                Some(session) if !session.supports_spi_speed() => {
                    Err("当前编程器不支持修改 SPI 速率".to_string())
                }
                Some(session) => session.set_spi_speed(speed).map_err(|err| match err {
                    // The firmware's own refusal of a step; the 1.1.1 hint
                    // would only mislead here.
                    Error::Unsupported(message) => message,
                    other if self.connected_backend == Some(DriverBackend::Xtw5) => {
                        format!("{other}（XTW-5 旧版 1.1.1 固件未实现 0x3A SPI 速率命令）")
                    }
                    other => other.to_string(),
                }),
            }
        };
        let label = match self.connected_backend {
            Some(DriverBackend::Xtw100) => "XTW100",
            Some(DriverBackend::Ch347) => "CH347",
            _ => "XTW-5",
        };
        match result {
            Ok(()) => {
                self.log(format!("{label} SPI 速率已设置为 {}: 成功", speed.label()));
                self.emit(Event::SpiSpeedApplied { speed, ok: true });
            }
            Err(message) => {
                self.error("修改SPI速率失败", &message);
                self.emit(Event::SpiSpeedApplied { speed, ok: false });
            }
        }
    }

    fn cmd_set_spi_mode(&mut self, mode: SpiMode) {
        let result = match self.session.as_mut() {
            None => Err("编程器会话尚未建立".to_string()),
            Some(session) if !session.supports_spi_mode() => {
                Err("当前编程器不支持 SPI 模式选择".to_string())
            }
            Some(session) => session.set_spi_mode(mode).map_err(|err| err.to_string()),
        };
        let label = match self.connected_backend {
            Some(DriverBackend::Ch347) => "CH347".to_string(),
            _ => self
                .session
                .as_ref()
                .map(|session| session.info().name.clone())
                .unwrap_or_else(|| "编程器".into()),
        };
        match result {
            Ok(()) => {
                self.log(format!(
                    "{label} SPI 模式已设置为 {}（CPOL={}, CPHA={}）: 成功",
                    mode.label(),
                    u8::from(mode.cpol()),
                    u8::from(mode.cpha())
                ));
                self.emit(Event::SpiModeApplied { mode, ok: true });
            }
            Err(message) => {
                self.error("设置SPI模式失败", &message);
                self.emit(Event::SpiModeApplied { mode, ok: false });
            }
        }
    }

    fn apply_programmer_speed(&mut self) {
        let index = self.programmer_speed_index;
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if !session.supports_speed_index() {
            return;
        }
        let label = session
            .speed_index_labels()
            .get(index as usize)
            .copied()
            .unwrap_or("?");
        match session.set_speed_index(index) {
            Ok(()) => self.log(format!("EZP2025 编程速度已应用: {label}（索引 {index}）")),
            Err(err) => self.error("设置编程速度失败", &err.to_string()),
        }
    }

    fn cmd_set_speed_index(&mut self, index: u8) {
        if index >= 8 {
            self.error("设置编程速度失败", &format!("索引 {index} 超出 0..7"));
            return;
        }
        self.programmer_speed_index = index;
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_speed_index())
        {
            self.apply_programmer_speed();
        } else {
            self.log(format!("已选择 EZP2025 编程速度索引 {index}，连接后应用"));
        }
    }

    fn cmd_set_xtw3_mode(&mut self, mode: SocketMode) {
        let result = if self.connected_backend != Some(DriverBackend::Xtw3) {
            Err("当前连接的编程器不是 XTW-3".to_string())
        } else {
            match self.session.as_mut() {
                None => Err("编程器会话尚未建立".to_string()),
                Some(session) if !session.supports_socket_mode() => {
                    Err("当前编程器不支持 XTW-3 烧录模式选择".to_string())
                }
                Some(session) => session.set_socket_mode(mode).map_err(|err| err.to_string()),
            }
        };
        let state = self
            .session
            .as_ref()
            .and_then(|session| session.socket_state());
        match result {
            Ok(()) => {
                self.log(format!(
                    "XTW-3 烧录模式已切换为 {}（一拖二模式对 CH1/CH2 发送同一通道广播，普通模式使用 CH1）",
                    mode.label()
                ));
                self.emit(Event::Xtw3ModeApplied {
                    mode,
                    state,
                    ok: true,
                });
            }
            Err(message) => {
                self.error("切换 XTW-3 烧录模式失败", &message);
                self.emit(Event::Xtw3ModeApplied {
                    mode,
                    state,
                    ok: false,
                });
            }
        }
    }

    fn cmd_refresh_xtw3_sockets(&mut self) {
        if self.connected_backend != Some(DriverBackend::Xtw3) {
            self.error("XTW-3 通道检测失败", "当前连接的编程器不是 XTW-3");
            return;
        }
        let chip = self.chip.clone();
        let result = match self.session.as_mut() {
            None => Err(Error::Usb("编程器会话尚未建立".into())),
            Some(session) if !session.supports_socket_mode() => Err(Error::Unsupported(
                "当前编程器不支持 XTW-3 通道状态查询".into(),
            )),
            Some(session) => session.refresh_socket_status(chip.as_ref()),
        };
        match result {
            Ok(state) if state.presence_known => {
                let ch1 = if state.available[0] {
                    "有芯片"
                } else {
                    "无芯片"
                };
                let ch2 = if state.available[1] {
                    "有芯片"
                } else {
                    "无芯片"
                };
                self.log(format!(
                    "XTW-3 通道检测（{}，芯片类型按所选型号或默认 25 FLASH）: CH1 {}，CH2 {}",
                    state.mode.label(),
                    ch1,
                    ch2
                ));
                if state.mode == SocketMode::Dual && state.available != [true, true] {
                    self.log("提示: 一拖二模式需要 CH1 与 CH2 均检测到芯片，否则操作会被拒绝");
                }
                self.emit(Event::Xtw3SocketStatus { state });
            }
            Ok(state) => {
                self.log(format!(
                    "XTW-3 通道检测: 设备未返回 0x38 双通道状态（可能未放入芯片或固件不返回该查询）；当前模式 {}",
                    state.mode.label()
                ));
                self.emit(Event::Xtw3SocketStatus { state });
            }
            Err(err) => {
                self.error("XTW-3 通道检测失败", &err.to_string());
            }
        }
    }

    fn cmd_refresh_xtw5_channels(&mut self) {
        if self.connected_backend != Some(DriverBackend::Xtw5) {
            self.error("XTW-5 通道检测失败", "当前连接的编程器不是 XTW-5");
            return;
        }
        let chip = self.chip.clone();
        let result = match self.session.as_mut() {
            None => Err(Error::Usb("编程器会话尚未建立".into())),
            Some(session) if !session.supports_spi_channel_selection() => Err(Error::Unsupported(
                "当前编程器不支持 XTW-5 通道状态查询".into(),
            )),
            Some(session) => session.refresh_spi_channel_presence(chip.as_ref()),
        };
        match result {
            Ok(Some(state)) => {
                let previous_active = self.active_channel;
                let switched =
                    state.active != previous_active && self.switch_channel_context(state.active);
                let boost_capable = state.boost_capable;
                let write_boost_supported = self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.supports_write_boost())
                    && boost_capable;
                let read_boost_supported = self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.supports_read_boost())
                    && boost_capable;
                self.log(format!(
                    "XTW-5 通道检测（0x38，芯片类型按所选型号或默认 SPI NOR）: CH1 {}，CH2 {}，当前活动 {}",
                    if state.available[0] {
                        "有芯片"
                    } else {
                        "无芯片"
                    },
                    if state.available[1] {
                        "有芯片"
                    } else {
                        "无芯片"
                    },
                    spi_channel_label(state.active)
                ));
                if !boost_capable {
                    self.read_boost_active = false;
                    self.write_boost_active = false;
                }
                self.emit(Event::XtwChannelApplied {
                    setting: state.setting,
                    active: state.active,
                    available: state.available,
                    boost_capable,
                    read_boost_supported,
                    write_boost_supported,
                    ok: true,
                });
                if switched {
                    self.emit_current_chip_event();
                    if self.buffers.is_some() {
                        self.emit_buffer();
                    }
                }
            }
            Ok(None) => {
                self.log(
                    "XTW-5 通道检测: 设备返回 0x38 通用应答（未检测到芯片、两通道 ID 不一致或固件不支持）；保留 0x31 检测状态",
                );
            }
            Err(err) => {
                self.error("XTW-5 通道检测失败", &err.to_string());
            }
        }
    }

    fn channel_boost_block_message(session: &ProgrammerSession, action: &str) -> Option<String> {
        let state: SpiChannelState = session.spi_channel_state()?;
        (!state.boost_capable).then(|| {
            format!(
                "当前为 XTW-5 {}，SPI2 固定最高 18 MHz，不支持{action}（仅通道 0/SPI1 支持）",
                spi_channel_label(state.active)
            )
        })
    }

    fn cmd_set_xtw_channel(&mut self, setting: SpiChannelSetting) {
        let result = if self.connected_backend != Some(DriverBackend::Xtw5) {
            Err("当前连接的编程器不是 XTW-5".to_string())
        } else {
            match self.session.as_mut() {
                None => Err("编程器会话尚未建立".to_string()),
                Some(session) if !session.supports_spi_channel_selection() => {
                    Err("当前编程器不支持 SPI 通道选择".to_string())
                }
                Some(session) => session
                    .set_spi_channel(setting)
                    .map_err(|err| err.to_string()),
            }
        };
        let state = self
            .session
            .as_ref()
            .and_then(|session| session.spi_channel_state());
        let active = state.map(|state| state.active).unwrap_or(0);
        let available = state.map(|state| state.available).unwrap_or([false; 2]);
        let boost_capable = state.is_none_or(|state| state.boost_capable);
        let write_boost_supported = self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_write_boost())
            && boost_capable;
        let read_boost_supported = self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_read_boost())
            && boost_capable;
        match result {
            Ok(()) => {
                let switched = self.switch_channel_context(active);
                self.log(format!(
                    "XTW-5 SPI 通道已切换为 {}（当前活动：{}，检测标志：通道0={}，通道1={}）",
                    setting.label(),
                    spi_channel_label(active),
                    if available[0] { "有芯片" } else { "无" },
                    if available[1] { "有芯片" } else { "无" }
                ));
                if switched {
                    if let Some(chip) = self.chip.clone() {
                        self.log(format!(
                            "{} 已加载芯片配置: {}（独立芯片型号与读写缓冲区）",
                            spi_channel_label(active),
                            chip.name
                        ));
                    } else {
                        self.log(format!(
                            "{} 当前尚未选择芯片（可独立检测或手动选择型号）",
                            spi_channel_label(active)
                        ));
                    }
                }
                if let SpiChannelSetting::Fixed(channel) = setting
                    && !available[usize::from(channel)]
                {
                    self.log(format!(
                        "提示: 0x31 检测标志显示 {} 当前未检测到芯片；仍按显式选择继续",
                        spi_channel_label(channel)
                    ));
                }
                if !boost_capable {
                    self.read_boost_active = false;
                    self.write_boost_active = false;
                    self.log(
                        "提示: 通道 1（SPI2）固定最高 18 MHz，读取翻倍/写入翻倍仅对通道 0（SPI1）有效，已关闭并禁用翻倍选项",
                    );
                }
                self.emit(Event::XtwChannelApplied {
                    setting,
                    active,
                    available,
                    boost_capable,
                    read_boost_supported,
                    write_boost_supported,
                    ok: true,
                });
                if switched {
                    self.emit_current_chip_event();
                    if self.buffers.is_some() {
                        self.emit_buffer();
                    }
                }
            }
            Err(message) => {
                self.error("切换XTW-5 SPI通道失败", &message);
                self.emit(Event::XtwChannelApplied {
                    setting,
                    active,
                    available,
                    boost_capable,
                    read_boost_supported,
                    write_boost_supported,
                    ok: false,
                });
            }
        }
    }

    fn cmd_train_spi(&mut self) {
        let Some(chip) = self.chip.clone() else {
            self.error("SPI训练失败", "尚未选择芯片");
            self.emit(Event::SpiTrainingFailed);
            return;
        };
        let supports_speed = self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_spi_training());
        let supports_index = self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_spi_speed_index_training());
        let supported = matches!(
            self.connected_backend,
            Some(
                DriverBackend::Xtw5
                    | DriverBackend::Xtw100
                    | DriverBackend::Ch347
                    | DriverBackend::Ezp2025
            )
        ) && (supports_speed || supports_index);
        if !supported {
            self.error(
                "SPI训练失败",
                "当前连接的编程器不支持 SPI 自动训练（仅 XTW-5 / XTW100 / CH347 / EZP2025）",
            );
            self.emit(Event::SpiTrainingFailed);
            return;
        }
        if !self.begin_operation("SPI自动训练") {
            self.emit(Event::SpiTrainingFailed);
            return;
        }
        let started = Instant::now();
        let sink: EventSink = Arc::clone(&self.sink);
        let mut log = move |line: String| (sink)(Event::Log(line));
        let mut progress = progress_callback(Arc::clone(&self.sink), &chip);
        let result = {
            let session = self.session.as_mut().unwrap();
            if supports_index {
                session
                    .train_spi_speed_index(&chip, &mut log, &mut progress)
                    .map(TrainingOutcome::SpeedIndex)
            } else {
                session
                    .train_spi_speed(&chip, &mut log, &mut progress)
                    .map(TrainingOutcome::Speed)
            }
        };
        self.clear_cancel();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(TrainingOutcome::Speed(outcome)) => {
                self.read_boost_active = outcome.best_read_boost;
                let mut lines = vec![format!(
                    "参考段: 0x{:X} - 0x{:X}，CRC32=0x{:08X}",
                    outcome.reference_offset,
                    outcome.reference_offset + outcome.reference_len,
                    outcome.reference_crc32
                )];
                for attempt in &outcome.attempts {
                    let status = if attempt.passed { "通过" } else { "失败" };
                    let detail = attempt
                        .error
                        .as_deref()
                        .map(|err| format!("，{err}"))
                        .unwrap_or_default();
                    let boost_clock = if attempt.speed == SpiSpeed::Mhz30 {
                        "60 MHz"
                    } else {
                        "36 MHz"
                    };
                    let label = if attempt.read_boost {
                        format!("{boost_clock}（{} + 读取翻倍）", attempt.speed.label())
                    } else {
                        attempt.speed.label().to_string()
                    };
                    lines.push(format!(
                        "{label}: {status}（{}/{} 次一致{detail}）",
                        attempt.matched_reads, attempt.total_reads
                    ));
                }
                if let Some(state) = self
                    .session
                    .as_ref()
                    .and_then(|session| session.spi_channel_state())
                    && !state.boost_capable
                {
                    lines.push(format!(
                        "{} 固定最高 18 MHz，不支持读取翻倍/写入翻倍（仅通道 0/SPI1 支持）",
                        spi_channel_label(state.active)
                    ));
                }
                let boost_clock = if outcome.best_speed == SpiSpeed::Mhz30 {
                    "60 MHz"
                } else {
                    "36 MHz"
                };
                let suggestion = if outcome.best_read_boost {
                    format!("{} + 读取翻倍（{boost_clock}）", outcome.best_speed.label())
                } else {
                    outcome.best_speed.label().to_string()
                };
                if outcome.best_read_boost {
                    lines.push(format!(
                        "最高稳定配置: {} + 读取翻倍（{boost_clock}）（已自动选择）",
                        outcome.best_speed.label()
                    ));
                } else {
                    lines.push(format!(
                        "最高稳定速率: {}（已自动选择）",
                        outcome.best_speed.label()
                    ));
                }
                self.log(format!("SPI 训练结果建议: 使用 {suggestion}（已自动选择）"));
                self.emit(Event::SpiTrainingFinished {
                    speed: outcome.best_speed,
                    read_boost: outcome.best_read_boost,
                });
                self.emit(Event::OperationFinished {
                    ok: true,
                    title: "SPI训练完成".into(),
                    lines,
                    error: None,
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
            Ok(TrainingOutcome::SpeedIndex(outcome)) => {
                self.programmer_speed_index = outcome.best_index;
                let mut lines = vec![format!(
                    "参考段: 0x{:X} - 0x{:X}，CRC32=0x{:08X}",
                    outcome.reference_offset,
                    outcome.reference_offset + outcome.reference_len,
                    outcome.reference_crc32
                )];
                for attempt in &outcome.attempts {
                    let status = if attempt.passed { "通过" } else { "失败" };
                    let detail = attempt
                        .error
                        .as_deref()
                        .map(|err| format!("，{err}"))
                        .unwrap_or_default();
                    lines.push(format!(
                        "{}: {status}（{}/{} 次一致{detail}）",
                        attempt.label, attempt.matched_reads, attempt.total_reads
                    ));
                }
                lines.push(format!(
                    "最高稳定速率: {}（已自动选择）",
                    outcome.best_label
                ));
                self.log(format!(
                    "SPI 训练结果建议: 使用 {}（已自动选择）",
                    outcome.best_label
                ));
                self.emit(Event::SpeedIndexTrainingFinished {
                    index: outcome.best_index,
                });
                self.emit(Event::OperationFinished {
                    ok: true,
                    title: "SPI训练完成".into(),
                    lines,
                    error: None,
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
            Err(err) => {
                let message = err.to_string();
                self.log(format!("SPI 训练失败: {message}"));
                self.emit(Event::SpiTrainingFailed);
                self.emit(Event::OperationFinished {
                    ok: false,
                    title: "SPI训练失败".into(),
                    lines: vec![format!("错误: {message}")],
                    error: Some(message),
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
        }
    }

    fn cmd_set_xtw_vcc(&mut self, vcc: Option<SpiVcc>) {
        let result = if self.connected_backend != Some(DriverBackend::Xtw5) {
            Err("当前连接的编程器不是 XTW-5".to_string())
        } else {
            let chip = self.chip.clone();
            match self.session.as_mut() {
                None => Err("编程器会话尚未建立".to_string()),
                Some(session) if !session.supports_vcc_override() => {
                    Err("当前编程器不支持 SPI VCC 覆盖".to_string())
                }
                Some(session) => session
                    .set_vcc_override(chip.as_ref(), vcc)
                    .map_err(|err| err.to_string()),
            }
        };
        match result {
            Ok(()) => {
                let label = vcc.map(SpiVcc::label).unwrap_or("自动（跟随芯片）");
                let suffix = if self.chip.is_some() {
                    "（已通过 0x39 下发）"
                } else {
                    "（选择芯片后首次配置时生效）"
                };
                self.log(format!("XTW-5 SPI VCC 覆盖: {label}{suffix}"));
                self.emit(Event::XtwVccApplied { vcc, ok: true });
            }
            Err(message) => {
                self.error("设置 SPI VCC 失败", &message);
                self.emit(Event::XtwVccApplied { vcc, ok: false });
            }
        }
    }

    fn cmd_set_write_boost(&mut self, enabled: bool) {
        let backend = self.connected_backend;
        let result = match backend {
            Some(DriverBackend::Xtw5) => match self.session.as_mut() {
                None => Err("编程器会话尚未建立".to_string()),
                Some(session) if !session.supports_write_boost() => Err(
                    "当前 XTW-5 固件不支持写入翻倍（需要带 .8B/.8S/.8R/.8C/.8K/.8P 标记的 v14+ 固件）"
                        .to_string(),
                ),
                Some(session) => {
                    if enabled
                        && let Some(message) =
                            Self::channel_boost_block_message(session, "写入翻倍")
                    {
                        Err(message)
                    } else {
                        session
                            .set_write_boost(enabled)
                            .map_err(|err| err.to_string())
                    }
                }
            },
            Some(DriverBackend::Ch347) => match self.session.as_mut() {
                None => Err("编程器会话尚未建立".to_string()),
                Some(session) if !session.supports_write_boost() => {
                    Err("当前 CH347 后端不支持写入翻倍".to_string())
                }
                Some(session) => session
                    .set_write_boost(enabled)
                    .map_err(|err| err.to_string()),
            },
            _ => Err("当前连接的编程器不支持写入翻倍".to_string()),
        };
        match result {
            Ok(()) => {
                self.write_boost_active = enabled;
                let label = if backend == Some(DriverBackend::Ch347) {
                    "CH347"
                } else {
                    "XTW-5"
                };
                self.log(format!(
                    "{label} 写入 SPI 翻倍: {}",
                    if enabled { "开启" } else { "关闭" }
                ));
                self.emit(Event::WriteBoostApplied { enabled, ok: true });
            }
            Err(message) => {
                self.error("设置写入翻倍失败", &message);
                self.emit(Event::WriteBoostApplied { enabled, ok: false });
            }
        }
    }

    fn cmd_set_read_boost(&mut self, enabled: bool) {
        let backend = self.connected_backend;
        let result = match backend {
            Some(DriverBackend::Xtw5) => match self.session.as_mut() {
                None => Err("编程器会话尚未建立".to_string()),
                Some(session) if !session.supports_read_boost() => Err(
                    "当前 XTW-5 固件不支持读取翻倍（需要带 .8R/.8C/.8K/.8P 标记的 v16+ 固件）"
                        .to_string(),
                ),
                Some(session) => {
                    if enabled
                        && let Some(message) =
                            Self::channel_boost_block_message(session, "读取翻倍")
                    {
                        Err(message)
                    } else {
                        session
                            .set_read_boost(enabled)
                            .map_err(|err| err.to_string())
                    }
                }
            },
            Some(DriverBackend::Ch347) => match self.session.as_mut() {
                None => Err("编程器会话尚未建立".to_string()),
                Some(session) if !session.supports_read_boost() => {
                    Err("当前 CH347 后端不支持读取翻倍".to_string())
                }
                Some(session) => session
                    .set_read_boost(enabled)
                    .map_err(|err| err.to_string()),
            },
            _ => Err("当前连接的编程器不支持读取翻倍".to_string()),
        };
        match result {
            Ok(()) => {
                self.read_boost_active = enabled;
                let label = if backend == Some(DriverBackend::Ch347) {
                    "CH347"
                } else {
                    "XTW-5"
                };
                self.log(format!(
                    "{label} 读取 SPI 翻倍: {}",
                    if enabled { "开启" } else { "关闭" }
                ));
                self.emit(Event::ReadBoostApplied { enabled, ok: true });
            }
            Err(message) => {
                self.error("设置读取翻倍失败", &message);
                self.emit(Event::ReadBoostApplied { enabled, ok: false });
            }
        }
    }

    fn cmd_production_copy(&mut self, source_channel: u8, destination_channel: u8) {
        if self.connected_backend != Some(DriverBackend::Xtw5) {
            self.error("片内复制失败", "当前连接的编程器不是 XTW-5");
            return;
        }
        if source_channel > 1 || destination_channel > 1 {
            self.error("片内复制失败", "XTW-5 SPI 通道无效（仅支持 0/1）");
            return;
        }
        if source_channel == destination_channel {
            self.error("片内复制失败", "复制源通道与目标通道不能相同");
            return;
        }
        if !self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_spi_channel_selection())
        {
            self.error("片内复制失败", "当前编程器/固件不支持显式 SPI 通道选择");
            return;
        }
        let Some(source_chip) = self.chip_for_channel(source_channel) else {
            self.error(
                "片内复制失败",
                &format!(
                    "{} 尚未选择芯片（请先切换到该通道检测或选择芯片型号）",
                    spi_channel_label(source_channel)
                ),
            );
            return;
        };
        let Some(destination_chip) = self.chip_for_channel(destination_channel) else {
            self.error(
                "片内复制失败",
                &format!(
                    "{} 尚未选择芯片（请先切换到该通道检测或选择芯片型号）",
                    spi_channel_label(destination_channel)
                ),
            );
            return;
        };
        if !matches!(source_chip.geometry, ChipGeometry::SpiNor { .. })
            || !matches!(destination_chip.geometry, ChipGeometry::SpiNor { .. })
        {
            self.error("片内复制失败", "量产（片内复制）目前仅支持 SPI NOR 芯片");
            return;
        }
        if source_chip.size_bytes != destination_chip.size_bytes {
            self.error(
                "片内复制失败",
                &format!(
                    "量产复制要求源芯片与目标芯片容量一致：源 {}（{}），目标 {}（{}）",
                    source_chip.name,
                    fmt_size(source_chip.size_bytes),
                    destination_chip.name,
                    fmt_size(destination_chip.size_bytes)
                ),
            );
            return;
        }
        if !self.begin_operation("量产复制") {
            return;
        }
        // Boost flags are RAM-only and SPI1-only; core copy switches channels
        // (which clears them for SPI2) and restores the user's prior channel.
        // Preserve an active channel-0 boost configuration across the copy.
        let boost_restorable = self
            .session
            .as_ref()
            .and_then(|session| session.spi_channel_state())
            .is_some_and(|state| state.boost_capable && state.active == 0);
        let restore_read_boost = boost_restorable && self.read_boost_active;
        let restore_write_boost = boost_restorable && self.write_boost_active;
        self.log(format!(
            "量产复制开始: {} [{}] → {} [{}]，整片 0x0 - 0x{:X}（{} 字节），目标使用基线差分 RMW",
            spi_channel_label(source_channel),
            source_chip.name,
            spi_channel_label(destination_channel),
            destination_chip.name,
            destination_chip.size_bytes,
            destination_chip.size_bytes
        ));
        let mut progress = progress_callback(Arc::clone(&self.sink), &destination_chip);
        let outcome = {
            let session = self.session.as_mut().unwrap();
            session.production_copy(
                &source_chip,
                &destination_chip,
                source_channel,
                destination_channel,
                true,
                &mut progress,
            )
        };

        let mut restore_errors = Vec::new();
        if let Some(session) = self.session.as_mut() {
            if restore_read_boost && session.supports_read_boost() {
                match session.set_read_boost(true) {
                    Ok(()) => self.read_boost_active = true,
                    Err(err) => {
                        self.read_boost_active = false;
                        restore_errors.push(format!("恢复读取翻倍失败: {err}"));
                    }
                }
            } else {
                self.read_boost_active = false;
            }
            if restore_write_boost && session.supports_write_boost() {
                match session.set_write_boost(true) {
                    Ok(()) => self.write_boost_active = true,
                    Err(err) => {
                        self.write_boost_active = false;
                        restore_errors.push(format!("恢复写入翻倍失败: {err}"));
                    }
                }
            } else {
                self.write_boost_active = false;
            }
        }
        for error in restore_errors {
            self.log(format!("量产复制后{error}"));
        }
        self.finish_operation("片内复制完成", "片内复制失败", outcome);
    }

    fn cmd_flash_xtw5_firmware(&mut self, path: &Path) {
        if self.transport == Some(Transport::Mock)
            || self
                .connected_backend
                .is_some_and(|backend| backend != DriverBackend::Xtw5)
        {
            let message = "当前连接的编程器不是 XTW-5，无法执行 XTW-5 固件更新".to_string();
            self.emit(Event::OperationFinished {
                ok: false,
                title: "XTW-5 固件更新失败".into(),
                lines: vec![message.clone()],
                error: Some(message),
                has_backup: false,
                elapsed_ms: 0,
                rate_bytes_per_sec: None,
            });
            return;
        }

        // Release the currently open XTW-5 handle before the raw BOOT flow
        // opens the interface itself.
        self.clear_session();
        self.emit(Event::OperationStarted {
            label: "XTW-5 固件更新".into(),
        });
        self.log(format!("XTW-5 固件更新: {}", path.display()));
        let started = Instant::now();
        let result = {
            let mut on_progress = |progress: omniprog_transport::FirmwareFlashProgress| {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let rate = if elapsed_ms > 0 && progress.done > 0 {
                    Some((progress.done as f64 * 1024.0 * 1000.0) / elapsed_ms as f64)
                } else {
                    None
                };
                let eta_ms = match progress.phase {
                    FirmwareFlashPhase::Writing => {
                        if progress.done >= progress.total {
                            Some(0)
                        } else if progress.done > 0 && elapsed_ms > 0 {
                            let remaining = (progress.total - progress.done) as f64;
                            Some(
                                (remaining * elapsed_ms as f64 / progress.done as f64).round()
                                    as u64,
                            )
                        } else {
                            None
                        }
                    }
                    FirmwareFlashPhase::Verifying | FirmwareFlashPhase::WaitingForDevice => Some(0),
                };
                let message = match progress.phase {
                    FirmwareFlashPhase::Writing => {
                        format!("{}/{} 块", progress.done, progress.total)
                    }
                    FirmwareFlashPhase::Verifying => {
                        if progress.done > 0 {
                            "校验通过".into()
                        } else {
                            "校验中".into()
                        }
                    }
                    FirmwareFlashPhase::WaitingForDevice => {
                        if progress.done > 0 {
                            "设备已就绪".into()
                        } else {
                            "等待设备重启".into()
                        }
                    }
                };
                self.emit(Event::Progress {
                    phase: progress.phase.progress_key().into(),
                    done: progress.done,
                    total: progress.total,
                    message,
                    elapsed_ms,
                    eta_ms,
                    rate_bytes_per_sec: rate,
                    offset: None,
                    segment: None,
                    chip_size: 0,
                });
            };
            omniprog_transport::flash_firmware_file(path, &mut on_progress)
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;

        match result {
            Ok(firmware) => {
                self.log(format!("XTW-5 固件更新成功，设备已重启：固件 {firmware}"));
                let mut lines = vec![
                    format!("固件文件: {}", path.display()),
                    format!("设备固件: {firmware}"),
                    format!("耗时: {:.1} s", elapsed_ms as f64 / 1000.0),
                ];
                match omniprog_transport::open_with(DriverBackend::Xtw5, None, &self.profile_id) {
                    Ok(dev) => {
                        self.connected_backend = Some(DriverBackend::Xtw5);
                        self.finish_real_connect(dev);
                        self.log("XTW-5 固件更新后已重新连接");
                    }
                    Err(err) => {
                        let warning = format!("固件已更新，但自动重连失败: {err}");
                        self.log(warning.clone());
                        lines.push(warning);
                        self.emit(Event::Disconnected);
                    }
                }
                self.emit(Event::OperationFinished {
                    ok: true,
                    title: "XTW-5 固件更新成功".into(),
                    lines,
                    error: None,
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
                self.emit(Event::XtwFirmwareUpdated { ok: true });
            }
            Err(err) => {
                let message = err.to_string();
                self.log(format!("XTW-5 固件更新失败: {message}"));
                self.emit(Event::Disconnected);
                self.emit(Event::OperationFinished {
                    ok: false,
                    title: "XTW-5 固件更新失败".into(),
                    lines: vec![
                        format!("固件文件: {}", path.display()),
                        format!("错误: {message}"),
                        "若设备停在 BOOT 模式（序列号 102000001E），可保持连接并再次点击“XTW固件更新”选择正确的 .iap 固件包恢复。".into(),
                    ],
                    error: Some(message),
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
                self.emit(Event::XtwFirmwareUpdated { ok: false });
            }
        }
        self.cmd_refresh_devices(DriverBackend::Xtw5);
    }

    fn cmd_flash_xtw3_firmware(&mut self, path: &Path) {
        if self.transport == Some(Transport::Mock)
            || self
                .connected_backend
                .is_some_and(|backend| backend != DriverBackend::Xtw3)
        {
            let message = "当前连接的编程器不是 XTW-3，无法执行 XTW-3 固件更新".to_string();
            self.emit(Event::OperationFinished {
                ok: false,
                title: "XTW-3 固件更新失败".into(),
                lines: vec![message.clone()],
                error: Some(message),
                has_backup: false,
                elapsed_ms: 0,
                rate_bytes_per_sec: None,
            });
            return;
        }

        // Release the currently open mailbox handles before the BOOT flow
        // reopens the re-enumerated XTW-3 volume itself.
        self.clear_session();
        self.emit(Event::OperationStarted {
            label: "XTW-3 固件更新".into(),
        });
        self.log(format!("XTW-3 固件更新: {}", path.display()));
        let started = Instant::now();
        let result = {
            let mut on_progress = |progress: omniprog_transport::FirmwareFlashProgress| {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let rate = if elapsed_ms > 0 && progress.done > 0 {
                    Some((progress.done as f64 * 1024.0 * 1000.0) / elapsed_ms as f64)
                } else {
                    None
                };
                let eta_ms = match progress.phase {
                    FirmwareFlashPhase::Writing => {
                        if progress.done >= progress.total {
                            Some(0)
                        } else if progress.done > 0 && elapsed_ms > 0 {
                            let remaining = (progress.total - progress.done) as f64;
                            Some(
                                (remaining * elapsed_ms as f64 / progress.done as f64).round()
                                    as u64,
                            )
                        } else {
                            None
                        }
                    }
                    FirmwareFlashPhase::Verifying | FirmwareFlashPhase::WaitingForDevice => Some(0),
                };
                let message = match progress.phase {
                    FirmwareFlashPhase::Writing => {
                        format!("{}/{} 块", progress.done, progress.total)
                    }
                    FirmwareFlashPhase::Verifying => {
                        if progress.done > 0 {
                            "校验通过".into()
                        } else {
                            "校验中".into()
                        }
                    }
                    FirmwareFlashPhase::WaitingForDevice => {
                        if progress.done > 0 {
                            "设备已就绪".into()
                        } else {
                            "等待设备重启".into()
                        }
                    }
                };
                self.emit(Event::Progress {
                    phase: progress.phase.progress_key().into(),
                    done: progress.done,
                    total: progress.total,
                    message,
                    elapsed_ms,
                    eta_ms,
                    rate_bytes_per_sec: rate,
                    offset: None,
                    segment: None,
                    chip_size: 0,
                });
            };
            omniprog_transport::xtw3::flash_iap_firmware_file(path, &mut on_progress)
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;

        match result {
            Ok(device_info) => {
                self.log(format!("XTW-3 固件更新成功，设备已重启：{device_info}"));
                let mut lines = vec![
                    format!("固件文件: {}", path.display()),
                    format!("设备信息: {device_info}"),
                    format!("耗时: {:.1} s", elapsed_ms as f64 / 1000.0),
                ];
                match omniprog_transport::open_with(DriverBackend::Xtw3, None, &self.profile_id) {
                    Ok(dev) => {
                        self.connected_backend = Some(DriverBackend::Xtw3);
                        self.finish_real_connect(dev);
                        self.log("XTW-3 固件更新后已重新连接");
                    }
                    Err(err) => {
                        let warning = format!("固件已更新，但自动重连失败: {err}");
                        self.log(warning.clone());
                        lines.push(warning);
                        self.emit(Event::Disconnected);
                    }
                }
                self.emit(Event::OperationFinished {
                    ok: true,
                    title: "XTW-3 固件更新成功".into(),
                    lines,
                    error: None,
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
                self.emit(Event::XtwFirmwareUpdated { ok: true });
            }
            Err(err) => {
                let message = err.to_string();
                self.log(format!("XTW-3 固件更新失败: {message}"));
                self.emit(Event::Disconnected);
                self.emit(Event::OperationFinished {
                    ok: false,
                    title: "XTW-3 固件更新失败".into(),
                    lines: vec![
                        format!("固件文件: {}", path.display()),
                        format!("错误: {message}"),
                        "若更新中断或设备未自动恢复，请重新插拔 XTW-3 后再次连接，并确认选择了正确的 .iap 固件包。".into(),
                    ],
                    error: Some(message),
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
                self.emit(Event::XtwFirmwareUpdated { ok: false });
            }
        }
        self.cmd_refresh_devices(DriverBackend::Xtw3);
    }

    fn cmd_connect(
        &mut self,
        mock: bool,
        backend: DriverBackend,
        profile_id: String,
        device: Option<usize>,
        device_id: Option<String>,
    ) {
        self.clear_session();
        self.profile_id = profile_id.clone();
        if mock {
            if self.switch_channel_context(0) {
                self.emit_current_chip_event();
                if self.buffers.is_some() {
                    self.emit_buffer();
                }
            }
            self.transport = Some(Transport::Mock);
            let summary = format!("Mock 模拟器已连接 · 板型 {profile_id}");
            self.emit(Event::Connected {
                summary: summary.clone(),
                write_boost_supported: false,
                read_boost_supported: false,
                fast_verify_supported: false,
                vcc_override_supported: false,
                channel_supported: false,
                channel_setting: SpiChannelSetting::Auto,
                channel_active: None,
                channel_available: [false; 2],
                low_spi_speed_supported: false,
                spi_mode_supported: false,
                spi_mode: None,
            });
            self.log(summary);
            if let Some(chip) = self.chip.clone() {
                self.create_mock_session(&chip);
            } else if let Some(chip) = self.default_mock_chip() {
                self.apply_selected_chip(chip);
            } else {
                self.error("Mock 模拟器", "数据库中没有可模拟的 SPI NOR 芯片");
            }
        } else {
            self.last_backend = Some(backend);
            // Resolve the selected numeric slot to its stable device id twice:
            // once when the UI did not supply one (manual connect), and again
            // so hotplug can tell identically named devices apart per tab.
            let device_id = device_id.or_else(|| {
                device.and_then(|wanted| {
                    omniprog_transport::list_devices_with(backend)
                        .ok()?
                        .into_iter()
                        .find(|entry| entry.index == wanted)
                        .map(|entry| entry.id)
                })
            });
            match omniprog_transport::open_device_with(
                backend,
                device_id.as_deref(),
                device,
                &profile_id,
            ) {
                Ok(dev) => {
                    self.connected_backend = Some(backend);
                    self.connected_device_id = device_id;
                    self.finish_real_connect(dev);
                }
                Err(err) => {
                    self.error("连接编程器失败", &err.to_string());
                    self.emit(Event::Disconnected);
                }
            }
        }
    }

    fn finish_real_connect(&mut self, dev: Box<dyn omniprog_core::bus::Programmer>) {
        let info = dev.info().clone();
        self.session = Some(ProgrammerSession::new(dev));
        self.transport = Some(Transport::Real);
        let summary = format!("{} · {}", info.name, info.detail);
        // Reconnecting, replugging or changing programmer model/backend keeps
        // the per-channel chip selection and read/write buffers. Only align
        // the active channel with the newly connected programmer.
        let initial_channel = self
            .session
            .as_ref()
            .and_then(|session| session.spi_channel_state())
            .map(|state| state.active.min(1))
            .unwrap_or(0);
        if self.switch_channel_context(initial_channel) {
            self.emit_current_chip_event();
            if self.buffers.is_some() {
                self.emit_buffer();
            }
        }
        self.log(format!("已连接 {summary}"));
        self.apply_programmer_speed();
        self.auto_probe_after_connect();
        let channel_supported = self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_spi_channel_selection());
        let channel_state = self
            .session
            .as_ref()
            .and_then(|session| session.spi_channel_state());
        let channel_setting = channel_state
            .map(|state| state.setting)
            .unwrap_or(SpiChannelSetting::Auto);
        let channel_active = channel_state.map(|state| state.active);
        let channel_available = channel_state
            .map(|state| state.available)
            .unwrap_or([false; 2]);
        let boost_capable = channel_state.is_none_or(|state| state.boost_capable);
        let write_boost_supported = self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_write_boost())
            && boost_capable;
        let read_boost_supported = self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_read_boost())
            && boost_capable;
        let fast_verify_supported = self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_fast_verify());
        let vcc_override_supported = self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_vcc_override());
        // Every XTW-5 firmware takes the first five 0x3A codes; only a build
        // whose handler also stores codes 6/7 offers the two lowest steps.
        // XTW100 and CH347 have their own speed tables and do not use this flag.
        let low_spi_speed_supported = self.connected_backend == Some(DriverBackend::Xtw5)
            && self.session.as_mut().is_some_and(|session| {
                session.programmer_mut().spi_speed_steps().len() > SpiSpeed::XTW5_UNIVERSAL_STEPS
            });
        let spi_mode_supported = self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_spi_mode());
        let spi_mode = self.session.as_ref().and_then(|session| session.spi_mode());
        if channel_supported && !boost_capable {
            self.log(format!(
                "提示: 当前 XTW-5 活动通道为 {}，SPI2 固定最高 18 MHz，读取翻倍/写入翻倍仅对通道 0（SPI1）有效，已禁用翻倍选项",
                spi_channel_label(channel_active.unwrap_or(1))
            ));
        }
        // Keep the UI busy until the one-shot probe has finished.
        self.emit(Event::Connected {
            summary,
            write_boost_supported,
            read_boost_supported,
            fast_verify_supported,
            vcc_override_supported,
            channel_supported,
            channel_setting,
            channel_active,
            channel_available,
            low_spi_speed_supported,
            spi_mode_supported,
            spi_mode,
        });
    }

    fn cmd_auto_connect(&mut self, profile_id: String) {
        // Reassigning tabs is an explicit full scan; release all existing
        // handles first so opening a device already owned by another tab
        // cannot fail with a sharing violation.
        self.clear_session();
        for tab in &mut self.saved_tabs {
            tab.clear_session();
        }
        self.profile_id = profile_id.clone();
        self.log(
            "自动探测: 扫描全部编程器接口（CH341A WinUSB / libusb / WCH、XTW-5、XTW100、Minpro-I、EZP2025、CH347、XTW-3）",
        );
        let mut detected: Vec<AutoProbeDevice> = Vec::new();
        let mut total_devices = 0usize;
        for backend in DriverBackend::ALL {
            let devices = match omniprog_transport::list_devices_with(backend) {
                Ok(devices) if devices.is_empty() => {
                    self.log(format!("自动探测 {}: 未找到设备", backend.combo_label()));
                    continue;
                }
                Ok(devices) => devices,
                Err(err) => {
                    self.log(format!(
                        "自动探测 {}: 跳过（{}）",
                        backend.combo_label(),
                        probe_error_brief(&err)
                    ));
                    continue;
                }
            };
            total_devices += devices.len();
            for device in &devices {
                self.log(format!(
                    "自动探测 {}: 发现设备 #{} {} — {}",
                    backend.combo_label(),
                    device.index,
                    device.name,
                    device.detail
                ));
            }
            detected.extend(build_auto_probe_candidates(backend, devices, &profile_id));
        }
        if total_devices > 1 {
            self.log(format!(
                "自动探测: 共识别到 {total_devices} 台编程器设备（{} 个接口），按顺序分配到标签页",
                detected
                    .iter()
                    .map(|device| device.backend.id())
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
            ));
        }
        if total_devices == 0 {
            self.log("自动探测: 未找到可用实机设备，回退到 Mock 模拟器");
        }
        self.emit(Event::AutoProbeDevices {
            devices: detected,
            total: total_devices,
        });
    }

    fn default_mock_chip(&self) -> Option<ChipSpec> {
        let db = self.db.as_ref()?;
        db.search("W25Q64BV", Some(ChipFamily::SpiNor))
            .into_iter()
            .next()
            .cloned()
            .or_else(|| {
                db.search("", Some(ChipFamily::SpiNor))
                    .into_iter()
                    .find(|chip| chip.writable && chip.is_supported())
                    .cloned()
            })
    }

    fn create_mock_session(&mut self, chip: &ChipSpec) {
        if !chip.is_supported() {
            self.session = None;
            self.log(format!("{} 为只读/未实现协议，模拟器不创建会话", chip.name));
            return;
        }
        match MockProgrammer::for_chip(chip) {
            Ok(mut mock) => {
                if self.mock_seed {
                    mock.fill_pattern();
                }
                self.session = Some(ProgrammerSession::new(Box::new(mock)));
                self.log(format!("模拟芯片 {} 已就绪", chip.name));
            }
            Err(err) => {
                self.session = None;
                self.error("模拟器不支持该芯片", &err.to_string());
            }
        }
    }

    fn cmd_search(&self, query: &str, family: Option<ChipFamily>, limit: usize) {
        let Some(db) = &self.db else {
            return;
        };
        let found = db.search(query, family);
        let total = found.len();
        let items = found
            .into_iter()
            .take(limit)
            .map(ChipRow::from_chip)
            .collect();
        self.emit(Event::Chips { items, total });
    }

    fn select_chip_by_id(&mut self, id: usize) {
        let Some(chip) = self.db.as_ref().and_then(|db| db.get(id)).cloned() else {
            self.error("选择芯片失败", &format!("数据库中没有索引 {id}"));
            return;
        };
        self.apply_selected_chip(chip);
    }

    fn apply_selected_chip(&mut self, chip: ChipSpec) {
        self.chip = Some(chip.clone());
        let channel = self.event_channel();
        self.emit(Event::ChipSelected {
            channel,
            chip: ChipRow::from_chip(&chip),
        });
        self.prepare_buffers_for_chip(&chip);
        if self.transport == Some(Transport::Mock) {
            self.create_mock_session(&chip);
        }
        if let Some(buffers) = &self.buffers {
            self.log(format!(
                "已选择 {} · 容量 {} · 双缓冲区 {}",
                chip.name,
                fmt_size(chip.size_bytes),
                fmt_size(buffers.layout().main_size)
            ));
        }
    }

    /// Apply the chip-change buffer rules: same capacity keeps both buffers,
    /// a larger capacity keeps the existing prefix and pads the tail with
    /// 0xFF, and a smaller capacity either resets pristine buffers directly or
    /// asks the UI before preserving the prefix or clearing both buffers.
    fn prepare_buffers_for_chip(&mut self, chip: &ChipSpec) {
        let layout = match ImageLayout::for_chip(chip) {
            Ok(layout) => layout,
            Err(err) => {
                self.buffers = None;
                self.error("创建缓冲区失败", &err.to_string());
                return;
            }
        };
        let Some(old_layout) = self.buffers.as_ref().map(DualBuffer::layout) else {
            self.create_blank_buffers(layout);
            return;
        };
        if layout.main_size >= old_layout.main_size {
            if layout != old_layout {
                let resized = match self.buffers.as_mut() {
                    Some(buffers) => buffers.resize_preserve_prefix(layout),
                    None => Ok(()),
                };
                if let Err(err) = resized {
                    self.error("调整缓冲区失败", &err.to_string());
                    return;
                }
            }
            if layout.main_size > old_layout.main_size {
                self.log(format!(
                    "芯片容量增大: {} → {}，已在读取/写入缓冲末尾补 0xFF",
                    fmt_size(old_layout.main_size),
                    fmt_size(layout.main_size)
                ));
            } else {
                self.log(format!(
                    "芯片容量相同（{}），已保留读取/写入缓冲",
                    fmt_size(layout.main_size)
                ));
            }
            if layout != old_layout {
                self.emit_buffer();
            }
            return;
        }
        let pristine = self.buffers.as_ref().is_some_and(DualBuffer::is_pristine);
        if pristine {
            self.create_blank_buffers(layout);
            self.log(format!(
                "芯片容量缩小: {} → {}，空缓冲区已按新容量重置",
                fmt_size(old_layout.main_size),
                fmt_size(layout.main_size)
            ));
            return;
        }
        let channel = self.event_channel();
        self.log(format!(
            "芯片容量缩小: {} → {}，等待选择保留前半部分或清空双缓冲",
            fmt_size(old_layout.main_size),
            fmt_size(layout.main_size)
        ));
        self.emit(Event::BufferShrinkPrompt {
            channel,
            chip_name: chip.name.clone(),
            old_size: old_layout.main_size,
            new_size: layout.main_size,
        });
    }

    fn cmd_resolve_buffer_shrink(&mut self, keep_prefix: bool) {
        let Some(chip) = self.chip.clone() else {
            self.log("缓冲调整请求已失效：当前未选择芯片");
            return;
        };
        let Ok(layout) = ImageLayout::for_chip(&chip) else {
            self.error("调整缓冲区失败", "无法计算芯片缓冲区布局");
            return;
        };
        let Some(old_size) = self
            .buffers
            .as_ref()
            .map(|buffers| buffers.layout().main_size)
        else {
            self.create_blank_buffers(layout);
            return;
        };
        if layout.main_size >= old_size {
            // A newer chip selection superseded the prompt.
            return;
        }
        if keep_prefix {
            let result = self
                .buffers
                .as_mut()
                .ok_or_else(|| "缺少缓冲区".to_string())
                .and_then(|buffers| {
                    buffers
                        .resize_preserve_prefix(layout)
                        .map_err(|err| err.to_string())
                });
            if let Err(err) = result {
                self.error("调整缓冲区失败", &err);
                return;
            }
            self.log(format!(
                "已按 {} 容量 {} 保留读取/写入缓冲的前半部分（原 {}）",
                chip.name,
                fmt_size(layout.main_size),
                fmt_size(old_size)
            ));
            self.emit_buffer();
        } else {
            self.create_blank_buffers(layout);
            self.log(format!(
                "已按 {} 容量 {} 清空读取/写入双缓冲（原 {}）",
                chip.name,
                fmt_size(layout.main_size),
                fmt_size(old_size)
            ));
        }
    }

    fn create_blank_buffers(&mut self, layout: ImageLayout) {
        match DualBuffer::new(layout) {
            Ok(buffers) => {
                self.buffers = Some(buffers);
                self.read_source = "空白缓冲区 (0xFF)".into();
                self.write_source = "空白缓冲区 (0xFF)".into();
                self.emit_buffer();
            }
            Err(err) => {
                self.buffers = None;
                self.error("创建缓冲区失败", &err.to_string());
            }
        }
    }

    fn emit_buffer(&mut self) {
        let Some(buffers) = &self.buffers else {
            return;
        };
        let layout = buffers.layout();
        let read = buffers.read_buffer();
        let write = buffers.write_buffer();
        let diff = buffers
            .diff(ByteRange::full(layout.main_size))
            .unwrap_or_else(|_| omniprog_core::buffer::BufferDiff {
                range: ByteRange::full(layout.main_size),
                changed: Vec::new(),
                changed_bytes: 0,
            });
        self.image_rev = self.image_rev.wrapping_add(1);
        let snapshot = BufferSnapshot {
            read: BufferSideSnapshot {
                data: Arc::new(read.main().to_vec()),
                spare: Arc::new(read.spare().to_vec()),
                segments: read.segments().to_vec(),
                crc32: read.crc32(),
                spare_crc32: read.spare_crc32(),
                source: self.read_source.clone(),
            },
            write: BufferSideSnapshot {
                data: Arc::new(write.main().to_vec()),
                spare: Arc::new(write.spare().to_vec()),
                segments: write.segments().to_vec(),
                crc32: write.crc32(),
                spare_crc32: write.spare_crc32(),
                source: self.write_source.clone(),
            },
            chip_size: layout.main_size,
            spare_size: layout.spare_size(),
            revision: self.image_rev,
            diff_ranges: diff.changed,
            diff_bytes: diff.changed_bytes,
        };
        let channel = self.event_channel();
        self.emit(Event::Buffer { channel, snapshot });
    }

    fn cmd_copy_read_to_write(&mut self) {
        if self.buffers.is_none() {
            self.error("复制读出缓冲失败", "缓冲区不可用");
            return;
        }
        if let Some(buffers) = self.buffers.as_mut() {
            buffers.copy_read_to_write();
        }
        self.write_source = "从读出缓冲复制".into();
        self.emit_buffer();
        self.log("已将读出缓冲完整复制到写入缓冲；读出缓冲保持不变");
    }

    fn region_len(buffers: &DualBuffer, region: BufferRegion) -> usize {
        match region {
            BufferRegion::Main => buffers.layout().main_size as usize,
            BufferRegion::Spare => buffers.layout().spare_size() as usize,
        }
    }

    fn region_data(buffers: &DualBuffer, region: BufferRegion) -> Vec<u8> {
        match region {
            BufferRegion::Main => buffers.write_buffer().main().to_vec(),
            BufferRegion::Spare => buffers.write_buffer().spare().to_vec(),
        }
    }

    fn write_region(
        buffers: &mut DualBuffer,
        region: BufferRegion,
        offset: u64,
        data: &[u8],
    ) -> Result<(), Error> {
        match region {
            BufferRegion::Main => buffers.write_buffer_mut().write_range(offset, data),
            BufferRegion::Spare => buffers.write_buffer_mut().write_spare(offset, data),
        }
    }

    fn cmd_write_buffer(&mut self, region: BufferRegion, offset: u64, data: &[u8]) {
        let Some(buffers) = self.buffers.as_mut() else {
            self.error("编辑失败", "缓冲区不可用");
            return;
        };
        let len = Self::region_len(buffers, region);
        let Ok(offset_usize) = usize::try_from(offset) else {
            self.error("编辑失败", "偏移超出缓冲区范围");
            return;
        };
        if offset_usize >= len {
            self.error(
                "编辑失败",
                &format!(
                    "偏移 0x{offset:X} 超出{}缓冲区长度 0x{len:X}",
                    match region {
                        BufferRegion::Main => "主存储区",
                        BufferRegion::Spare => " spare ",
                    }
                ),
            );
            return;
        }
        let take = data.len().min(len - offset_usize);
        if take == 0 {
            return;
        }
        if let Err(err) = Self::write_region(buffers, region, offset, &data[..take]) {
            self.error("编辑失败", &err.to_string());
            return;
        }
        self.write_source = "手动编辑".into();
        self.emit_buffer();
    }

    fn cmd_paste_buffer(&mut self, region: BufferRegion, offset: u64, data: &[u8], insert: bool) {
        let Some(buffers) = self.buffers.as_mut() else {
            self.error("粘贴失败", "缓冲区不可用");
            return;
        };
        let len = Self::region_len(buffers, region);
        let Ok(offset_usize) = usize::try_from(offset) else {
            self.error("粘贴失败", "偏移超出缓冲区范围");
            return;
        };
        if offset_usize >= len {
            self.error(
                "粘贴失败",
                &format!("偏移 0x{offset:X} 超出缓冲区长度 0x{len:X}"),
            );
            return;
        }
        if data.is_empty() {
            return;
        }
        let take = data.len().min(len - offset_usize);
        let result = if insert {
            let existing = Self::region_data(buffers, region);
            let mut tail = Vec::with_capacity(len - offset_usize);
            tail.extend_from_slice(&data[..take]);
            tail.extend_from_slice(&existing[offset_usize..len - take]);
            Self::write_region(buffers, region, offset, &tail)
        } else {
            Self::write_region(buffers, region, offset, &data[..take])
        };
        if let Err(err) = result {
            self.error("粘贴失败", &err.to_string());
            return;
        }
        self.write_source = if insert {
            "插入粘贴".into()
        } else {
            "粘贴".into()
        };
        self.emit_buffer();
        let clipped = if take < data.len() {
            format!("（剪贴板 {} 字节，超出末尾部分已截断）", data.len())
        } else {
            String::new()
        };
        self.log(format!(
            "{}写入缓冲：0x{:X}..0x{:X}，{} 字节{clipped}",
            if insert {
                "插入粘贴到"
            } else {
                "覆盖粘贴到"
            },
            offset,
            offset + take as u64,
            take
        ));
    }

    fn cmd_fill_buffer(
        &mut self,
        region: BufferRegion,
        range: ByteRange,
        pattern: FillPattern,
        seed: u64,
    ) {
        let Some(buffers) = self.buffers.as_mut() else {
            self.error("填充失败", "缓冲区不可用");
            return;
        };
        let len = Self::region_len(buffers, region);
        if let Err(err) = range.validate(len as u64, "填充") {
            self.error("填充失败", &err.to_string());
            return;
        }
        if range.len == 0 {
            self.error("填充失败", "填充长度不能为 0");
            return;
        }
        let result = match region {
            BufferRegion::Main => buffers
                .write_buffer_mut()
                .fill_pattern(range, pattern, seed),
            BufferRegion::Spare => buffers
                .write_buffer_mut()
                .fill_spare_pattern(range, pattern, seed),
        };
        let filled = match result {
            Ok(filled) => filled,
            Err(err) => {
                self.error("填充失败", &err.to_string());
                return;
            }
        };
        let mode_text = match pattern {
            FillPattern::Byte(value) => format!("填充值 0x{value:02X}"),
            FillPattern::Word(value) => format!("字填充值 0x{value:04X}（小端）"),
            FillPattern::Random => "随机非 0xFF 填充".to_string(),
        };
        self.write_source = match pattern {
            FillPattern::Byte(value) => format!("填充 0x{value:02X}"),
            FillPattern::Word(value) => format!("字填充 0x{value:04X}"),
            FillPattern::Random => "随机填充".to_string(),
        };
        self.emit_buffer();
        self.log(format!(
            "已填充写入缓冲：0x{:X}..0x{:X}，{} 字节，{}",
            filled.offset,
            filled.end().unwrap_or(filled.offset),
            filled.len,
            mode_text
        ));
    }

    fn cmd_write_serial_number(&mut self, offset: u64, value: u32) {
        let started = Instant::now();
        let failure = |worker: &mut Self, message: String| {
            let lines = vec![
                "操作: 写入序列号".to_string(),
                format!("地址: 0x{offset:X}"),
                format!("序列号: {value}"),
                format!("错误: {message}"),
            ];
            worker.log(format!("写入序列号失败: {message}"));
            worker.emit(Event::OperationFinished {
                ok: false,
                title: "写入序列号失败".to_string(),
                lines,
                error: Some(message),
                has_backup: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                rate_bytes_per_sec: None,
            });
        };
        let Some(chip_size) = self.chip.as_ref().map(|chip| chip.size_bytes) else {
            failure(self, "尚未选择芯片".into());
            return;
        };
        let Some(end) = offset.checked_add(4) else {
            failure(self, "序列号地址溢出".into());
            return;
        };
        if end > chip_size {
            failure(
                self,
                format!("序列号地址 0x{offset:X}..0x{end:X} 超出芯片容量 0x{chip_size:X}"),
            );
            return;
        }
        let Some(buffers) = self.buffers.as_ref() else {
            failure(self, "缓冲区不可用".into());
            return;
        };
        if offset + 4 > buffers.layout().main_size {
            failure(self, "序列号地址超出写入缓冲范围".into());
            return;
        }
        let bytes = value.to_le_bytes();
        if let Some(buffers) = self.buffers.as_mut()
            && let Err(err) = buffers.write_buffer_mut().write_range(offset, &bytes)
        {
            failure(self, err.to_string());
            return;
        }
        self.write_source = format!("序列号 {value}");
        self.emit_buffer();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let lines = vec![
            "操作: 写入序列号".to_string(),
            format!("地址: 0x{offset:X}"),
            format!("序列号: {value} (0x{value:08X})"),
            format!("写入字节: {bytes:02X?}"),
            "结果: 已写入写入缓冲".to_string(),
        ];
        self.log(format!(
            "序列号已写入写入缓冲：地址 0x{offset:X}，值 {value} (0x{value:08X})，低位在前"
        ));
        self.emit(Event::OperationFinished {
            ok: true,
            title: "序列号写入完成".to_string(),
            lines,
            error: None,
            has_backup: false,
            elapsed_ms,
            rate_bytes_per_sec: None,
        });
    }

    fn cmd_read_chip_id(&mut self) {
        let label = "读取芯片 ID";
        let failure = |worker: &mut Self, message: String| {
            let lines = vec![format!("操作: {label}"), format!("错误: {message}")];
            worker.log(format!("{label}失败: {message}"));
            worker.emit(Event::OperationFinished {
                ok: false,
                title: format!("{label}失败"),
                lines,
                error: Some(message),
                has_backup: false,
                elapsed_ms: 0,
                rate_bytes_per_sec: None,
            });
        };
        let Some(chip) = self.chip.clone() else {
            failure(self, "尚未选择芯片".into());
            return;
        };
        if self.session.is_none() {
            failure(self, "尚未连接编程器".into());
            return;
        }
        if !self.begin_operation(label) {
            failure(self, "尚未连接编程器".into());
            return;
        }
        let started = Instant::now();
        let result = self
            .session
            .as_mut()
            .unwrap()
            .read_chip_id(&chip)
            .map_err(|err| err.to_string());
        let elapsed_ms = started.elapsed().as_millis() as u64;
        self.clear_cancel();
        match result {
            Ok(bytes) => {
                let id_text = format_hex_bytes(&bytes);
                let hex = if bytes.len() >= 3 {
                    Some(format!(
                        "0x{:02X}{:02X}{:02X}",
                        bytes[0], bytes[1], bytes[2]
                    ))
                } else {
                    None
                };
                let mut lines = vec![
                    format!("操作: {label}"),
                    format!("类型: {}", chip.family.label()),
                    format!("ID: {id_text}"),
                ];
                if let Some(hex) = &hex {
                    lines.push(format!("ID 数值: {hex}"));
                }
                lines.push("结果: 读取完成".to_string());
                self.log(match &hex {
                    Some(hex) => format!("读取芯片 ID 完成: {id_text} (ID = {hex})"),
                    None => format!("读取芯片 ID 完成: {id_text}"),
                });
                self.emit(Event::ChipIdRead {
                    data: bytes.clone(),
                });
                self.emit(Event::OperationFinished {
                    ok: true,
                    title: "读取芯片 ID 完成".to_string(),
                    lines,
                    error: None,
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
            Err(message) => {
                let lines = vec![
                    format!("操作: {label}"),
                    format!("类型: {}", chip.family.label()),
                    format!("错误: {message}"),
                ];
                self.log(format!("{label}失败: {message}"));
                self.emit(Event::OperationFinished {
                    ok: false,
                    title: format!("{label}失败"),
                    lines,
                    error: Some(message),
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
        }
    }

    fn cmd_read_fuse(&mut self, kind: FuseKind, length: u8) {
        let label = match kind {
            FuseKind::Fuse => "读取熔丝",
            FuseKind::Lock => "读取加密位",
        };
        let fail = |worker: &mut Self, message: String| {
            let lines = vec![format!("操作: {label}"), format!("错误: {message}")];
            worker.log(format!("{label}失败: {message}"));
            worker.emit(Event::OperationFinished {
                ok: false,
                title: format!("{label}失败"),
                lines,
                error: Some(message),
                has_backup: false,
                elapsed_ms: 0,
                rate_bytes_per_sec: None,
            });
        };
        let Some(chip) = self.chip.clone() else {
            fail(self, "尚未选择芯片".into());
            return;
        };
        if self.session.is_none() {
            fail(self, "尚未连接编程器".into());
            return;
        }
        if !self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_fuse_lock())
        {
            fail(self, "当前编程器不支持熔丝/加密位操作".into());
            return;
        }
        if !self.begin_operation(label) {
            fail(self, "尚未连接编程器".into());
            return;
        }
        let length = match kind {
            FuseKind::Lock => 1,
            FuseKind::Fuse => length,
        };
        let started = Instant::now();
        let result = self
            .session
            .as_mut()
            .unwrap()
            .read_fuse_bytes(&chip, length)
            .map_err(|err| err.to_string());
        let elapsed_ms = started.elapsed().as_millis() as u64;
        self.clear_cancel();
        match result {
            Ok(data) => {
                let hex = format_hex_bytes(&data);
                let crc = omniprog_core::crc32(&data);
                let lines = vec![
                    format!("操作: {label}"),
                    format!("类型: {}", chip.family.label()),
                    format!("长度: {} 字节", data.len()),
                    format!("数据: {hex}"),
                    format!("CRC32: 0x{crc:08X}"),
                    "结果: 读取完成".to_string(),
                ];
                self.emit(Event::FuseRead {
                    kind,
                    data: data.clone(),
                });
                self.log(format!(
                    "{label}完成: {} 字节，数据 {hex}，CRC32=0x{crc:08X}",
                    data.len()
                ));
                self.emit(Event::OperationFinished {
                    ok: true,
                    title: format!("{label}完成"),
                    lines,
                    error: None,
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
            Err(message) => {
                let lines = vec![format!("操作: {label}"), format!("错误: {message}")];
                self.log(format!("{label}失败: {message}"));
                self.emit(Event::OperationFinished {
                    ok: false,
                    title: format!("{label}失败"),
                    lines,
                    error: Some(message),
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
        }
    }

    fn cmd_write_fuse_lock(&mut self, label: &str, fuse: Option<&[u8]>, lock: Option<&[u8]>) {
        let fail = |worker: &mut Self, message: String| {
            let lines = vec![format!("操作: {label}"), format!("错误: {message}")];
            worker.log(format!("{label}失败: {message}"));
            worker.emit(Event::OperationFinished {
                ok: false,
                title: format!("{label}失败"),
                lines,
                error: Some(message),
                has_backup: false,
                elapsed_ms: 0,
                rate_bytes_per_sec: None,
            });
        };
        if fuse.is_none() && lock.is_none() {
            fail(self, "没有指定熔丝或加密位数据".into());
            return;
        }
        let Some(chip) = self.chip.clone() else {
            fail(self, "尚未选择芯片".into());
            return;
        };
        if self.session.is_none() {
            fail(self, "尚未连接编程器".into());
            return;
        }
        if !self
            .session
            .as_ref()
            .is_some_and(|session| session.supports_fuse_lock())
        {
            fail(self, "当前编程器不支持熔丝/加密位操作".into());
            return;
        }
        if !self.begin_operation(label) {
            fail(self, "尚未连接编程器".into());
            return;
        }
        let started = Instant::now();
        let result = (|| -> std::result::Result<(), Error> {
            let session = self.session.as_mut().unwrap();
            if let Some(data) = fuse {
                session.write_fuse_bytes(&chip, data)?;
            }
            if let Some(data) = lock {
                session.write_lock_bytes(&chip, data)?;
            }
            Ok(())
        })();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        self.clear_cancel();
        match result {
            Ok(()) => {
                let mut lines = vec![format!("操作: {label}")];
                if let Some(data) = fuse {
                    lines.push(format!(
                        "熔丝数据: {}（{} 字节）",
                        format_hex_bytes(data),
                        data.len()
                    ));
                }
                if let Some(data) = lock {
                    lines.push(format!(
                        "加密位数据: {}（{} 字节）",
                        format_hex_bytes(data),
                        data.len()
                    ));
                }
                lines.push("结果: 写入完成".to_string());
                let detail = [
                    fuse.map(|d| format!("熔丝 {}", format_hex_bytes(d))),
                    lock.map(|d| format!("加密位 {}", format_hex_bytes(d))),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("，");
                self.log(format!("{label}完成: {detail}"));
                self.emit(Event::OperationFinished {
                    ok: true,
                    title: format!("{label}完成"),
                    lines,
                    error: None,
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
            Err(err) => {
                let message = err.to_string();
                let lines = vec![format!("操作: {label}"), format!("错误: {message}")];
                self.log(format!("{label}失败: {message}"));
                self.emit(Event::OperationFinished {
                    ok: false,
                    title: format!("{label}失败"),
                    lines,
                    error: Some(message),
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
        }
    }

    fn cmd_detect(&mut self, family: ChipFamily) {
        if self.session.is_none() {
            self.error("检测失败", "尚未连接编程器");
            return;
        }
        let Some(db) = self.db.as_ref() else {
            return;
        };
        let result: std::result::Result<DetectionResult, Error> = {
            let session = self.session.as_mut().unwrap();
            match family {
                ChipFamily::SpiNand => session.detect_nand(db),
                _ => session.detect_nor(db),
            }
        };
        match result {
            Ok(detection) => {
                let id = format_detection_id(detection.id.as_deref());
                let candidates: Vec<ChipRow> = detection
                    .candidates
                    .iter()
                    .map(ChipRow::from_chip)
                    .collect();
                self.log(format!(
                    "检测 {}: ID {id}，候选 {} 个",
                    detection.family.label(),
                    candidates.len()
                ));
                for note in &detection.notes {
                    self.log(format!("检测提示: {note}"));
                }
                let single = if candidates.len() == 1 {
                    Some(candidates[0].id)
                } else {
                    None
                };
                self.emit(Event::Detection {
                    channel: self.event_channel(),
                    family: detection.family.label().to_string(),
                    id,
                    candidates,
                    notes: detection.notes,
                });
                if let Some(id) = single {
                    self.select_chip_by_id(id);
                }
            }
            Err(err) => self.error("检测失败", &err.to_string()),
        }
    }

    fn cmd_probe_presence(&mut self) {
        let present = match self.session.as_mut() {
            Some(session) if session.supports_memory_ops() => {
                match session.programmer_mut().detect_memory() {
                    Ok(detection) => match detection.family {
                        ChipFamily::SpiNor => {
                            let valid_id = detection.id.as_deref().is_some_and(|id| {
                                id.len() >= 3
                                    && !id.iter().all(|byte| *byte == 0x00 || *byte == 0xFF)
                            });
                            valid_id
                                || detection
                                    .notes
                                    .iter()
                                    .any(|note| note.contains("检测到 SPI 芯片"))
                        }
                        _ => true,
                    },
                    Err(_) => false,
                }
            }
            _ => false,
        };
        self.emit(Event::PresenceProbe { present });
    }

    fn cmd_detect_chip(&mut self) {
        if self.session.is_none() {
            self.error("芯片检测失败", "尚未连接编程器");
            return;
        }
        let Some(db) = self.db.as_ref() else {
            return;
        };
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.supports_memory_ops())
        {
            self.log("芯片检测: 使用设备内置芯片检测并判断型号");
        } else {
            self.log("芯片检测: 读取 JEDEC ID（0x9F）并判断型号");
        }
        let result = self.session.as_mut().unwrap().detect_auto(db);
        match result {
            Ok(detected) => {
                for probe in &detected.probes {
                    self.log(format!(
                        "芯片检测 {}: ID {}，候选 {} 个",
                        probe.family.label(),
                        format_detection_id(probe.id.as_deref()),
                        probe.candidates.len()
                    ));
                }
                let primary = detected.primary;
                for note in &primary.notes {
                    self.log(format!("芯片检测提示: {note}"));
                }
                let id = format_detection_id(primary.id.as_deref());
                let candidates: Vec<ChipRow> =
                    primary.candidates.iter().map(ChipRow::from_chip).collect();
                let single = if candidates.len() == 1 {
                    Some(candidates[0].id)
                } else {
                    None
                };
                if single.is_some() {
                    self.log(format!(
                        "芯片检测: 唯一匹配，自动选择 {}",
                        candidates[0].summary
                    ));
                } else if candidates.is_empty() {
                    self.log("芯片检测: 无匹配，保持未选择");
                } else {
                    self.log(format!(
                        "芯片检测: {} 个候选，保持未选择，请手动确认",
                        candidates.len()
                    ));
                }
                self.emit(Event::Detection {
                    channel: self.event_channel(),
                    family: primary.family.label().to_string(),
                    id,
                    candidates,
                    notes: primary.notes,
                });
                if let Some(chip_id) = single {
                    self.select_chip_by_id(chip_id);
                }
            }
            Err(err) => self.error("芯片检测失败", &err.to_string()),
        }
    }

    fn auto_probe_after_connect(&mut self) {
        let Some(db) = self.db.as_ref() else {
            self.log("连接后自动探测: 芯片数据库未加载，保持未选择");
            return;
        };
        if self.session.is_none() {
            return;
        }
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.supports_memory_ops())
        {
            self.log("连接后自动探测: 使用设备内置芯片检测");
        } else {
            self.log("连接后自动探测: 读取 0x9F（SPI NOR/NAND）");
        }
        let result = self.session.as_mut().unwrap().detect_auto(db);
        match result {
            Ok(detected) => {
                for probe in &detected.probes {
                    self.log(format!(
                        "自动探测 {}: ID {}，候选 {} 个",
                        probe.family.label(),
                        format_detection_id(probe.id.as_deref()),
                        probe.candidates.len()
                    ));
                }
                let primary = detected.primary;
                for note in &primary.notes {
                    self.log(format!("自动探测提示: {note}"));
                }
                let id = format_detection_id(primary.id.as_deref());
                let candidates: Vec<ChipRow> =
                    primary.candidates.iter().map(ChipRow::from_chip).collect();
                let single = if candidates.len() == 1 {
                    Some(candidates[0].id)
                } else {
                    None
                };
                if let Some(chip_id) = single {
                    self.log(format!(
                        "自动探测: 唯一匹配，自动选择 {}",
                        candidates[0].summary
                    ));
                    self.emit(Event::Detection {
                        channel: self.event_channel(),
                        family: primary.family.label().to_string(),
                        id,
                        candidates,
                        notes: primary.notes,
                    });
                    self.select_chip_by_id(chip_id);
                    return;
                }
                if candidates.is_empty() {
                    self.log("自动探测: 无匹配，保持未选择");
                } else {
                    self.log(format!(
                        "自动探测: {} 个候选，保持未选择，请手动确认",
                        candidates.len()
                    ));
                }
                self.emit(Event::Detection {
                    channel: self.event_channel(),
                    family: primary.family.label().to_string(),
                    id,
                    candidates,
                    notes: primary.notes,
                });
            }
            Err(err) => {
                self.log(format!("连接后自动探测失败（设备保持连接）: {err}"));
            }
        }
    }

    fn cmd_probe_i2c(&mut self) {
        if self.session.is_none() {
            self.error("I2C 探测失败", "尚未连接编程器");
            return;
        }
        let result = self.session.as_mut().unwrap().probe_i2c();
        match result {
            Ok(addresses) => {
                let summary = if addresses.is_empty() {
                    "未发现 0x50..0x57 范围内的 I2C 器件".to_string()
                } else {
                    format!(
                        "发现 I2C 地址: {}",
                        addresses
                            .iter()
                            .map(|a| format!("0x{a:02X}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                self.log(summary.clone());
                self.emit(Event::I2cProbe { summary });
            }
            Err(err) => self.error("I2C 探测失败", &err.to_string()),
        }
    }

    fn begin_operation(&mut self, label: &str) -> bool {
        let Some(session) = self.session.as_ref() else {
            self.error(label, "尚未连接编程器");
            return false;
        };
        session.reset_cancel();
        let token = session.cancel_token();
        if let Ok(mut slot) = self.cancel_slot.lock() {
            *slot = Some(token);
        }
        self.emit(Event::OperationStarted {
            label: label.to_string(),
        });
        true
    }

    fn clear_cancel(&self) {
        if let Ok(mut slot) = self.cancel_slot.lock() {
            *slot = None;
        }
    }

    fn finish_operation(&mut self, title_ok: &str, title_fail: &str, outcome: OperationOutcome) {
        self.clear_cancel();
        let ok = outcome.result.is_ok();
        let error = outcome.result.as_ref().err().map(ToString::to_string);
        let report = &outcome.report;
        if let Some(backup) = &report.backup {
            self.last_backup = Some(backup.clone());
        }
        let mut lines = format_report(report);
        if let Some(message) = &error {
            lines.push(format!("错误: {message}"));
        }
        let title = if ok { title_ok } else { title_fail };
        let has_backup = report.backup.is_some();
        let action = [
            "读取",
            "写入",
            "擦除",
            "校验",
            "查空",
            "图案检查",
            "测速",
            "片内复制",
        ]
        .into_iter()
        .find(|action| title_ok.starts_with(action))
        .unwrap_or("操作");
        let log_line = match &error {
            Some(message) => format!("{title}: {message} ({} ms)", report.elapsed_ms),
            None => format!(
                "{title}: {action}范围 0x{:X} - 0x{:X}, {action}长度 0x{:X}, {} ms, 读 {} / 写 {} / 擦 {}",
                report.target.offset,
                report.target.end().unwrap_or(report.target.offset),
                report.target.len,
                report.elapsed_ms,
                fmt_size(report.bytes_read),
                fmt_size(report.bytes_written),
                fmt_size(report.bytes_erased)
            ),
        };
        self.log(log_line);
        for note in &report.notes {
            if note.starts_with("快速校验")
                || note.starts_with("快速查空")
                || note.starts_with("快速图案")
                || note.starts_with("跳空")
                || note.starts_with("自定义 Pattern")
            {
                self.log(note.clone());
            }
        }
        if report.kind == OperationKind::Write {
            if let Some(crc) = report.verify_crc32 {
                let status = if ok && report.verified {
                    "通过"
                } else {
                    "失败"
                };
                self.log(format!(
                    "写入后校验{status}: 读回范围 0x{:X} - 0x{:X}, 读回长度 0x{:X}, CRC32=0x{crc:08X}",
                    report.target.offset,
                    report.target.end().unwrap_or(report.target.offset),
                    report.target.len
                ));
            } else if report.verified && ok {
                self.log("写入后校验通过: 分段校验完成，未计算整段读回 CRC32".to_string());
            } else if report.verified {
                self.log("写入后校验失败: 写入操作未完成，分段校验未覆盖全部写入范围".to_string());
            }
        } else if report.kind == OperationKind::Copy
            && (report.bytes_written > 0 || report.bytes_erased > 0)
        {
            if let Some(crc) = report.verify_crc32 {
                let status = if ok && report.verified {
                    "通过"
                } else {
                    "失败"
                };
                self.log(format!(
                    "复制后校验{status}: 读回范围 0x{:X} - 0x{:X}, 读回长度 0x{:X}, CRC32=0x{crc:08X}",
                    report.target.offset,
                    report.target.end().unwrap_or(report.target.offset),
                    report.target.len
                ));
            } else if report.verified && ok {
                self.log("复制后校验通过: 分段校验完成，未计算整段读回 CRC32".to_string());
            } else if report.verified {
                self.log("复制后校验失败: 复制操作未完成，分段校验未覆盖全部写入范围".to_string());
            }
        } else if report.kind == OperationKind::Copy
            && ok
            && report.bytes_written == 0
            && report.bytes_erased == 0
        {
            self.log("片内复制: 目标芯片已与源芯片内容一致，无需擦写");
        }
        let processed = report.bytes_read + report.bytes_written + report.bytes_erased;
        let rate_bytes_per_sec = if report.elapsed_ms > 0 {
            Some(processed as f64 * 1000.0 / report.elapsed_ms as f64)
        } else {
            None
        };
        self.emit(Event::OperationFinished {
            ok,
            title: title.to_string(),
            lines,
            error,
            has_backup,
            elapsed_ms: report.elapsed_ms,
            rate_bytes_per_sec,
        });
    }

    fn cmd_read(&mut self, range: ByteRange) {
        let Some(chip) = self.chip.clone() else {
            self.error("读取失败", "尚未选择芯片");
            return;
        };
        let Some(mut buffers) = self.buffers.take() else {
            self.error("读取失败", "缓冲区不可用");
            return;
        };
        if !self.begin_operation("读取") {
            self.buffers = Some(buffers);
            return;
        }
        let mut progress = progress_callback(Arc::clone(&self.sink), &chip);
        let outcome = {
            let session = self.session.as_mut().unwrap();
            session.read(&chip, range, &mut buffers, &mut progress)
        };
        let OperationOutcome { report, result } = outcome;
        let ok = result.is_ok();
        let read_crc = if ok {
            buffers.read_buffer().crc32_range(range).ok()
        } else {
            None
        };
        let write_crc = if ok {
            buffers.write_buffer().crc32_range(range).ok()
        } else {
            None
        };
        let selection_all_ff = if ok && range.len > 0 {
            usize::try_from(range.len)
                .ok()
                .and_then(|len| buffers.read_buffer().get(range.offset, len).ok())
                .is_some_and(|data| data.iter().all(|&byte| byte == 0xFF))
        } else {
            false
        };
        self.buffers = Some(buffers);
        self.finish_operation("读取完成", "读取失败", OperationOutcome { report, result });
        if ok {
            let range_text = format!(
                "0x{:X}..0x{:X}",
                range.offset,
                range.end().unwrap_or(range.offset)
            );
            self.read_source = format!("芯片读取 {range_text}");
            self.emit_buffer();
            let crc_text = read_crc
                .map(|crc| format!("（CRC32=0x{crc:08X}）"))
                .unwrap_or_default();
            self.log(format!(
                "读出缓冲已更新为芯片读取结果{crc_text}，写入缓冲保持不变"
            ));
            // 慢速校验直接复用“读出”的完整 USB 读回结果，不增加额外读取；
            // 快速校验由“校验”按钮/写后校验走 MCU 内部 CRC32。
            if let (Some(rc), Some(wc)) = (read_crc, write_crc) {
                if rc == wc {
                    self.log(format!(
                        "慢速校验通过: 读出缓冲与写入缓冲一致（CRC32=0x{rc:08X}）"
                    ));
                } else {
                    self.log(format!(
                        "慢速校验失败: 读出缓冲 CRC32=0x{rc:08X}，写入缓冲 CRC32=0x{wc:08X}"
                    ));
                }
            }
            if selection_all_ff {
                self.log("选区读取结果全为 0xFF（全空）".to_string());
            }
        }
    }

    fn cmd_read_security_register(&mut self, index: usize) {
        let Some(chip) = self.chip.clone() else {
            self.error("读取安全寄存器失败", "尚未选择芯片");
            return;
        };
        if self.session.is_none() {
            self.error("读取安全寄存器失败", "尚未连接编程器");
            return;
        }
        let Some(profile) = security_register_profile(&chip) else {
            self.error("读取安全寄存器失败", "当前芯片没有受支持的安全寄存器配置");
            return;
        };
        let Some(reg) = profile.registers.get(index).cloned() else {
            self.error(
                "读取安全寄存器失败",
                &format!("安全寄存器索引 {index} 超出范围"),
            );
            return;
        };
        if !self.begin_operation(&format!("读取安全寄存器 {}", reg.number)) {
            return;
        }
        let started = Instant::now();
        let result = {
            let session = self.session.as_mut().unwrap();
            session.read_security_register(&chip, index)
        };
        self.clear_cancel();
        match result {
            Ok(data) => {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let crc = omniprog_core::crc32(&data.data);
                self.log(format!(
                    "安全寄存器 {} 读取完成: 地址 0x{:04X}, {} B, CRC32=0x{:08X}, {} ms",
                    data.number,
                    data.address,
                    data.data.len(),
                    crc,
                    elapsed_ms
                ));
                self.emit(Event::SecurityRegister {
                    index: data.index,
                    number: data.number,
                    address: data.address,
                    data: Arc::new(data.data),
                    elapsed_ms,
                });
            }
            Err(err) => self.error("读取安全寄存器失败", &err.to_string()),
        }
    }

    fn cmd_write_security_register(&mut self, index: usize, data: &[u8]) {
        let Some(chip) = self.chip.clone() else {
            self.error("写入安全寄存器失败", "尚未选择芯片");
            return;
        };
        if self.session.is_none() {
            self.error("写入安全寄存器失败", "尚未连接编程器");
            return;
        }
        let Some(profile) = security_register_profile(&chip) else {
            self.error("写入安全寄存器失败", "当前芯片没有受支持的安全寄存器配置");
            return;
        };
        let Some(reg) = profile.registers.get(index).cloned() else {
            self.error(
                "写入安全寄存器失败",
                &format!("安全寄存器索引 {index} 超出范围"),
            );
            return;
        };
        if data.len() != reg.size {
            self.error(
                "写入安全寄存器失败",
                &format!(
                    "安全寄存器 {} 数据长度 {} 与寄存器大小 {} 不一致",
                    reg.number,
                    data.len(),
                    reg.size
                ),
            );
            return;
        }
        if !self.begin_operation(&format!("写入安全寄存器 {}", reg.number)) {
            return;
        }
        let started = Instant::now();
        let result = {
            let session = self.session.as_mut().unwrap();
            session.write_security_register(&chip, index, data)
        };
        self.clear_cancel();
        match result {
            Ok(written) => {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let crc = omniprog_core::crc32(&written.data);
                self.log(format!(
                    "安全寄存器 {} 写入完成: 地址 0x{:04X}, {} B, CRC32=0x{:08X}, {} ms",
                    written.number,
                    written.address,
                    written.data.len(),
                    crc,
                    elapsed_ms
                ));
                self.emit(Event::SecurityRegisterWritten {
                    index: written.index,
                    number: written.number,
                    address: written.address,
                    data: Arc::new(written.data),
                    elapsed_ms,
                });
            }
            Err(err) => self.error("写入安全寄存器失败", &err.to_string()),
        }
    }

    fn cmd_erase_security_register(&mut self, index: usize) {
        let Some(chip) = self.chip.clone() else {
            self.error("擦除安全寄存器失败", "尚未选择芯片");
            return;
        };
        if self.session.is_none() {
            self.error("擦除安全寄存器失败", "尚未连接编程器");
            return;
        }
        let Some(profile) = security_register_profile(&chip) else {
            self.error("擦除安全寄存器失败", "当前芯片没有受支持的安全寄存器配置");
            return;
        };
        let Some(reg) = profile.registers.get(index).cloned() else {
            self.error(
                "擦除安全寄存器失败",
                &format!("安全寄存器索引 {index} 超出范围"),
            );
            return;
        };
        if !self.begin_operation(&format!("擦除安全寄存器 {}", reg.number)) {
            return;
        }
        let started = Instant::now();
        let result = {
            let session = self.session.as_mut().unwrap();
            session.erase_security_register(&chip, index)
        };
        self.clear_cancel();
        match result {
            Ok(()) => {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                self.log(format!(
                    "安全寄存器 {} 擦除完成: 地址 0x{:04X}, {} ms",
                    reg.number, reg.address, elapsed_ms
                ));
                self.emit(Event::SecurityRegisterErased {
                    index,
                    number: reg.number,
                    address: reg.address,
                    data: Arc::new(vec![0xFF; reg.size]),
                    elapsed_ms,
                });
            }
            Err(err) => self.error("擦除安全寄存器失败", &err.to_string()),
        }
    }

    fn cmd_load_file(&mut self, path: &Path, offset: u64) {
        let result = match self.buffers.as_mut() {
            Some(buffers) => buffers.write_buffer_mut().load_file(path, offset),
            None => {
                self.error("加载文件失败", "请先选择芯片");
                return;
            }
        };
        match result {
            Ok(ranges) => {
                let total: u64 = ranges.iter().map(|r| r.len).sum();
                let buffer_crc = self
                    .buffers
                    .as_ref()
                    .map(|buffers| buffers.write_buffer().crc32())
                    .unwrap_or(0);
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                self.write_source = format!("已加载 {name} (+0x{offset:X})");
                self.emit_buffer();
                self.log(format!(
                    "已加载 {} 到写入缓冲：{}，{} 字节，{} 段，写入缓冲 CRC32=0x{:08X}",
                    path.display(),
                    fmt_size(total),
                    total,
                    ranges.len(),
                    buffer_crc
                ));
            }
            Err(err) => self.error("加载文件失败", &err.to_string()),
        }
    }

    fn cmd_load_file_at_offset(&mut self, path: &Path, offset: u64, insert: bool) {
        let result = match self.buffers.as_mut() {
            Some(buffers) => buffers
                .write_buffer_mut()
                .load_file_at(path, offset, insert),
            None => {
                self.error("加载文件失败", "请先选择芯片");
                return;
            }
        };
        match result {
            Ok(outcome) => {
                let buffer_crc = self
                    .buffers
                    .as_ref()
                    .map(|buffers| buffers.write_buffer().crc32())
                    .unwrap_or(0);
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                if outcome.insert {
                    self.write_source = format!("已插入 {name} @0x{offset:X}");
                    let truncated = outcome.truncated_tail_bytes;
                    let dropped = outcome.truncated_file_bytes;
                    let mut notes = Vec::new();
                    if truncated > 0 {
                        notes.push(format!("尾部截断 0x{truncated:X} 字节"));
                    }
                    if dropped > 0 {
                        notes.push(format!("文件超出空间丢弃 0x{dropped:X} 字节"));
                    }
                    let notes = if notes.is_empty() {
                        String::new()
                    } else {
                        format!("，{}", notes.join("，"))
                    };
                    self.emit_buffer();
                    self.log(format!(
                        "已插入 {} 到写入缓冲：偏移 0x{:X}，插入长度 0x{:X}，数据 {} 字节（{} 段）{}，写入缓冲 CRC32=0x{:08X}",
                        path.display(),
                        offset,
                        outcome.span_len,
                        outcome.data_bytes,
                        outcome.ranges.len(),
                        notes,
                        buffer_crc
                    ));
                } else {
                    self.write_source = format!("已加载 {name} (+0x{offset:X})");
                    self.emit_buffer();
                    self.log(format!(
                        "已加载 {} 到写入缓冲：偏移 0x{:X}，{} 字节，{} 段，写入缓冲 CRC32=0x{:08X}",
                        path.display(),
                        offset,
                        outcome.data_bytes,
                        outcome.ranges.len(),
                        buffer_crc
                    ));
                }
            }
            Err(err) => self.error("加载文件失败", &err.to_string()),
        }
    }

    fn cmd_save_file(
        &mut self,
        path: &Path,
        range: ByteRange,
        source: BufferSource,
        full_length_ff: bool,
    ) {
        let Some(buffers) = self.buffers.as_ref() else {
            self.error("保存文件失败", "尚未选择芯片");
            return;
        };
        let hex = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("hex") || e.eq_ignore_ascii_case("ihex"));
        let (range_crc, label) = match source {
            BufferSource::Read => (buffers.read_buffer().crc32_range(range).ok(), "读出缓冲"),
            BufferSource::Write => (buffers.write_buffer().crc32_range(range).ok(), "写入缓冲"),
        };
        let result = match (source, full_length_ff) {
            (BufferSource::Read, false) => buffers.read_buffer().save_file(path, range, hex),
            (BufferSource::Write, false) => buffers.write_buffer().save_file(path, range, hex),
            (BufferSource::Read, true) => buffers
                .read_buffer()
                .save_file_padded(path, range, hex, 0xFF),
            (BufferSource::Write, true) => buffers
                .write_buffer()
                .save_file_padded(path, range, hex, 0xFF),
        };
        match result {
            Ok(()) => {
                let crc_text = range_crc
                    .map(|crc| format!("，CRC32=0x{crc:08X}"))
                    .unwrap_or_default();
                let pad_text = if full_length_ff {
                    format!(
                        "（完整长度 0x{:X}，范围外填充 FF）",
                        buffers.layout().main_size
                    )
                } else {
                    String::new()
                };
                self.log(format!(
                    "已保存{label} 0x{:X} - 0x{:X} ({}) 到 {}{}{}",
                    range.offset,
                    range.end().unwrap_or(range.offset),
                    fmt_size(range.len),
                    path.display(),
                    pad_text,
                    crc_text
                ));
            }
            Err(err) => self.error("保存文件失败", &err.to_string()),
        }
    }

    fn cmd_verify(&mut self, range: ByteRange, fast_verify: bool) {
        let Some(chip) = self.chip.clone() else {
            self.error("校验失败", "尚未选择芯片");
            return;
        };
        let Some(buffers) = self.buffers.take() else {
            self.error("校验失败", "缓冲区不可用");
            return;
        };
        if !self.begin_operation("校验") {
            self.buffers = Some(buffers);
            return;
        }
        let mut progress = progress_callback(Arc::clone(&self.sink), &chip);
        let outcome = {
            let session = self.session.as_mut().unwrap();
            session.verify_with_options(&chip, range, &buffers, fast_verify, &mut progress)
        };
        self.buffers = Some(buffers);
        self.finish_operation("校验通过", "校验失败", outcome);
    }

    fn cmd_verify_chip_id(&mut self) {
        let Some(chip) = self.chip.clone() else {
            self.error("ID 校验失败", "尚未选择芯片");
            return;
        };
        if !self.begin_operation("ID 校验") {
            return;
        }
        let started = Instant::now();
        let result = {
            let session = self.session.as_mut().unwrap();
            session.verify_chip_id(&chip)
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;
        self.clear_cancel();
        let family = chip.family.label();
        match result {
            Ok(check) if check.checked => {
                let expected = check.expected.unwrap_or_default();
                let actual = check.actual.unwrap_or(expected);
                let expected_text = format!(
                    "{:02X} {:02X} {:02X}",
                    expected[0], expected[1], expected[2]
                );
                let actual_text = format!("{:02X} {:02X} {:02X}", actual[0], actual[1], actual[2]);
                let lines = vec![
                    "操作: ID 校验".to_string(),
                    format!("类型: {family}"),
                    format!("期望 ID: {expected_text}"),
                    format!("读回 ID: {actual_text}"),
                    "结果: 匹配".to_string(),
                ];
                self.log(format!("ID 校验通过: {family} ID {actual_text}"));
                self.emit(Event::OperationFinished {
                    ok: true,
                    title: "ID 校验通过".to_string(),
                    lines,
                    error: None,
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
            Ok(check) => {
                let note = check
                    .note
                    .unwrap_or_else(|| "该芯片不提供标准 ID".to_string());
                let lines = vec![
                    "操作: ID 校验".to_string(),
                    format!("类型: {family}"),
                    format!("结果: 跳过（{note}）"),
                ];
                self.log(format!("ID 校验跳过: {family}，{note}"));
                self.emit(Event::OperationFinished {
                    ok: true,
                    title: "ID 校验跳过".to_string(),
                    lines,
                    error: None,
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
            Err(err) => {
                let message = err.to_string();
                let lines = vec![
                    "操作: ID 校验".to_string(),
                    format!("类型: {family}"),
                    format!("错误: {message}"),
                ];
                self.log(format!("ID 校验失败: {message}"));
                self.emit(Event::OperationFinished {
                    ok: false,
                    title: "ID 校验失败".to_string(),
                    lines,
                    error: Some(message),
                    has_backup: false,
                    elapsed_ms,
                    rate_bytes_per_sec: None,
                });
            }
        }
    }

    fn cmd_blank_check(&mut self, range: ByteRange) {
        let Some(chip) = self.chip.clone() else {
            self.error("查空失败", "尚未选择芯片");
            return;
        };
        if !self.begin_operation("查空") {
            return;
        }
        let mut progress = progress_callback(Arc::clone(&self.sink), &chip);
        let outcome = {
            let session = self.session.as_mut().unwrap();
            session.blank_check(&chip, range, &mut progress)
        };
        self.finish_operation("查空通过（全为 0xFF）", "查空失败", outcome);
    }

    fn cmd_pattern_check(&mut self, range: ByteRange, pattern: MemoryPattern) {
        let Some(chip) = self.chip.clone() else {
            self.error("图案检查失败", "尚未选择芯片");
            return;
        };
        if !self.begin_operation("图案检查") {
            return;
        }
        let mut progress = progress_callback(Arc::clone(&self.sink), &chip);
        let outcome = {
            let session = self.session.as_mut().unwrap();
            session.pattern_check(&chip, range, pattern, &mut progress)
        };
        let ok_title = format!("图案检查通过（全为 {}）", pattern.label());
        self.finish_operation(&ok_title, "图案检查失败", outcome);
    }

    fn cmd_write(
        &mut self,
        range: ByteRange,
        verify: bool,
        differential: bool,
        skip_blank: bool,
        fast_verify: bool,
    ) {
        let Some(chip) = self.chip.clone() else {
            self.error("写入失败", "尚未选择芯片");
            return;
        };
        let Some(mut buffers) = self.buffers.take() else {
            self.error("写入失败", "缓冲区不可用");
            return;
        };
        if !self.begin_operation("写入") {
            self.buffers = Some(buffers);
            return;
        }
        let options = OperationOptions {
            verify,
            fast_verify: fast_verify && verify,
            preserve_outside: true,
            write_mode: if differential {
                WriteMode::Differential
            } else {
                WriteMode::Full
            },
            skip_blank,
        };
        let mut progress = progress_callback(Arc::clone(&self.sink), &chip);
        let outcome = {
            let session = self.session.as_mut().unwrap();
            if differential {
                session.write_differential_auto(&chip, range, &mut buffers, options, &mut progress)
            } else {
                session.write(&chip, range, &buffers, options, &mut progress)
            }
        };
        let actual_differential_mode = outcome.report.differential_mode;
        let realtime = actual_differential_mode == Some(DifferentialMode::Realtime);
        let ok = outcome.result.is_ok();
        let mutated = outcome.report.bytes_written > 0
            || outcome.report.bytes_erased > 0
            || outcome.report.partial;
        self.buffers = Some(buffers);
        if mutated
            && !realtime
            && let Some(buffers) = self.buffers.as_mut()
        {
            buffers.invalidate_read(range);
        }
        let image_crc32 = self
            .buffers
            .as_ref()
            .and_then(|buffers| buffers.write_buffer().crc32_range(range).ok())
            .or(outcome.report.verify_crc32);
        let verify_pass = if verify && outcome.report.verified && ok {
            Some(true)
        } else if verify && !ok && outcome.report.verify_crc32.is_some() {
            Some(false)
        } else {
            None
        };
        let notice = WriteNotice {
            ok,
            chip_name: chip.name.clone(),
            chip_size: chip.size_bytes,
            image_name: write_image_source_label(&self.write_source),
            crc32: image_crc32,
            verify_pass,
            elapsed_ms: outcome.report.elapsed_ms,
        };
        self.emit(Event::WriteCompleted(notice));
        self.finish_operation("写入完成", "写入失败", outcome);
        if mutated || differential || skip_blank {
            self.emit_buffer();
        }
        match (actual_differential_mode, ok) {
            (Some(DifferentialMode::Realtime), true) => {
                if mutated {
                    self.log(
                        "实时差分按擦除单元分段完成；已修改段的读出缓冲基线已失效，未变化段保持有效",
                    );
                } else {
                    self.log(
                        "实时差分按擦除单元分段完成；各段均无差异，未修改芯片；读出缓冲已更新",
                    );
                }
            }
            (Some(DifferentialMode::FullRange), true) => {
                if mutated {
                    self.log(
                        "全量差分完成；芯片已修改，读出缓冲在该范围的基线已失效；如需再次差分写入请先重新读取",
                    );
                } else {
                    self.log("全量差分完成；无差异，未修改芯片");
                }
            }
            (None, true) if skip_blank => {
                if mutated {
                    self.log(
                        "跳空写入完成；芯片已修改，读出缓冲在该范围的基线已失效；如需再次差分写入请先重新读取",
                    );
                } else {
                    self.log("跳空写入完成；写入缓冲目标范围全为 0xFF，未修改芯片");
                }
            }
            (None, _) if mutated => {
                self.log("读出缓冲在该范围已失效（芯片内容已变化）；如需再次差分写入请先重新读取");
            }
            _ => {}
        }
    }

    fn cmd_pattern_fill(
        &mut self,
        range: ByteRange,
        pattern: Vec<u8>,
        verify: bool,
        fast_verify: bool,
    ) {
        let Some(chip) = self.chip.clone() else {
            self.error("Pattern 填充失败", "尚未选择芯片");
            return;
        };
        if !self.begin_operation("Pattern 填充写入") {
            return;
        }
        let options = OperationOptions {
            verify,
            fast_verify: fast_verify && verify,
            preserve_outside: true,
            write_mode: WriteMode::Differential,
            skip_blank: false,
        };
        let mut progress = progress_callback(Arc::clone(&self.sink), &chip);
        let outcome = {
            let session = self.session.as_mut().unwrap();
            session.pattern_fill(&chip, range, &pattern, options, &mut progress)
        };
        let ok = outcome.result.is_ok();
        let mutated = outcome.report.bytes_written > 0
            || outcome.report.bytes_erased > 0
            || outcome.report.partial;
        if mutated && let Some(buffers) = self.buffers.as_mut() {
            buffers.invalidate_read(range);
        }
        let verify_pass = if verify && outcome.report.verified && ok {
            Some(true)
        } else if verify && !ok && outcome.report.verify_crc32.is_some() {
            Some(false)
        } else {
            None
        };
        let notice = WriteNotice {
            ok,
            chip_name: chip.name.clone(),
            chip_size: chip.size_bytes,
            image_name: format!("Pattern 填充 ({})", pattern_display(&pattern)),
            crc32: outcome.report.verify_crc32,
            verify_pass,
            elapsed_ms: outcome.report.elapsed_ms,
        };
        self.emit(Event::WriteCompleted(notice));
        self.finish_operation("写入完成（Pattern 填充）", "Pattern 填充失败", outcome);
        if mutated {
            self.emit_buffer();
        }
        if ok {
            self.log("Pattern 填充完成；读/写缓冲保持不变；读出缓冲该范围已失效，可点击读取刷新");
        }
    }

    fn cmd_erase(
        &mut self,
        range: ByteRange,
        verify: bool,
        preserve_outside: bool,
        skip_blank: bool,
    ) {
        let Some(chip) = self.chip.clone() else {
            self.error("擦除失败", "尚未选择芯片");
            return;
        };
        if !self.begin_operation(if skip_blank { "跳空擦除" } else { "擦除" }) {
            return;
        }
        let options = OperationOptions {
            verify,
            fast_verify: false,
            preserve_outside,
            write_mode: WriteMode::Full,
            skip_blank,
        };
        let mut progress = progress_callback(Arc::clone(&self.sink), &chip);
        let outcome = {
            let session = self.session.as_mut().unwrap();
            session.erase(&chip, range, options, &mut progress)
        };
        let ok = outcome.result.is_ok();
        let mutated = outcome.report.bytes_written > 0
            || outcome.report.bytes_erased > 0
            || outcome.report.partial;
        if mutated && let Some(buffers) = self.buffers.as_mut() {
            buffers.invalidate_read(range);
        }
        let ok_title = if skip_blank {
            "擦除完成（跳空擦除）"
        } else {
            "擦除完成"
        };
        let fail_title = if skip_blank {
            "擦除失败（跳空擦除）"
        } else {
            "擦除失败"
        };
        self.finish_operation(ok_title, fail_title, outcome);
        if mutated {
            self.emit_buffer();
        }
        if ok {
            if skip_blank {
                if mutated {
                    self.log(
                        "跳空擦除完成；芯片已修改，写入缓冲保持不变；读出缓冲该范围已失效，可点击读取刷新",
                    );
                } else {
                    self.log("跳空擦除完成；目标范围均为空白，未修改芯片");
                }
            } else {
                self.log("设备内容已擦除；写入缓冲保持不变；读出缓冲该范围已失效，可点击读取刷新");
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn preview_lines(
        &self,
        chip: &ChipSpec,
        mode: PlanMode,
        range: ByteRange,
        preserve_outside: bool,
        verify: bool,
        differential: bool,
        skip_blank: bool,
    ) -> std::result::Result<Vec<String>, Error> {
        let preview = PlanPreview::for_range(chip, mode, range, preserve_outside, verify)?;
        let mut lines = format_preview(&preview);
        if mode == PlanMode::Erase && skip_blank {
            if !matches!(chip.geometry, ChipGeometry::SpiNor { .. }) {
                return Err(Error::Unsupported(format!(
                    "{}: 跳空擦除目前仅支持 SPI NOR 芯片",
                    chip.name
                )));
            }
            lines.push(
                "擦除模式: 跳空擦除（先读取受影响的擦除单元，仅擦除其中含非 0xFF 数据的单元；空白擦除单元跳过）"
                    .into(),
            );
            lines.push(
                "提示: 执行时会先读取芯片内容用于判断，不会修改写入缓冲；非空擦除单元仍按硬件擦除单元擦除。"
                    .into(),
            );
        }
        if mode == PlanMode::Write && skip_blank {
            if differential {
                lines.push(
                    "写入模式: 跳空写入（同时勾选了差分写入，但不会自动查空；跳空路径直接编程非全 FF 页，不执行差分 RMW）"
                        .into(),
                );
            } else {
                lines.push(
                    "写入模式: 跳空写入（从写入缓冲判定并跳过全 0xFF 页，不读改写、不擦除）".into(),
                );
            }
            let Some(buffers) = &self.buffers else {
                return Err(Error::InvalidArgument("缓冲区不可用".into()));
            };
            let data = buffers
                .write_buffer()
                .get(range.offset, range.len as usize)?;
            let non_ff = data.iter().filter(|byte| **byte != 0xFF).count() as u64;
            lines.push(format!(
                "跳空数据: 写入缓冲全 0xFF 字节 {}，非 0xFF 字节 {}",
                fmt_size(data.len() as u64 - non_ff),
                fmt_size(non_ff)
            ));
            if differential {
                lines.push(
                    "提示: 不会自动查空，请先自行确认芯片为空（可先执行查空/擦除）；如芯片可能非空，请关闭“跳空”以执行差分 RMW。"
                        .into(),
                );
            } else {
                lines.push(
                    "提示: 跳空模式假设芯片在跳过区域已为空白；如不确定请先执行查空，或改为差分写入。"
                        .into(),
                );
            }
        }
        if mode == PlanMode::Write && differential && !skip_blank {
            let Some(buffers) = &self.buffers else {
                return Err(Error::InvalidArgument("缓冲区不可用".into()));
            };
            match DifferentialMode::select(buffers, range) {
                DifferentialMode::FullRange => {
                    let diff = buffers.diff_pending(range)?;
                    lines.push(
                        "写入模式: 全量差分写入（复用完整读出基线，整段比较后仅修改差异单元）"
                            .into(),
                    );
                    lines.push(format!(
                        "差分: {} 字节不同 / {} 段",
                        diff.changed_bytes,
                        diff.changed.len()
                    ));
                    lines.push(
                        "提示: 未加载/编辑的写入缓冲字节自动采用读出基线，保留已加载/编辑的目标数据。"
                            .into(),
                    );
                    if diff.is_empty() {
                        lines.push("提示: 没有新增差异，执行时不会修改芯片。".into());
                    }
                }
                DifferentialMode::Realtime => {
                    let segments = differential_segments(chip, range)?;
                    lines.push(
                        "写入模式: 实时差分写入（按擦除单元分段：逐段读取→比较→差分写入）".into(),
                    );
                    lines.push(format!(
                        "分段: {} 段（范围 0x{:X}..0x{:X}）",
                        segments.len(),
                        range.offset,
                        range.end().unwrap_or(range.offset)
                    ));
                    lines.push(
                        "提示: 逐段读取芯片补齐基线，保留写入缓冲已加载/编辑的字节，仅修改差异单元。"
                            .into(),
                    );
                }
            }
        }
        Ok(lines)
    }

    fn cmd_confirm_request(
        &self,
        action: ConfirmAction,
        range: ByteRange,
        preserve_outside: bool,
        verify: bool,
        differential: bool,
        skip_blank: bool,
    ) {
        let Some(chip) = &self.chip else {
            self.error("生成操作计划失败", "尚未选择芯片");
            return;
        };
        let mode = match action {
            ConfirmAction::Write => PlanMode::Write,
            ConfirmAction::Erase => PlanMode::Erase,
        };
        match self.preview_lines(
            chip,
            mode,
            range,
            preserve_outside,
            verify,
            differential,
            skip_blank,
        ) {
            Ok(lines) => self.emit(Event::ConfirmPreview { action, lines }),
            Err(err) => self.error("生成操作计划失败", &err.to_string()),
        }
    }

    fn cmd_read_sfdp(&mut self) {
        let Some(chip) = self.chip.clone() else {
            self.error("SFDP 读取失败", "尚未选择芯片");
            return;
        };
        if self.session.is_none() {
            self.error("SFDP 读取失败", "尚未连接编程器");
            return;
        }
        let result = self.session.as_mut().unwrap().read_sfdp(&chip);
        match result {
            Ok(sfdp) => {
                let mut lines = format_sfdp(&sfdp);
                match sfdp.apply_to_chip(&chip) {
                    Ok(refined) => {
                        lines.push("已将 SFDP 参数应用到当前芯片描述。".into());
                        self.chip = Some(refined.clone());
                        self.emit(Event::ChipSelected {
                            channel: self.event_channel(),
                            chip: ChipRow::from_chip(&refined),
                        });
                    }
                    Err(err) => lines.push(format!("未应用 SFDP 参数: {err}")),
                }
                self.log(format!(
                    "SFDP {}.{}: 密度 {}，页 {} B，擦除指令 {} 条",
                    sfdp.major,
                    sfdp.minor,
                    sfdp.density_bytes
                        .map(|d| format!("0x{d:X}"))
                        .unwrap_or_else(|| "未知".into()),
                    sfdp.page_size,
                    sfdp.erase_ops.len()
                ));
                self.emit(Event::Sfdp { lines });
            }
            Err(err) => self.error("SFDP 读取失败", &err.to_string()),
        }
    }

    fn cmd_scan_bad_blocks(&mut self) {
        let Some(chip) = self.chip.clone() else {
            self.error("坏块扫描失败", "尚未选择芯片");
            return;
        };
        if !self.begin_operation("扫描坏块") {
            return;
        }
        let result = {
            let session = self.session.as_mut().unwrap();
            session.scan_bad_blocks(&chip)
        };
        self.clear_cancel();
        match result {
            Ok(blocks) => {
                let summary = if blocks.is_empty() {
                    "未发现坏块".to_string()
                } else {
                    format!(
                        "发现 {} 个坏块: {}",
                        blocks.len(),
                        blocks
                            .iter()
                            .take(64)
                            .map(|b| b.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                self.log(summary.clone());
                self.emit(Event::BadBlocks { blocks, summary });
            }
            Err(err) => self.error("坏块扫描失败", &err.to_string()),
        }
    }

    fn cmd_benchmark(&mut self) {
        let Some(chip) = self.chip.clone() else {
            self.error("测速失败", "尚未选择芯片");
            return;
        };
        if self.session.is_none() {
            self.error("测速失败", "尚未连接编程器");
            return;
        }
        if chip.size_bytes == 0 {
            self.error("测速失败", "芯片容量为 0，无法测速");
            return;
        }
        let layout = match ImageLayout::for_chip(&chip) {
            Ok(layout) => layout,
            Err(err) => {
                self.error("测速失败", &err.to_string());
                return;
            }
        };
        let mut buffers = match DualBuffer::new(layout) {
            Ok(buffers) => buffers,
            Err(err) => {
                self.error("测速失败", &err.to_string());
                return;
            }
        };
        if !self.begin_operation("测速") {
            return;
        }
        let length = chip.size_bytes.min(1024 * 1024);
        let range = ByteRange::new(0, length);
        let mut progress = progress_callback(Arc::clone(&self.sink), &chip);
        let outcome = {
            let session = self.session.as_mut().unwrap();
            session.read(&chip, range, &mut buffers, &mut progress)
        };
        self.finish_operation("测速完成", "测速失败", outcome);
    }
}

#[cfg(windows)]
struct SleepInhibitor;

#[cfg(windows)]
impl SleepInhibitor {
    fn acquire() -> Self {
        use windows_sys::Win32::System::Power::{
            ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
        };
        // Keep the system awake while any command or operation is executing.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        }
        Self
    }
}

#[cfg(windows)]
impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Power::{ES_CONTINUOUS, SetThreadExecutionState};
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

#[cfg(not(windows))]
struct SleepInhibitor;

#[cfg(not(windows))]
impl SleepInhibitor {
    fn acquire() -> Self {
        Self
    }
}

fn format_device_entries(devices: Vec<omniprog_transport::DeviceEntry>) -> Vec<String> {
    devices
        .into_iter()
        .map(|d| format!("#{} {} · {}", d.index, d.name, d.detail))
        .collect()
}

/// Build the ordered auto-probe candidate list for one backend. Every
/// physical device becomes one candidate carrying its stable id and its
/// position in the backend's device selector, so identical devices on the
/// same backend can be assigned to distinct tabs.
fn build_auto_probe_candidates(
    backend: DriverBackend,
    devices: Vec<omniprog_transport::DeviceEntry>,
    requested_profile: &str,
) -> Vec<AutoProbeDevice> {
    let device_list = format_device_entries(devices.clone());
    let open_profile =
        omniprog_transport::resolve_profile_for_backend(backend, requested_profile).to_string();
    devices
        .into_iter()
        .enumerate()
        .map(|(position, device)| AutoProbeDevice {
            backend,
            profile_id: open_profile.clone(),
            device_id: device.id.clone(),
            device_index: device.index,
            device_position: position,
            devices: device_list.clone(),
            summary: format!(
                "{} #{} {}",
                backend.combo_label(),
                device.index,
                device.name
            ),
        })
        .collect()
}

/// Whether a tab's recorded physical device is still present in a fresh
/// enumeration. Legacy/manual sessions without a recorded id fall back to the
/// backend-level presence check.
fn device_still_present(
    connected_device_id: Option<&str>,
    devices: &[omniprog_transport::DeviceEntry],
) -> bool {
    match connected_device_id {
        Some(id) => devices.iter().any(|device| device.id == id),
        None => !devices.is_empty(),
    }
}

pub fn backend_transport_index(backend: DriverBackend) -> usize {
    match backend {
        DriverBackend::WinUsb => 1,
        DriverBackend::Libusb => 2,
        DriverBackend::Wch => 3,
        DriverBackend::Xtw5 => 4,
        DriverBackend::Xtw100 => 5,
        DriverBackend::MinproI => 8,
        DriverBackend::Ezp2025 => 9,
        DriverBackend::Ch347 => 6,
        DriverBackend::Xtw3 => 7,
    }
}

/// Keep startup auto-probe failures concise and classified as ordinary info
/// (the full backend diagnostics are shown when the user manually refreshes
/// or connects to a specific backend).
fn probe_error_brief(err: &Error) -> &'static str {
    match err {
        Error::DriverUnavailable { .. } => "驱动未就绪",
        Error::DeviceNotFound(_) => "未找到设备",
        Error::Usb(_) => "USB 访问受阻",
        _ => "探测跳过",
    }
}

fn format_hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_detection_id(id: Option<&[u8]>) -> String {
    id.map(format_hex_bytes).unwrap_or_else(|| "-".into())
}

fn progress_unit_scale(chip: &ChipSpec) -> f64 {
    match &chip.geometry {
        ChipGeometry::Microwire { org_bits, .. } => f64::from(*org_bits) / 8.0,
        _ => 1.0,
    }
}

struct ProgressSample {
    phase: String,
    elapsed_ms: u64,
    eta_ms: Option<u64>,
    rate_bytes_per_sec: Option<f64>,
}

/// Tracks phase boundaries and sub-operation resets so even a phase that
/// reports only one final progress event (for example CH347's single 64 KiB
/// SPI read chunk during differential RMW) still gets a meaningful rate
/// instead of leaving the UI read/write rate blank.
struct ProgressTracker {
    unit_scale: f64,
    started: Instant,
    phase_started: Instant,
    last_phase: String,
    last_pct: Option<u64>,
    last_at: Instant,
    last_done: u64,
    last_segment: Option<ByteRange>,
    last_event_at: Instant,
}

impl ProgressTracker {
    fn new(unit_scale: f64, started: Instant) -> Self {
        Self {
            unit_scale,
            started,
            phase_started: started,
            last_phase: String::new(),
            last_pct: None,
            last_at: started,
            last_done: 0,
            last_segment: None,
            last_event_at: started,
        }
    }

    fn sample(&mut self, p: &Progress, now: Instant) -> Option<ProgressSample> {
        let pct = (p.done.min(p.total) * 100)
            .checked_div(p.total)
            .unwrap_or(0);
        let phase = p.phase.label().to_string();
        let finished = p.total > 0 && p.done >= p.total;
        let phase_changed = phase != self.last_phase;
        let segment_changed = p.segment != self.last_segment;
        let progress_reset = p.done < self.last_done;
        let boundary = phase_changed || segment_changed || progress_reset;
        // Also refresh at least every 250 ms when the percentage stays fixed
        // (for example during the erase busy poll), so the UI elapsed clock
        // keeps moving even though the device reports no fine-grained progress.
        let periodic = now.saturating_duration_since(self.last_at) >= Duration::from_millis(250);
        let due = finished
            || boundary
            || self.last_pct.is_none()
            || (self.last_pct != Some(pct)
                && now.saturating_duration_since(self.last_at) >= Duration::from_millis(50))
            || periodic;
        if !due {
            self.last_event_at = now;
            return None;
        }
        if boundary {
            // A phase/sub-operation's only event can be its final one, so
            // approximate the new phase start from the previous event rather
            // than from this event; otherwise the elapsed time is zero and
            // the rate is discarded.
            self.phase_started = self.last_event_at;
            self.last_done = 0;
            self.last_at = self.last_event_at;
        }
        let elapsed_ms = now.saturating_duration_since(self.started).as_millis() as u64;
        let phase_elapsed = now
            .saturating_duration_since(self.phase_started)
            .as_secs_f64();
        let sample_dt = now.saturating_duration_since(self.last_at).as_secs_f64();
        let rate_bytes_per_sec = if p.total > 1 {
            let delta_bytes = p.done.saturating_sub(self.last_done) as f64 * self.unit_scale;
            if delta_bytes > 0.0 && sample_dt >= 0.001 {
                Some(delta_bytes / sample_dt)
            } else if p.done > 0 && phase_elapsed >= 0.001 {
                Some(p.done as f64 * self.unit_scale / phase_elapsed)
            } else {
                None
            }
        } else {
            None
        };
        let eta_ms = rate_bytes_per_sec.and_then(|rate| {
            if rate > 0.0 && p.total > p.done {
                let remaining_bytes = (p.total - p.done) as f64 * self.unit_scale;
                Some((remaining_bytes / rate * 1000.0).round() as u64)
            } else {
                None
            }
        });
        self.last_phase = phase.clone();
        self.last_pct = Some(pct);
        self.last_at = now;
        self.last_done = p.done;
        self.last_segment = p.segment;
        self.last_event_at = now;
        Some(ProgressSample {
            phase,
            elapsed_ms,
            eta_ms,
            rate_bytes_per_sec,
        })
    }
}

fn progress_callback(sink: EventSink, chip: &ChipSpec) -> impl FnMut(Progress) {
    let mut tracker = ProgressTracker::new(progress_unit_scale(chip), Instant::now());
    let chip_size = chip.size_bytes;
    move |p: Progress| {
        let Some(sample) = tracker.sample(&p, Instant::now()) else {
            return;
        };
        sink(Event::Progress {
            phase: sample.phase,
            done: p.done,
            total: p.total,
            message: p.message.unwrap_or_default(),
            elapsed_ms: sample.elapsed_ms,
            eta_ms: sample.eta_ms,
            rate_bytes_per_sec: sample.rate_bytes_per_sec,
            offset: p.offset,
            segment: p.segment,
            chip_size,
        });
    }
}

/// Reduce the internal write-source label (for example
/// `已加载 firmware.bin (+0x0)`) to the file name shown in completion notices.
fn write_image_source_label(source: &str) -> String {
    let trimmed = source.trim();
    for prefix in ["已加载 ", "已插入 "] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let name = rest
                .split_once(" (+")
                .map(|(name, _)| name)
                .or_else(|| rest.split_once(" @").map(|(name, _)| name))
                .unwrap_or(rest)
                .trim();
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    if trimmed.is_empty() {
        "未知".to_string()
    } else {
        trimmed.to_string()
    }
}

fn pattern_display(pattern: &[u8]) -> String {
    let shown = pattern
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    if pattern.len() > 16 {
        format!("{shown} …")
    } else {
        shown
    }
}

fn kind_label(kind: OperationKind) -> &'static str {
    match kind {
        OperationKind::Read => "读取",
        OperationKind::Write => "写入",
        OperationKind::Erase => "擦除",
        OperationKind::Verify => "校验",
        OperationKind::BlankCheck => "查空",
        OperationKind::PatternCheck => "图案检查",
        OperationKind::Copy => "复制",
    }
}

fn format_report(report: &OperationReport) -> Vec<String> {
    let mut lines = vec![
        format!(
            "类型: {}   范围: 0x{:X} - 0x{:X} ({})",
            kind_label(report.kind),
            report.target.offset,
            report.target.end().unwrap_or(report.target.offset),
            fmt_size(report.target.len)
        ),
        format!(
            "耗时: {} ms   有效吞吐: {:.1} KiB/s",
            report.elapsed_ms,
            report.throughput_bytes_per_sec(
                report.bytes_read + report.bytes_written + report.bytes_erased
            ) / 1024.0
        ),
        format!(
            "读取: {}   写入: {}   擦除: {}",
            fmt_size(report.bytes_read),
            fmt_size(report.bytes_written),
            fmt_size(report.bytes_erased)
        ),
        format!(
            "USB 传输: {} 次   OUT {} B   IN {} B   延时 {} ms",
            report.stats.usb_transfers,
            report.stats.bytes_out,
            report.stats.bytes_in,
            report.stats.delay_us / 1000
        ),
        format!(
            "校验: {}   跳过未变单元: {}",
            if report.verified {
                "通过"
            } else {
                "未校验/失败"
            },
            report.skipped_units
        ),
    ];
    if let Some(crc) = report.verify_crc32 {
        lines.push(format!("校验读回 CRC32: 0x{crc:08X}"));
    }
    if let Some(result) = &report.verify_result {
        lines.push("缓冲区校验结果:".to_string());
        lines.push(format!(
            "  读出缓冲: {}",
            format_verify_buffer_status(result.read_buffer)
        ));
        lines.push(format!(
            "  写入缓冲: {}",
            format_verify_buffer_status(result.write_buffer)
        ));
    }
    if report.skipped_blank_pages > 0 {
        lines.push(format!(
            "跳空跳过: {} 页（{}）",
            report.skipped_blank_pages,
            fmt_size(report.skipped_blank_bytes)
        ));
    }
    if report.skipped_blank_erase_units > 0 {
        lines.push(format!(
            "跳空擦除跳过: {} 个擦除单元（{}）",
            report.skipped_blank_erase_units,
            fmt_size(report.skipped_blank_erase_bytes)
        ));
    }
    if let Some(mode) = report.differential_mode {
        lines.push(format!(
            "差分模式: {}",
            match mode {
                DifferentialMode::FullRange => "全量差分（复用完整读出基线）",
                DifferentialMode::Realtime => "实时差分（按擦除单元分段读取）",
            }
        ));
    }
    if let Some(backup) = &report.backup {
        lines.push(format!(
            "已捕获备份: main {} B, spare {} B（{} 块）",
            backup.main_bytes(),
            backup.spare_bytes(),
            backup.blocks.len()
        ));
    }
    if !report.bad_blocks.is_empty() {
        lines.push(format!(
            "坏块: {} 个 [{}]",
            report.bad_blocks.len(),
            report
                .bad_blocks
                .iter()
                .take(32)
                .map(|b| b.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if report.ecc_corrected_pages > 0 {
        lines.push(format!("ECC 已纠正页数: {}", report.ecc_corrected_pages));
    }
    for note in &report.notes {
        lines.push(format!("提示: {note}"));
    }
    lines
}

fn format_verify_buffer_status(status: BufferVerifyStatus) -> String {
    match status {
        BufferVerifyStatus::NotCovered => "未覆盖（该范围尚未从芯片读取，未参与比对）".to_string(),
        BufferVerifyStatus::Match { checked_bytes } => {
            format!("一致（比较 {checked_bytes} B）")
        }
        BufferVerifyStatus::Mismatch {
            checked_bytes,
            mismatch_bytes,
            first_mismatch,
        } => format!(
            "不一致（{mismatch_bytes} B 不同 / 比较 {checked_bytes} B；首个差异 0x{:X}: 缓冲 0x{:02X}，芯片 0x{:02X}）",
            first_mismatch.offset, first_mismatch.expected, first_mismatch.actual
        ),
        BufferVerifyStatus::CrcMismatch {
            checked_bytes,
            expected_crc32,
            actual_crc32,
        } => format!(
            "不一致（CRC32 不同 / 比较 {checked_bytes} B；缓冲 CRC32=0x{expected_crc32:08X}，芯片 CRC32=0x{actual_crc32:08X}）"
        ),
    }
}

fn format_preview(preview: &PlanPreview) -> Vec<String> {
    let mode = match preview.mode {
        PlanMode::Write => "写入",
        PlanMode::Erase => "擦除",
    };
    let mut lines = vec![
        format!(
            "操作: {mode}   目标范围: 0x{:X} - 0x{:X} ({})",
            preview.target.offset,
            preview.target.end().unwrap_or(preview.target.offset),
            fmt_size(preview.target.len)
        ),
        format!(
            "受影响单元: {} 个，共 {}（0x{:X}）",
            preview.affected_units,
            fmt_size(preview.unit_bytes),
            preview.unit_bytes
        ),
        format!(
            "受影响单元: {}   写回: {}   校验: {}",
            fmt_size(preview.backup_bytes),
            fmt_size(preview.program_bytes_estimate),
            fmt_size(preview.verify_bytes_estimate)
        ),
        format!(
            "擦除语义: {}",
            if preview.preserve_outside {
                "preserve_outside=true（保留范围外数据）"
            } else {
                "preserve_outside=false（同擦除单元内的范围外数据也会被擦除）"
            }
        ),
    ];
    for note in &preview.notes {
        lines.push(format!("提示: {note}"));
    }
    lines
}

fn format_sfdp(sfdp: &Sfdp) -> Vec<String> {
    let mut lines = vec![format!("SFDP 版本: {}.{}", sfdp.major, sfdp.minor)];
    lines.push(format!(
        "参数头: {} 个 [{}]",
        sfdp.params.len(),
        sfdp.params
            .iter()
            .map(|p| format!(
                "{:04X} v{}.{} ({} dwords @ 0x{:X})",
                p.id, p.major, p.minor, p.length_dwords, p.pointer
            ))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    lines.push(format!(
        "密度: {}",
        sfdp.density_bytes
            .map(|d| format!("0x{d:X} ({})", fmt_size(d)))
            .unwrap_or_else(|| "未知".into())
    ));
    lines.push(format!(
        "地址宽度: {}",
        sfdp.address_bytes
            .map(|b| format!("{b} 字节"))
            .unwrap_or_else(|| "未知".into())
    ));
    lines.push(format!("页大小: {} B", sfdp.page_size));
    lines.push(format!(
        "擦除指令: {}",
        if sfdp.erase_ops.is_empty() {
            "未知".to_string()
        } else {
            sfdp.erase_ops
                .iter()
                .map(|op| format!("{} @ 0x{:02X}", fmt_size(op.size), op.opcode))
                .collect::<Vec<_>>()
                .join(", ")
        }
    ));
    lines.push(format!(
        "扇区映射表: {}",
        if sfdp.has_sector_map {
            "存在（当前版本未解析）"
        } else {
            "不存在"
        }
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniprog_core::control::Phase;
    use omniprog_testkit::samples::spi_nor_chip;

    fn progress_with_segment(
        phase: Phase,
        done: u64,
        total: u64,
        segment: Option<ByteRange>,
    ) -> Progress {
        Progress {
            phase,
            done,
            total,
            message: None,
            offset: None,
            segment,
        }
    }

    #[test]
    fn progress_rate_is_computed_for_single_event_read_phase() {
        let started = Instant::now();
        let mut tracker = ProgressTracker::new(1.0, started);
        let read = progress_with_segment(Phase::Reading, 65536, 65536, None);
        let sample = tracker
            .sample(&read, started + Duration::from_millis(18))
            .expect("first phase event must be emitted");
        assert_eq!(sample.phase, "reading");
        let rate = sample.rate_bytes_per_sec.expect("single-event read rate");
        let expected = 65536.0 / 0.018;
        assert!(
            (rate - expected).abs() < 1.0,
            "rate {rate} should match {expected}"
        );
        assert_eq!(sample.eta_ms, None);
    }

    #[test]
    fn progress_rate_tracks_ch347_differential_rmw_phases() {
        let started = Instant::now();
        let mut tracker = ProgressTracker::new(1.0, started);
        let t = |ms| started + Duration::from_millis(ms);
        let segment = Some(ByteRange::new(0, 65536));

        let read = progress_with_segment(Phase::Reading, 65536, 65536, segment);
        let sample = tracker.sample(&read, t(18)).unwrap();
        let read_rate = sample.rate_bytes_per_sec.unwrap();
        assert!(
            (read_rate - 65536.0 / 0.018).abs() < 1.0,
            "baseline read rate {read_rate}"
        );

        let erase = progress_with_segment(Phase::Erasing, 65536, 65536, segment);
        let sample = tracker.sample(&erase, t(238)).unwrap();
        let erase_rate = sample.rate_bytes_per_sec.unwrap();
        assert!(
            (erase_rate - 65536.0 / 0.220).abs() < 1.0,
            "erase rate {erase_rate}"
        );

        let first_page = progress_with_segment(Phase::Programming, 256, 65536, segment);
        let sample = tracker.sample(&first_page, t(239)).unwrap();
        let first_write_rate = sample.rate_bytes_per_sec.unwrap();
        assert!(
            (first_write_rate - 256.0 / 0.001).abs() < 1.0,
            "first page write rate {first_write_rate}"
        );

        let mid_pages = progress_with_segment(Phase::Programming, 12800, 65536, segment);
        let sample = tracker.sample(&mid_pages, t(289)).unwrap();
        let mid_write_rate = sample.rate_bytes_per_sec.unwrap();
        let expected_mid = (12800.0 - 256.0) / 0.050;
        assert!(
            (mid_write_rate - expected_mid).abs() < 1.0,
            "mid write rate {mid_write_rate} should match {expected_mid}"
        );

        let verify = progress_with_segment(Phase::Verifying, 65536, 65536, segment);
        let sample = tracker.sample(&verify, t(307)).unwrap();
        let verify_rate = sample.rate_bytes_per_sec.unwrap();
        assert!(
            (verify_rate - 65536.0 / 0.018).abs() < 1.0,
            "verify read rate {verify_rate}"
        );
    }

    #[test]
    fn progress_rate_resets_between_same_phase_segments() {
        let started = Instant::now();
        let mut tracker = ProgressTracker::new(1.0, started);
        let t = |ms| started + Duration::from_millis(ms);
        let segment_a = Some(ByteRange::new(0, 4096));
        let segment_b = Some(ByteRange::new(4096, 4096));

        let first = progress_with_segment(Phase::Reading, 4096, 4096, segment_a);
        let sample = tracker.sample(&first, t(2)).unwrap();
        let first_rate = sample.rate_bytes_per_sec.unwrap();
        assert!((first_rate - 4096.0 / 0.002).abs() < 1.0);

        let second = progress_with_segment(Phase::Reading, 4096, 4096, segment_b);
        let sample = tracker.sample(&second, t(4)).unwrap();
        let second_rate = sample.rate_bytes_per_sec.unwrap();
        assert!(
            (second_rate - 4096.0 / 0.002).abs() < 1.0,
            "second same-phase segment rate {second_rate} must not average with the first"
        );
    }

    fn worker_with_mock(id: Option<[u8; 3]>) -> (Worker, Arc<Mutex<Vec<Event>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink_events = Arc::clone(&events);
        let sink: EventSink = Arc::new(move |event| {
            sink_events.lock().unwrap().push(event);
        });
        let mut worker = Worker::new(sink, Arc::new(Mutex::new(None)));
        let mut device = spi_nor_chip(64 * 1024, 4096, false);
        device.jedec_id = id;
        let mock = MockProgrammer::for_chip(&device).unwrap();
        worker.session = Some(ProgrammerSession::new(Box::new(mock)));
        worker.transport = Some(Transport::Real);
        worker.chip = None;
        worker.buffers = None;
        (worker, events)
    }

    #[test]
    fn auto_probe_selects_unique_database_match() {
        let db = ChipDatabase::bundled().unwrap();
        let target = db
            .chips()
            .iter()
            .find(|c| {
                c.family == ChipFamily::SpiNor
                    && c.jedec_id.is_some_and(|id| {
                        db.by_jedec(id)
                            .iter()
                            .filter(|x| x.family == ChipFamily::SpiNor)
                            .count()
                            == 1
                    })
            })
            .cloned()
            .expect("unique SPI NOR in bundled database");
        let (mut worker, events) = worker_with_mock(target.jedec_id);

        worker.auto_probe_after_connect();

        assert_eq!(worker.chip.as_ref().map(|c| c.id), Some(target.id));
        let events = events.lock().unwrap();
        assert!(events.iter().any(
            |event| matches!(event, Event::Detection { candidates, .. } if candidates.len() == 1)
        ));
        assert!(events.iter().any(
            |event| matches!(event, Event::ChipSelected { chip, .. } if chip.id == target.id)
        ));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Log(line) if line.contains("唯一匹配")))
        );
    }

    #[test]
    fn detect_chip_selects_unique_database_match() {
        let db = ChipDatabase::bundled().unwrap();
        let target = db
            .chips()
            .iter()
            .find(|c| {
                c.family == ChipFamily::SpiNor
                    && c.jedec_id.is_some_and(|id| {
                        db.by_jedec(id)
                            .iter()
                            .filter(|x| x.family == ChipFamily::SpiNor)
                            .count()
                            == 1
                    })
            })
            .cloned()
            .expect("unique SPI NOR in bundled database");
        let (mut worker, events) = worker_with_mock(target.jedec_id);

        worker.cmd_detect_chip();

        assert_eq!(worker.chip.as_ref().map(|c| c.id), Some(target.id));
        let events = events.lock().unwrap();
        assert!(events.iter().any(
            |event| matches!(event, Event::Detection { candidates, .. } if candidates.len() == 1)
        ));
        assert!(events.iter().any(
            |event| matches!(event, Event::ChipSelected { chip, .. } if chip.id == target.id)
        ));
        assert!(
            events.iter().any(
                |event| matches!(event, Event::Log(line) if line.contains("芯片检测: 唯一匹配"))
            )
        );
    }

    #[test]
    fn auto_probe_leaves_chip_unselected_without_match() {
        let (mut worker, events) = worker_with_mock(Some([0x12, 0x34, 0x56]));

        worker.auto_probe_after_connect();

        assert!(worker.chip.is_none());
        let events = events.lock().unwrap();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ChipSelected { .. }))
        );
        assert!(events.iter().any(
            |event| matches!(event, Event::Detection { candidates, .. } if candidates.is_empty())
        ));
        assert!(
            events.iter().any(
                |event| matches!(event, Event::Log(line) if line.contains("无匹配，保持未选择"))
            )
        );
        assert_eq!(
            events
                .iter()
                .filter(
                    |event| matches!(event, Event::Log(line) if line.starts_with("自动探测 SPI"))
                )
                .count(),
            2,
            "both NOR and NAND probes should be attempted"
        );
    }

    #[test]
    fn buffer_edit_paste_insert_and_fill_update_write_buffer() {
        let (mut worker, _events) = worker_with_mock(Some([0xEF, 0x40, 0x15]));
        worker.apply_selected_chip(spi_nor_chip(0x1000, 0x1000, false));

        worker.cmd_write_buffer(BufferRegion::Main, 4, &[0xAA, 0xBB]);
        {
            let buffers = worker.buffers.as_ref().unwrap();
            assert_eq!(buffers.write_buffer().get(4, 2).unwrap(), &[0xAA, 0xBB]);
        }

        // Overwrite paste replaces selected bytes without shifting.
        worker.cmd_paste_buffer(BufferRegion::Main, 4, &[0x01, 0x02], false);
        {
            let buffers = worker.buffers.as_ref().unwrap();
            assert_eq!(buffers.write_buffer().get(4, 2).unwrap(), &[0x01, 0x02]);
            assert_eq!(buffers.write_buffer().get(6, 1).unwrap(), &[0xFF]);
        }

        // Insert paste shifts the tail right and truncates at the plane end.
        worker.cmd_paste_buffer(BufferRegion::Main, 4, &[0x10, 0x20], true);
        {
            let buffers = worker.buffers.as_ref().unwrap();
            assert_eq!(
                buffers.write_buffer().get(4, 4).unwrap(),
                &[0x10, 0x20, 0x01, 0x02]
            );
        }

        worker.cmd_fill_buffer(
            BufferRegion::Main,
            ByteRange::new(0x20, 4),
            FillPattern::Byte(0x0A),
            0,
        );
        {
            let buffers = worker.buffers.as_ref().unwrap();
            assert_eq!(buffers.write_buffer().get(0x20, 4).unwrap(), &[0x0A; 4]);
        }

        // Word fill aligns an odd offset down and writes little-endian words.
        worker.cmd_fill_buffer(
            BufferRegion::Main,
            ByteRange::new(0x21, 4),
            FillPattern::Word(0x1234),
            0,
        );
        {
            let buffers = worker.buffers.as_ref().unwrap();
            assert_eq!(
                buffers.write_buffer().get(0x20, 4).unwrap(),
                &[0x34, 0x12, 0x34, 0x12]
            );
        }

        // Random fill never produces 0xFF.
        worker.cmd_fill_buffer(
            BufferRegion::Main,
            ByteRange::new(0x30, 16),
            FillPattern::Random,
            0x1234_5678,
        );
        {
            let buffers = worker.buffers.as_ref().unwrap();
            let random = buffers.write_buffer().get(0x30, 16).unwrap();
            assert!(random.iter().all(|byte| *byte != 0xFF));
        }

        // Serial number patches four little-endian bytes into the write buffer.
        worker.cmd_write_serial_number(0x40, 0x1234_5678);
        {
            let buffers = worker.buffers.as_ref().unwrap();
            assert_eq!(
                buffers.write_buffer().get(0x40, 4).unwrap(),
                &[0x78, 0x56, 0x34, 0x12]
            );
        }
    }

    #[test]
    fn manual_read_logs_all_ff_selection() {
        let (mut worker, events) = worker_with_mock(Some([0xEF, 0x40, 0x15]));
        worker.apply_selected_chip(spi_nor_chip(0x1000, 0x1000, false));

        worker.cmd_read(ByteRange::new(0, 0x100));

        let events = events.lock().unwrap();
        assert!(events.iter().any(|event| {
            matches!(event, Event::Log(line) if line == "选区读取结果全为 0xFF（全空）")
        }));
    }

    #[test]
    fn chip_row_summarizes_legacy_source_without_raw_metadata_in_detail() {
        let db = ChipDatabase::bundled().unwrap();
        let chip = db
            .search("W25Q256FV", Some(ChipFamily::SpiNor))
            .into_iter()
            .next()
            .expect("W25Q256FV");
        let row = ChipRow::from_chip(chip);

        assert!(row.summary.contains("W25Q256FV"), "{}", row.summary);
        assert!(
            row.detail.contains("来源: IMSProg.Dat 1 条"),
            "{}",
            row.detail
        );
        assert!(!row.detail.contains("来源详情"));
        assert!(!row.detail.contains("NeoProgrammer"));
        assert!(!row.detail.contains("XTW5"));
    }

    #[test]
    fn chip_row_without_metadata_has_no_detail_panel() {
        let db = ChipDatabase::bundled().unwrap();
        let chip = db
            .chips()
            .iter()
            .find(|chip| chip.metadata.is_empty())
            .expect("chip without metadata");
        let row = ChipRow::from_chip(chip);
        assert!(
            row.detail.contains("来源: IMSProg.Dat 1 条"),
            "{}",
            row.detail
        );
        assert!(row.source_details.is_empty());
    }

    #[test]
    fn chip_change_keeps_same_capacity_and_pads_growth_with_ff() {
        let (mut worker, events) = worker_with_mock(Some([0xEF, 0x40, 0x15]));
        worker.apply_selected_chip(spi_nor_chip(0x1000, 0x1000, false));
        worker.cmd_write_buffer(BufferRegion::Main, 0x20, &[0xAA, 0xBB]);

        // Same capacity, different chip: contents stay untouched.
        let mut same = spi_nor_chip(0x1000, 0x1000, false);
        same.id = 77;
        same.name = "OTHER25Q".into();
        worker.apply_selected_chip(same);
        {
            let buffers = worker.buffers.as_ref().unwrap();
            assert_eq!(buffers.layout().main_size, 0x1000);
            assert_eq!(buffers.write_buffer().get(0x20, 2).unwrap(), &[0xAA, 0xBB]);
        }

        // Larger chip: keep the prefix and pad the new tail with 0xFF.
        let mut larger = spi_nor_chip(0x2000, 0x1000, false);
        larger.id = 78;
        worker.apply_selected_chip(larger);
        {
            let buffers = worker.buffers.as_ref().unwrap();
            assert_eq!(buffers.layout().main_size, 0x2000);
            assert_eq!(buffers.read_buffer().main().len(), 0x2000);
            assert_eq!(buffers.write_buffer().get(0x20, 2).unwrap(), &[0xAA, 0xBB]);
            assert!(
                buffers
                    .write_buffer()
                    .get(0x1F00, 0x100)
                    .unwrap()
                    .iter()
                    .all(|b| *b == 0xFF)
            );
        }
        let events = events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Log(line) if line.contains("末尾补 0xFF")))
        );
    }

    #[test]
    fn chip_shrink_prompts_and_respects_prefix_or_clear_choice() {
        let (mut worker, events) = worker_with_mock(Some([0xEF, 0x40, 0x15]));
        worker.apply_selected_chip(spi_nor_chip(0x2000, 0x1000, false));
        worker.cmd_write_buffer(BufferRegion::Main, 0x10, &[0x11, 0x22]);
        worker.cmd_write_buffer(BufferRegion::Main, 0x1F00, &[0x33, 0x44]);

        let mut smaller = spi_nor_chip(0x1000, 0x1000, false);
        smaller.id = 88;
        worker.apply_selected_chip(smaller.clone());
        // The old buffers stay intact until the user answers the prompt.
        assert_eq!(worker.buffers.as_ref().unwrap().layout().main_size, 0x2000);
        {
            let events = events.lock().unwrap();
            assert!(events.iter().any(|event| matches!(
                event,
                Event::BufferShrinkPrompt {
                    old_size: 0x2000,
                    new_size: 0x1000,
                    ..
                }
            )));
        }

        worker.cmd_resolve_buffer_shrink(true);
        {
            let buffers = worker.buffers.as_ref().unwrap();
            assert_eq!(buffers.layout().main_size, 0x1000);
            assert_eq!(buffers.write_buffer().get(0x10, 2).unwrap(), &[0x11, 0x22]);
            assert!(buffers.write_buffer().get(0x1000, 1).is_err());
            // The truncated edit range is clipped away as well.
            assert!(
                buffers
                    .write_buffer()
                    .written_ranges()
                    .iter()
                    .all(|range| range.offset < 0x1000)
            );
        }

        // Clear choice resets both buffers to 0xFF at the new capacity.
        let mut bigger = spi_nor_chip(0x2000, 0x1000, false);
        bigger.id = 89;
        worker.apply_selected_chip(bigger);
        worker.cmd_write_buffer(BufferRegion::Main, 0x10, &[0x55]);
        worker.apply_selected_chip(smaller);
        worker.cmd_resolve_buffer_shrink(false);
        {
            let buffers = worker.buffers.as_ref().unwrap();
            assert_eq!(buffers.layout().main_size, 0x1000);
            assert!(buffers.is_pristine());
            assert!(buffers.write_buffer().main().iter().all(|b| *b == 0xFF));
        }
    }

    #[test]
    fn chip_shrink_with_pristine_buffers_resets_without_prompt() {
        let (mut worker, events) = worker_with_mock(Some([0xEF, 0x40, 0x15]));
        worker.apply_selected_chip(spi_nor_chip(0x2000, 0x1000, false));
        let mut smaller = spi_nor_chip(0x1000, 0x1000, false);
        smaller.id = 91;
        worker.apply_selected_chip(smaller);
        assert_eq!(worker.buffers.as_ref().unwrap().layout().main_size, 0x1000);
        let events = events.lock().unwrap();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::BufferShrinkPrompt { .. }))
        );
    }

    #[test]
    fn chip_row_exposes_voltage_for_1v8_linkage() {
        let mut chip = spi_nor_chip(0x1000, 0x1000, false);
        chip.voltage = Voltage::V1_8;
        assert_eq!(ChipRow::from_chip(&chip).voltage, Voltage::V1_8);
    }

    #[test]
    fn tab_switch_preserves_independent_programmer_state() {
        let (mut worker, events) = worker_with_mock(Some([0xEF, 0x40, 0x15]));
        let mut chip_a = spi_nor_chip(0x1000, 0x1000, false);
        chip_a.id = 101;
        chip_a.name = "TAB_A".into();
        worker.apply_selected_chip(chip_a);
        worker.cmd_write_buffer(BufferRegion::Main, 0x20, &[0xAA, 0x55]);

        worker.cmd_switch_tab(1);
        assert!(worker.session.is_none());
        assert!(worker.chip.is_none());
        assert!(worker.buffers.is_none());

        let mut chip_b = spi_nor_chip(0x2000, 0x1000, false);
        chip_b.id = 102;
        chip_b.name = "TAB_B".into();
        worker.apply_selected_chip(chip_b);
        worker.cmd_write_buffer(BufferRegion::Main, 0x40, &[0x12, 0x34, 0x56]);

        worker.cmd_switch_tab(0);
        assert!(worker.session.is_some());
        assert_eq!(worker.chip.as_ref().unwrap().name, "TAB_A");
        assert_eq!(
            worker
                .buffers
                .as_ref()
                .unwrap()
                .write_buffer()
                .get(0x20, 2)
                .unwrap(),
            &[0xAA, 0x55]
        );

        worker.cmd_switch_tab(1);
        assert!(worker.session.is_none());
        assert_eq!(worker.chip.as_ref().unwrap().name, "TAB_B");
        assert_eq!(
            worker
                .buffers
                .as_ref()
                .unwrap()
                .write_buffer()
                .get(0x40, 3)
                .unwrap(),
            &[0x12, 0x34, 0x56]
        );

        let events = events.lock().unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            Event::TabSwitched {
                tab: 0,
                connected: true
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::TabSwitched {
                tab: 1,
                connected: false
            }
        )));
    }

    #[test]
    fn mock_connect_and_disconnect_keep_buffers() {
        let (mut worker, _events) = worker_with_mock(Some([0xEF, 0x40, 0x15]));
        worker.apply_selected_chip(spi_nor_chip(0x1000, 0x1000, false));
        worker.cmd_write_buffer(BufferRegion::Main, 0x30, &[0x5A, 0xA5]);

        worker.cmd_disconnect();
        worker.cmd_connect(true, DriverBackend::WinUsb, "ch341a_3v3".into(), None, None);

        let buffers = worker.buffers.as_ref().unwrap();
        assert_eq!(buffers.layout().main_size, 0x1000);
        assert_eq!(buffers.write_buffer().get(0x30, 2).unwrap(), &[0x5A, 0xA5]);
        assert!(worker.chip.is_some());
    }

    #[test]
    fn tracked_device_identity_distinguishes_identical_programmers() {
        let devices = vec![
            omniprog_transport::DeviceEntry {
                index: 0,
                id: "ezp2025:path-a".into(),
                name: "EZP2025".into(),
                detail: String::new(),
            },
            omniprog_transport::DeviceEntry {
                index: 1,
                id: "ezp2025:path-b".into(),
                name: "EZP2025".into(),
                detail: String::new(),
            },
        ];
        assert!(device_still_present(Some("ezp2025:path-a"), &devices));
        assert!(device_still_present(Some("ezp2025:path-b"), &devices));
        assert!(!device_still_present(Some("ezp2025:path-c"), &devices));
        assert!(device_still_present(None, &devices));
        assert!(!device_still_present(None, &[]));
        assert!(!device_still_present(Some("ezp2025:path-a"), &[]));
    }

    #[test]
    fn backend_transport_indices_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for backend in DriverBackend::ALL {
            let index = backend_transport_index(backend);
            assert!((1..=9).contains(&index));
            assert!(seen.insert(index), "duplicate transport index {index}");
        }
    }

    #[test]
    fn auto_probe_candidates_keep_distinct_ids_for_identical_devices() {
        let devices = vec![
            omniprog_transport::DeviceEntry {
                index: 0,
                id: "ezp2025:path-a".into(),
                name: "EZP2025".into(),
                detail: "first".into(),
            },
            omniprog_transport::DeviceEntry {
                index: 1,
                id: "ezp2025:path-b".into(),
                name: "EZP2025".into(),
                detail: "second".into(),
            },
        ];
        let candidates =
            build_auto_probe_candidates(DriverBackend::Ezp2025, devices, "ezp2025_1v8_adapter");
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].device_id, "ezp2025:path-a");
        assert_eq!(candidates[1].device_id, "ezp2025:path-b");
        assert_eq!(candidates[0].device_position, 0);
        assert_eq!(candidates[1].device_position, 1);
        assert_eq!(candidates[0].device_index, 0);
        assert_eq!(candidates[1].device_index, 1);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.backend == DriverBackend::Ezp2025)
        );
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.profile_id == "ezp2025_1v8_adapter")
        );
    }

    #[test]
    fn auto_probe_candidates_fall_back_to_backend_profile() {
        let devices = vec![omniprog_transport::DeviceEntry {
            index: 0,
            id: "ch347:path".into(),
            name: "CH347T".into(),
            detail: String::new(),
        }];
        let candidates =
            build_auto_probe_candidates(DriverBackend::Ch347, devices, "ezp2025_1v8_adapter");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].profile_id, "ch347_3v3");
    }
}
