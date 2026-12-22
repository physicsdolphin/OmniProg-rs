// SPDX-License-Identifier: GPL-3.0-or-later
//! Background core service.
//!
//! The worker thread exclusively owns the programmer session, the selected
//! chip description and the working image. The UI sends commands over an mpsc
//! channel and receives [`Event`] values through a thread-safe sink. All USB,
//! protocol and file I/O happens here, never on the UI thread.

use omniprog_core::buffer::DualBuffer;
use omniprog_core::bus::{
    MemoryPattern, SpiChannelSetting, SpiChannelState, SpiSpeed, SpiVcc, spi_channel_label,
};
use omniprog_core::control::{CancelToken, Progress};
use omniprog_core::database::ChipDatabase;
use omniprog_core::error::Error;
use omniprog_core::fmt_size;
use omniprog_core::image::ImageLayout;
use omniprog_core::model::{ChipFamily, ChipGeometry, ChipSpec};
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

#[derive(Debug, Clone)]
pub enum Command {
    RefreshDevices {
        backend: DriverBackend,
    },
    Connect {
        mock: bool,
        backend: DriverBackend,
        profile_id: String,
        device: Option<usize>,
    },
    /// Probe real CH341A driver backends in turn and connect once; fall back
    /// to the mock programmer when no physical device is accessible.
    AutoConnect {
        profile_id: String,
    },
    Disconnect,
    /// Change the connected XTW-5's target SPI clock.
    SetSpiSpeed {
        speed: SpiSpeed,
    },
    /// Select the XTW-5 SPI channel explicitly (auto or fixed channel 0/1).
    SetXtwChannel {
        setting: SpiChannelSetting,
    },
    /// Override the XTW-5 `0x39` voltage_code byte (None = follow chip).
    SetXtwVcc {
        vcc: Option<SpiVcc>,
    },
    /// Auto-train the XTW-5 target SPI clock on a 4 KiB non-FF reference
    /// segment and select the highest stable rate.
    TrainXtwSpi,
    /// Enable/disable doubling the XTW-5 write-data SPI clock (v14 `.8B`).
    SetXtwWriteBoost {
        enabled: bool,
    },
    /// Enable/disable doubling the XTW-5 read-data SPI clock (v16 `.8R`).
    SetXtwReadBoost {
        enabled: bool,
    },
    /// Flash an XTW-5 `.iap` application firmware package via BOOT mode.
    FlashXtw5Firmware {
        path: PathBuf,
    },
    /// Production copy the full chip from one XTW-5 SPI channel to the other
    /// using a differential RMW write on the destination chip.
    ProductionCopy {
        source_channel: u8,
        destination_channel: u8,
    },
    /// CH341A or XTW-5 USB device arrived or was removed (from OS notifications).
    UsbDeviceChanged {
        arrived: bool,
        xtw5: bool,
    },
    SearchChips {
        query: String,
        family: Option<ChipFamily>,
        limit: usize,
    },
    SelectChip(usize),
    DetectChip,
    DetectNor,
    DetectNand,
    ProbeI2c,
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
    SaveFile {
        path: PathBuf,
        range: ByteRange,
        source: BufferSource,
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
    /// Fill a range of the write buffer with one byte value.
    FillBuffer {
        region: BufferRegion,
        range: ByteRange,
        value: u8,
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
    Preview {
        mode: PlanMode,
        range: ByteRange,
        preserve_outside: bool,
        verify: bool,
        differential: bool,
        skip_blank: bool,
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
    },
    ReadSfdp,
    ScanBadBlocks,
    Benchmark,
    SaveBackup {
        dir: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub struct ChipRow {
    pub id: usize,
    pub family: ChipFamily,
    pub size: u64,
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
    /// Selected interface entry (0 = Mock, 1 = WinUSB, 2 = libusb, 3 = WCH)
    /// together with the device list currently visible through it.
    TransportSelected {
        transport_index: usize,
        devices: Vec<String>,
    },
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
    },
    Disconnected,
    SpiSpeedApplied {
        speed: SpiSpeed,
        ok: bool,
    },
    XtwVccApplied {
        vcc: Option<SpiVcc>,
        ok: bool,
    },
    SpiTrainingFinished {
        speed: SpiSpeed,
        /// Whether the 36 MHz (18 MHz + read boost) candidate passed and is
        /// now active on the programmer.
        read_boost: bool,
    },
    /// Auto training failed or was cancelled, so the UI must leave Auto train
    /// mode and return to the previous manual speed.
    SpiTrainingFailed,
    XtwWriteBoostApplied {
        enabled: bool,
        ok: bool,
    },
    XtwReadBoostApplied {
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
    Detection {
        channel: u8,
        family: String,
        id: String,
        candidates: Vec<ChipRow>,
        notes: Vec<String>,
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
    Preview {
        lines: Vec<String>,
    },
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
        if !link.contains("VID_1A86") {
            return 0;
        }
        let xtw5 = if link.contains("PID_5512") {
            false
        } else if link.contains("PID_1001") {
            true
        } else {
            return 0;
        };
        // The callback runs on an OS thread; mpsc::Sender::send is non-blocking.
        let context = unsafe { &*(context as *const NotificationContext) };
        let _ = context.tx.send(Command::UsbDeviceChanged { arrived, xtw5 });
        0
    }

    let context = Box::into_raw(Box::new(NotificationContext { tx })) as *const std::ffi::c_void;
    let filter = CM_NOTIFY_FILTER {
        cbSize: std::mem::size_of::<CM_NOTIFY_FILTER>() as u32,
        Flags: 0,
        FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
        Reserved: 0,
        u: CM_NOTIFY_FILTER_0 {
            DeviceInterface: CM_NOTIFY_FILTER_0_0 {
                ClassGuid: USB_DEVICE_INTERFACE_GUID,
            },
        },
    };
    let mut notify = std::ptr::null_mut();
    let rc = unsafe { CM_Register_Notification(&filter, context, Some(callback), &mut notify) };
    if rc != 0 || notify.is_null() {
        // Registration failed, so the callback can never run.
        unsafe {
            drop(Box::from_raw(context as *mut NotificationContext));
        }
    }
    // On success the context and notification handle live for the process
    // lifetime; the OS reclaims both at exit.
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

struct Worker {
    sink: EventSink,
    cancel_slot: Arc<Mutex<Option<CancelToken>>>,
    db: Option<ChipDatabase>,
    transport: Option<Transport>,
    /// Backend last used for device enumeration/connection, if any real
    /// backend has been selected. Used to refresh automatically on hotplug.
    last_backend: Option<DriverBackend>,
    connected_backend: Option<DriverBackend>,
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
    xtw_read_boost_active: bool,
    /// Last write-boost state successfully applied to the connected XTW-5.
    xtw_write_boost_active: bool,
    /// Per-channel chip selection and read/write buffers (XTW-5 SPI1/SPI2).
    channel_slots: [ChannelSlot; 2],
    /// Logical channel index whose state is currently mirrored in the fields above.
    active_channel: u8,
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
            profile_id: "ch341a_3v3".into(),
            session: None,
            chip: None,
            buffers: None,
            read_source: "空白缓冲区 (0xFF)".into(),
            write_source: "空白缓冲区 (0xFF)".into(),
            image_rev: 0,
            last_backup: None,
            mock_seed: true,
            xtw_read_boost_active: false,
            xtw_write_boost_active: false,
            channel_slots: [ChannelSlot::default(), ChannelSlot::default()],
            active_channel: 0,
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

    fn clear_channel_slots(&mut self, initial_channel: u8) {
        self.channel_slots = [ChannelSlot::default(), ChannelSlot::default()];
        self.active_channel = initial_channel.min(1);
        self.chip = None;
        self.buffers = None;
        self.read_source = "空白缓冲区 (0xFF)".into();
        self.write_source = "空白缓冲区 (0xFF)".into();
        self.last_backup = None;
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

    fn run(&mut self, rx: Receiver<Command>) {
        while let Ok(command) = rx.recv() {
            let _sleep_guard = SleepInhibitor::acquire();
            self.handle(command);
        }
        if let Some(session) = self.session.as_mut() {
            let _ = session.close();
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
            } => self.cmd_connect(mock, backend, profile_id, device),
            Command::AutoConnect { profile_id } => self.cmd_auto_connect(profile_id),
            Command::Disconnect => self.cmd_disconnect(),
            Command::SetSpiSpeed { speed } => self.cmd_set_spi_speed(speed),
            Command::SetXtwChannel { setting } => self.cmd_set_xtw_channel(setting),
            Command::SetXtwVcc { vcc } => self.cmd_set_xtw_vcc(vcc),
            Command::TrainXtwSpi => self.cmd_train_xtw_spi(),
            Command::SetXtwWriteBoost { enabled } => self.cmd_set_xtw_write_boost(enabled),
            Command::SetXtwReadBoost { enabled } => self.cmd_set_xtw_read_boost(enabled),
            Command::FlashXtw5Firmware { path } => self.cmd_flash_xtw5_firmware(&path),
            Command::ProductionCopy {
                source_channel,
                destination_channel,
            } => self.cmd_production_copy(source_channel, destination_channel),
            Command::UsbDeviceChanged { arrived, xtw5 } => {
                self.cmd_usb_device_changed(arrived, xtw5)
            }
            Command::SearchChips {
                query,
                family,
                limit,
            } => self.cmd_search(&query, family, limit),
            Command::SelectChip(id) => self.select_chip_by_id(id),
            Command::DetectChip => self.cmd_detect_chip(),
            Command::DetectNor => self.cmd_detect(ChipFamily::SpiNor),
            Command::DetectNand => self.cmd_detect(ChipFamily::SpiNand),
            Command::ProbeI2c => self.cmd_probe_i2c(),
            Command::Read { range } => self.cmd_read(range),
            Command::ReadSecurityRegister { index } => self.cmd_read_security_register(index),
            Command::WriteSecurityRegister { index, data } => {
                self.cmd_write_security_register(index, &data)
            }
            Command::EraseSecurityRegister { index } => self.cmd_erase_security_register(index),
            Command::LoadFile { path, offset } => self.cmd_load_file(&path, offset),
            Command::SaveFile {
                path,
                range,
                source,
            } => self.cmd_save_file(&path, range, source),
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
                value,
            } => self.cmd_fill_buffer(region, range, value),
            Command::Verify { range, fast_verify } => self.cmd_verify(range, fast_verify),
            Command::VerifyChipId => self.cmd_verify_chip_id(),
            Command::BlankCheck { range } => self.cmd_blank_check(range),
            Command::PatternCheck { range, pattern } => self.cmd_pattern_check(range, pattern),
            Command::Preview {
                mode,
                range,
                preserve_outside,
                verify,
                differential,
                skip_blank,
            } => self.cmd_preview(
                mode,
                range,
                preserve_outside,
                verify,
                differential,
                skip_blank,
            ),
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
            } => self.cmd_erase(range, verify, preserve_outside),
            Command::ReadSfdp => self.cmd_read_sfdp(),
            Command::ScanBadBlocks => self.cmd_scan_bad_blocks(),
            Command::Benchmark => self.cmd_benchmark(),
            Command::SaveBackup { dir } => self.cmd_save_backup(&dir),
        }
    }

    fn cmd_refresh_devices(&mut self, backend: DriverBackend) {
        self.last_backend = Some(backend);
        match omniprog_transport::list_devices_with(backend) {
            Ok(devices) => {
                if devices.is_empty()
                    && self.transport == Some(Transport::Real)
                    && self.connected_backend == Some(backend)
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

    fn cmd_usb_device_changed(&mut self, arrived: bool, xtw5: bool) {
        let backend_is_xtw5 = |backend: DriverBackend| matches!(backend, DriverBackend::Xtw5);
        if arrived {
            // Let the driver finish publishing the new device interface
            // before enumerating.
            if self
                .last_backend
                .is_some_and(|backend| backend_is_xtw5(backend) == xtw5)
            {
                thread::sleep(Duration::from_millis(250));
                if let Some(backend) = self.last_backend {
                    self.cmd_refresh_devices(backend);
                }
            }
            return;
        }
        if self.transport == Some(Transport::Real)
            && self
                .connected_backend
                .is_some_and(|backend| backend_is_xtw5(backend) == xtw5)
        {
            // A firmware-update reset or USB re-enumeration can queue a
            // removal notification that arrives after the device is already
            // back. Only tear down the session if the backend is really empty.
            if let Some(backend) = self.connected_backend
                && omniprog_transport::list_devices_with(backend)
                    .ok()
                    .is_some_and(|devices| !devices.is_empty())
            {
                self.cmd_refresh_devices(backend);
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
        self.xtw_read_boost_active = false;
        self.xtw_write_boost_active = false;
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
        let result = if self.connected_backend != Some(DriverBackend::Xtw5) {
            Err("当前连接的编程器不是 XTW-5".to_string())
        } else {
            match self.session.as_mut() {
                None => Err("编程器会话尚未建立".to_string()),
                Some(session) if !session.supports_spi_speed() => {
                    Err("当前编程器不支持修改 SPI 速率".to_string())
                }
                Some(session) => session.set_spi_speed(speed).map_err(|err| {
                    format!("{err}（XTW-5 旧版 1.1.1 固件未实现 0x3A SPI 速率命令）")
                }),
            }
        };
        match result {
            Ok(()) => {
                self.log(format!("XTW-5 SPI 速率已设置为 {}: 成功", speed.label()));
                self.emit(Event::SpiSpeedApplied { speed, ok: true });
            }
            Err(message) => {
                self.error("修改SPI速率失败", &message);
                self.emit(Event::SpiSpeedApplied { speed, ok: false });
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
                    self.xtw_read_boost_active = false;
                    self.xtw_write_boost_active = false;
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

    fn cmd_train_xtw_spi(&mut self) {
        let Some(chip) = self.chip.clone() else {
            self.error("SPI训练失败", "尚未选择芯片");
            self.emit(Event::SpiTrainingFailed);
            return;
        };
        let supported = self.connected_backend == Some(DriverBackend::Xtw5)
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.supports_spi_training());
        if !supported {
            self.error(
                "SPI训练失败",
                "当前连接的编程器不是支持 SPI 自动训练的 XTW-5",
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
            session.train_spi_speed(&chip, &mut log, &mut progress)
        };
        self.clear_cancel();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(outcome) => {
                self.xtw_read_boost_active = outcome.best_read_boost;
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
                    let label = if attempt.read_boost {
                        format!("36 MHz（{} + 读取翻倍）", attempt.speed.label())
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
                let suggestion = if outcome.best_read_boost {
                    format!("{} + 读取翻倍（36 MHz）", outcome.best_speed.label())
                } else {
                    outcome.best_speed.label().to_string()
                };
                if outcome.best_read_boost {
                    lines.push(format!(
                        "最高稳定配置: {} + 读取翻倍（36 MHz）（已自动选择）",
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

    fn cmd_set_xtw_write_boost(&mut self, enabled: bool) {
        let result = if self.connected_backend != Some(DriverBackend::Xtw5) {
            Err("当前连接的编程器不是 XTW-5".to_string())
        } else {
            match self.session.as_mut() {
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
            }
        };
        match result {
            Ok(()) => {
                self.xtw_write_boost_active = enabled;
                self.log(format!(
                    "XTW-5 写入 SPI 翻倍: {}",
                    if enabled { "开启" } else { "关闭" }
                ));
                self.emit(Event::XtwWriteBoostApplied { enabled, ok: true });
            }
            Err(message) => {
                self.error("设置写入翻倍失败", &message);
                self.emit(Event::XtwWriteBoostApplied { enabled, ok: false });
            }
        }
    }

    fn cmd_set_xtw_read_boost(&mut self, enabled: bool) {
        let result = if self.connected_backend != Some(DriverBackend::Xtw5) {
            Err("当前连接的编程器不是 XTW-5".to_string())
        } else {
            match self.session.as_mut() {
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
            }
        };
        match result {
            Ok(()) => {
                self.xtw_read_boost_active = enabled;
                self.log(format!(
                    "XTW-5 读取 SPI 翻倍: {}",
                    if enabled { "开启" } else { "关闭" }
                ));
                self.emit(Event::XtwReadBoostApplied { enabled, ok: true });
            }
            Err(message) => {
                self.error("设置读取翻倍失败", &message);
                self.emit(Event::XtwReadBoostApplied { enabled, ok: false });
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
        let restore_read_boost = boost_restorable && self.xtw_read_boost_active;
        let restore_write_boost = boost_restorable && self.xtw_write_boost_active;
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
                    Ok(()) => self.xtw_read_boost_active = true,
                    Err(err) => {
                        self.xtw_read_boost_active = false;
                        restore_errors.push(format!("恢复读取翻倍失败: {err}"));
                    }
                }
            } else {
                self.xtw_read_boost_active = false;
            }
            if restore_write_boost && session.supports_write_boost() {
                match session.set_write_boost(true) {
                    Ok(()) => self.xtw_write_boost_active = true,
                    Err(err) => {
                        self.xtw_write_boost_active = false;
                        restore_errors.push(format!("恢复写入翻倍失败: {err}"));
                    }
                }
            } else {
                self.xtw_write_boost_active = false;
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

    fn cmd_connect(
        &mut self,
        mock: bool,
        backend: DriverBackend,
        profile_id: String,
        device: Option<usize>,
    ) {
        self.clear_session();
        self.profile_id = profile_id.clone();
        if mock {
            self.switch_channel_context(0);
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
            });
            self.log(summary);
            if let Some(chip) = self.chip.clone() {
                self.create_mock_session(&chip);
            } else if let Some(chip) = self.default_mock_chip() {
                self.apply_selected_chip(chip, true);
            } else {
                self.error("Mock 模拟器", "数据库中没有可模拟的 SPI NOR 芯片");
            }
        } else {
            self.last_backend = Some(backend);
            match omniprog_transport::open_with(backend, device, &profile_id) {
                Ok(dev) => {
                    self.connected_backend = Some(backend);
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
        // A real connection starts without a chip on either channel: only the
        // automatic probe below may select one for the active channel.
        let initial_channel = self
            .session
            .as_ref()
            .and_then(|session| session.spi_channel_state())
            .map(|state| state.active.min(1))
            .unwrap_or(0);
        self.clear_channel_slots(initial_channel);
        self.emit(Event::ChipCleared {
            channel: self.event_channel(),
        });
        self.log(format!("已连接 {summary}"));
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
        });
    }

    fn cmd_auto_connect(&mut self, profile_id: String) {
        self.clear_session();
        self.profile_id = profile_id.clone();
        self.log("自动探测: 依次尝试 CH341A WinUSB / libusb / WCH 与 XTW-5 并连接一次");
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
            let device_list = format_device_entries(devices);
            match omniprog_transport::open_with(backend, None, &profile_id) {
                Ok(dev) => {
                    self.log(format!("自动探测 {}: 连接成功", backend.combo_label()));
                    self.emit(Event::TransportSelected {
                        transport_index: backend_transport_index(backend),
                        devices: device_list,
                    });
                    self.last_backend = Some(backend);
                    self.connected_backend = Some(backend);
                    self.finish_real_connect(dev);
                    return;
                }
                Err(err) => {
                    self.log(format!(
                        "自动探测 {}: 跳过（{}）",
                        backend.combo_label(),
                        probe_error_brief(&err)
                    ));
                }
            }
        }
        self.log("自动探测: 未找到可用实机设备，回退到 Mock 模拟器");
        self.emit(Event::TransportSelected {
            transport_index: 0,
            devices: Vec::new(),
        });
        self.cmd_connect(true, DriverBackend::WinUsb, profile_id, None);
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
        self.apply_selected_chip(chip, true);
    }

    fn apply_selected_chip(&mut self, chip: ChipSpec, reset_image: bool) {
        self.chip = Some(chip.clone());
        let channel = self.event_channel();
        self.emit(Event::ChipSelected {
            channel,
            chip: ChipRow::from_chip(&chip),
        });
        if reset_image {
            self.reset_buffers(&chip);
        }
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

    fn reset_buffers(&mut self, chip: &ChipSpec) {
        match ImageLayout::for_chip(chip).and_then(DualBuffer::new) {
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

    fn cmd_fill_buffer(&mut self, region: BufferRegion, range: ByteRange, value: u8) {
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
            BufferRegion::Main => buffers.write_buffer_mut().fill(range, value),
            BufferRegion::Spare => {
                let data = vec![value; range.len as usize];
                buffers.write_buffer_mut().write_spare(range.offset, &data)
            }
        };
        if let Err(err) = result {
            self.error("填充失败", &err.to_string());
            return;
        }
        self.write_source = format!("填充 0x{value:02X}");
        self.emit_buffer();
        self.log(format!(
            "已填充写入缓冲：0x{:X}..0x{:X}，{} 字节，填充值 0x{value:02X}",
            range.offset,
            range.end().unwrap_or(range.offset),
            range.len
        ));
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

    fn cmd_save_file(&mut self, path: &Path, range: ByteRange, source: BufferSource) {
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
        let result = match source {
            BufferSource::Read => buffers.read_buffer().save_file(path, range, hex),
            BufferSource::Write => buffers.write_buffer().save_file(path, range, hex),
        };
        match result {
            Ok(()) => {
                let crc_text = range_crc
                    .map(|crc| format!("，CRC32=0x{crc:08X}"))
                    .unwrap_or_default();
                self.log(format!(
                    "已保存{label} 0x{:X} - 0x{:X} ({}) 到 {}{}",
                    range.offset,
                    range.end().unwrap_or(range.offset),
                    fmt_size(range.len),
                    path.display(),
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

    fn cmd_erase(&mut self, range: ByteRange, verify: bool, preserve_outside: bool) {
        let Some(chip) = self.chip.clone() else {
            self.error("擦除失败", "尚未选择芯片");
            return;
        };
        if !self.begin_operation("擦除") {
            return;
        }
        let options = OperationOptions {
            verify,
            fast_verify: false,
            preserve_outside,
            write_mode: WriteMode::Full,
            skip_blank: false,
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
        self.finish_operation("擦除完成", "擦除失败", outcome);
        if mutated {
            self.emit_buffer();
        }
        if ok {
            self.log("设备内容已擦除；写入缓冲保持不变；读出缓冲该范围已失效，可点击读取刷新");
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

    fn cmd_preview(
        &self,
        mode: PlanMode,
        range: ByteRange,
        preserve_outside: bool,
        verify: bool,
        differential: bool,
        skip_blank: bool,
    ) {
        let Some(chip) = &self.chip else {
            self.error("计划预览失败", "尚未选择芯片");
            return;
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
            Ok(lines) => {
                for line in &lines {
                    self.log(format!("计划: {line}"));
                }
                self.emit(Event::Preview { lines });
            }
            Err(err) => self.error("计划预览失败", &err.to_string()),
        }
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

    fn cmd_save_backup(&mut self, dir: &Path) {
        let Some(backup) = &self.last_backup else {
            self.error("保存备份失败", "还没有可保存的备份");
            return;
        };
        match save_backup(backup, dir) {
            Ok(files) => {
                self.log(format!(
                    "已保存备份到 {}（{} 个文件）",
                    dir.display(),
                    files
                ));
            }
            Err(err) => self.error("保存备份失败", &err.to_string()),
        }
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
        .map(|d| format!("#{} {} · {} {}", d.index, d.id, d.name, d.detail))
        .collect()
}

fn backend_transport_index(backend: DriverBackend) -> usize {
    match backend {
        DriverBackend::WinUsb => 1,
        DriverBackend::Libusb => 2,
        DriverBackend::Wch => 3,
        DriverBackend::Xtw5 => 4,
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

fn format_detection_id(id: Option<&[u8]>) -> String {
    id.map(|bytes| {
        bytes
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(" ")
    })
    .unwrap_or_else(|| "-".into())
}

fn progress_unit_scale(chip: &ChipSpec) -> f64 {
    match &chip.geometry {
        ChipGeometry::Microwire { org_bits, .. } => f64::from(*org_bits) / 8.0,
        _ => 1.0,
    }
}

fn progress_callback(sink: EventSink, chip: &ChipSpec) -> impl FnMut(Progress) {
    let unit_scale = progress_unit_scale(chip);
    let chip_size = chip.size_bytes;
    let started = Instant::now();
    let mut phase_started = started;
    let mut last_phase = String::new();
    let mut last_pct: Option<u64> = None;
    let mut last_at = started;
    let mut last_done = 0u64;
    move |p: Progress| {
        let now = Instant::now();
        let pct = (p.done.min(p.total) * 100)
            .checked_div(p.total)
            .unwrap_or(0);
        let phase = p.phase.label().to_string();
        let finished = p.total > 0 && p.done >= p.total;
        let phase_changed = phase != last_phase;
        // Also refresh at least every 250 ms when the percentage stays fixed
        // (for example during the erase busy poll), so the UI elapsed clock
        // keeps moving even though the device reports no fine-grained progress.
        let periodic = now.duration_since(last_at) >= Duration::from_millis(250);
        let due = finished
            || phase_changed
            || last_pct.is_none()
            || (last_pct != Some(pct) && now.duration_since(last_at) >= Duration::from_millis(50))
            || periodic;
        if !due {
            return;
        }
        if phase_changed {
            phase_started = now;
            last_done = 0;
            last_at = now;
        }
        let elapsed_ms = now.duration_since(started).as_millis() as u64;
        let phase_elapsed = now.duration_since(phase_started).as_secs_f64();
        let sample_dt = now.duration_since(last_at).as_secs_f64();
        let rate_bytes_per_sec = if p.total > 1 {
            let delta_bytes = p.done.saturating_sub(last_done) as f64 * unit_scale;
            if delta_bytes > 0.0 && sample_dt >= 0.001 {
                Some(delta_bytes / sample_dt)
            } else if p.done > 0 && phase_elapsed >= 0.001 {
                Some(p.done as f64 * unit_scale / phase_elapsed)
            } else {
                None
            }
        } else {
            None
        };
        let eta_ms = rate_bytes_per_sec.and_then(|rate| {
            if rate > 0.0 && p.total > p.done {
                let remaining_bytes = (p.total - p.done) as f64 * unit_scale;
                Some((remaining_bytes / rate * 1000.0).round() as u64)
            } else {
                None
            }
        });
        last_phase = phase.clone();
        last_pct = Some(pct);
        last_at = now;
        last_done = p.done;
        sink(Event::Progress {
            phase,
            done: p.done,
            total: p.total,
            message: p.message.unwrap_or_default(),
            elapsed_ms,
            eta_ms,
            rate_bytes_per_sec,
            offset: p.offset,
            segment: p.segment,
            chip_size,
        });
    }
}

fn save_backup(backup: &Backup, dir: &Path) -> std::io::Result<usize> {
    std::fs::create_dir_all(dir)?;
    let mut count = 0;
    for block in &backup.blocks {
        let main_path = dir.join(format!("block-{:08X}.bin", block.offset));
        std::fs::write(main_path, &block.main)?;
        count += 1;
        if let Some(spare) = &block.spare {
            let spare_path = dir.join(format!("block-{:08X}.spare.bin", block.offset));
            std::fs::write(spare_path, spare)?;
            count += 1;
        }
    }
    Ok(count)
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
    use omniprog_testkit::samples::spi_nor_chip;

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
        worker.apply_selected_chip(spi_nor_chip(0x1000, 0x1000, false), true);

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

        worker.cmd_fill_buffer(BufferRegion::Main, ByteRange::new(0x20, 4), 0x0A);
        {
            let buffers = worker.buffers.as_ref().unwrap();
            assert_eq!(buffers.write_buffer().get(0x20, 4).unwrap(), &[0x0A; 4]);
        }
    }

    #[test]
    fn manual_read_logs_all_ff_selection() {
        let (mut worker, events) = worker_with_mock(Some([0xEF, 0x40, 0x15]));
        worker.apply_selected_chip(spi_nor_chip(0x1000, 0x1000, false), true);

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
}
