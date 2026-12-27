// SPDX-License-Identifier: GPL-3.0-or-later
//! Workbench state backed by the `omniprog-engine` worker.
//!
//! Everything in this module is independent of Winio: the UI layer reads the
//! state, forwards user intent as [`Action`]s and paints the result. Engine
//! commands are sent through [`Engine::send`] and engine events are drained
//! non-blockingly from [`WorkbenchState::tick`]; the event handling lives in
//! `engine_sync.rs`.

#![allow(dead_code)] // Reusable state API exercised by tests and UI layer.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use omniprog_core::bus::{MemoryPattern, SpiChannelSetting, SpiSpeed, SpiVcc};
use omniprog_core::control::Phase;
use omniprog_core::image::FillPattern;
use omniprog_core::model::{ChipFamily as CoreChipFamily, ChipGeometry};
use omniprog_core::operation::DifferentialMode;
use omniprog_core::security::SecurityRegisterSpec;
use omniprog_engine::{
    BufferDiffSummary, BufferLayoutInfo, CapabilityFlags, ChannelBinding, ChipRow, DetectionNote,
    DetectionOutcome, Engine, EngineError, EraseRequest, IndeterminateState, MessageId,
    MockProfile, MutationRequest, OperationSettings, PlanSummary, ReadBufferSource,
    WriteBufferSource, WriteRequest,
};
use omniprog_platform::{Diagnostic, HotplugWatcher};
use omniprog_transport::DriverBackend;

use crate::hex::{EditOutcome, FillOutcome, HexBuffer, HexSide, HexWorkspace, PasteOutcome};
use crate::i18n::{
    self, AutoSteps, AutoUiError, BufferEditError, DetectionOutcomeKind, HexEditAction,
    JumpUiError, Key, Lang, LogEntry, LogMsg, PatternUiError, RangeLimitError, RangeTextError,
    RangeUiError, RangeWhat, ResultEntry, ResultMsg, SecurityActionKind, SecurityUiError, Severity,
    UiError,
};

pub const TICK_MS: u64 = 60;
pub const CHIP_PAGE_LIMIT: usize = 150;
pub const SEARCH_DEBOUNCE: Duration = Duration::from_millis(120);

pub const DEMO_LEN: usize = 65536;
pub const DEMO_READ_RANGE: u64 = 0x10000;

// ---------------------------------------------------------------------------
// Configuration & hardware/database descriptors
// ---------------------------------------------------------------------------

/// Explicit device selection. `Mock` entries always connect through the
/// engine's simulator; `Real*` entries never fall back to the simulator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceChoice {
    Mock(MockProfile),
    RealXtw5,
    RealCh341a,
    RealAny,
}

impl DeviceChoice {
    pub fn mock_profile(self) -> Option<MockProfile> {
        match self {
            Self::Mock(profile) => Some(profile),
            _ => None,
        }
    }

    pub fn backend(self) -> Option<DriverBackend> {
        match self {
            Self::RealXtw5 => Some(DriverBackend::Xtw5),
            Self::RealCh341a => Some(DriverBackend::WinUsb),
            _ => None,
        }
    }
}

/// Programmer family shown in the interface selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportChoice {
    Mock,
    WinUsb,
    Libusb,
    Wch,
    Xtw5,
    Xtw100,
    MinproI,
    Ch347,
    Xtw3,
    Ezp2025,
}

impl TransportChoice {
    pub const COUNT: usize = 10;
    pub const ALL: [Self; 10] = [
        Self::Mock,
        Self::WinUsb,
        Self::Libusb,
        Self::Wch,
        Self::Xtw5,
        Self::Xtw100,
        Self::MinproI,
        Self::Ch347,
        Self::Xtw3,
        Self::Ezp2025,
    ];

    /// Every transport, in the order shown on Windows.
    pub const WINDOWS_CHOICES: [Self; 10] = [
        Self::Mock,
        Self::WinUsb,
        Self::Libusb,
        Self::Wch,
        Self::Xtw5,
        Self::Xtw100,
        Self::MinproI,
        Self::Ch347,
        Self::Xtw3,
        Self::Ezp2025,
    ];

    /// Transports backed by the cross-platform `nusb` stack.
    pub const DIRECT_USB_CHOICES: [Self; 3] = [Self::Mock, Self::WinUsb, Self::Xtw5];

    /// Transports selectable on this platform, in menu order.
    pub fn available() -> &'static [Self] {
        if cfg!(windows) {
            &Self::WINDOWS_CHOICES
        } else {
            &Self::DIRECT_USB_CHOICES
        }
    }

    pub fn is_available(self) -> bool {
        Self::available().contains(&self)
    }

    /// Menu row index for an available transport.
    pub fn combo_index(self) -> usize {
        Self::available()
            .iter()
            .position(|choice| *choice == self)
            .unwrap_or(0)
    }

    /// Transport shown at a menu row, or `None` for stale rows.
    pub fn from_combo_index(index: usize) -> Option<Self> {
        Self::available().get(index).copied()
    }

    /// Internal device-list slots for the real transports available here.
    pub fn real_slots() -> impl Iterator<Item = usize> {
        Self::available()
            .iter()
            .filter_map(|choice| choice.backend().map(|_| choice.index()))
    }

    pub fn index(self) -> usize {
        match self {
            Self::Mock => 0,
            Self::WinUsb => 1,
            Self::Libusb => 2,
            Self::Wch => 3,
            Self::Xtw5 => 4,
            Self::Xtw100 => 5,
            Self::MinproI => 6,
            Self::Ch347 => 7,
            Self::Xtw3 => 8,
            Self::Ezp2025 => 9,
        }
    }

    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or(Self::Mock)
    }

    pub fn backend(self) -> Option<DriverBackend> {
        match self {
            Self::Mock => None,
            Self::WinUsb => Some(DriverBackend::WinUsb),
            Self::Libusb => Some(DriverBackend::Libusb),
            Self::Wch => Some(DriverBackend::Wch),
            Self::Xtw5 => Some(DriverBackend::Xtw5),
            Self::Xtw100 => Some(DriverBackend::Xtw100),
            Self::MinproI => Some(DriverBackend::MinproI),
            Self::Ch347 => Some(DriverBackend::Ch347),
            Self::Xtw3 => Some(DriverBackend::Xtw3),
            Self::Ezp2025 => Some(DriverBackend::Ezp2025),
        }
    }

    pub fn from_backend(backend: DriverBackend) -> Self {
        match backend {
            DriverBackend::WinUsb => Self::WinUsb,
            DriverBackend::Libusb => Self::Libusb,
            DriverBackend::Wch => Self::Wch,
            DriverBackend::Xtw5 => Self::Xtw5,
            DriverBackend::Xtw100 => Self::Xtw100,
            DriverBackend::MinproI => Self::MinproI,
            DriverBackend::Ch347 => Self::Ch347,
            DriverBackend::Xtw3 => Self::Xtw3,
            DriverBackend::Ezp2025 => Self::Ezp2025,
        }
    }

    pub fn from_target(target: &DeviceTarget) -> Self {
        match target {
            DeviceTarget::Mock(_) => Self::Mock,
            DeviceTarget::Real { backend, .. } => Self::from_backend(*backend),
        }
    }

    pub fn label_key(self) -> Key {
        fn platform(windows: Key, linux: Key, macos: Key, other: Key) -> Key {
            if cfg!(windows) {
                windows
            } else if cfg!(target_os = "linux") {
                linux
            } else if cfg!(target_os = "macos") {
                macos
            } else {
                other
            }
        }
        match self {
            Self::Mock => Key::InterfaceMock,
            Self::WinUsb => platform(
                Key::InterfaceWinUsb,
                Key::InterfaceCh341aUsbfs,
                Key::InterfaceCh341aIokit,
                Key::InterfaceCh341aUsb,
            ),
            Self::Libusb => Key::InterfaceLibusb,
            Self::Wch => Key::InterfaceWch,
            Self::Xtw5 => platform(
                Key::InterfaceXtw5,
                Key::InterfaceXtw5Usbfs,
                Key::InterfaceXtw5Iokit,
                Key::InterfaceXtw5Usb,
            ),
            Self::Xtw100 => Key::InterfaceXtw100,
            Self::MinproI => Key::InterfaceMinproI,
            Self::Ch347 => Key::InterfaceCh347,
            Self::Xtw3 => Key::InterfaceXtw3,
            Self::Ezp2025 => Key::InterfaceEzp2025,
        }
    }

    /// Board profiles offered for this interface.
    pub fn profiles(self) -> &'static [omniprog_core::bus::ProgrammerProfile] {
        match self.backend() {
            Some(backend) => omniprog_transport::profiles_for_backend(backend),
            None => omniprog_transport::CH341A_PROFILES,
        }
    }

    pub fn default_profile_id(self) -> &'static str {
        self.profiles()
            .first()
            .map(|p| p.id)
            .unwrap_or("ch341a_3v3")
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub width: f64,
    pub height: f64,
    pub lang: Lang,
    pub empty: bool,
    pub offline: bool,
    pub device: Option<DeviceChoice>,
    pub force_single: bool,
    pub hotplug: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            width: 1440.0,
            height: 900.0,
            lang: Lang::Zh,
            empty: false,
            offline: false,
            device: None,
            force_single: false,
            hotplug: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceTarget {
    Real {
        backend: DriverBackend,
        index: usize,
        id: String,
    },
    Mock(MockProfile),
}

impl DeviceTarget {
    pub fn is_simulated(&self) -> bool {
        matches!(self, Self::Mock(_))
    }

    pub fn backend_id(&self) -> Option<&'static str> {
        match self {
            Self::Real { backend, .. } => Some(backend.id()),
            Self::Mock(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub target: DeviceTarget,
    pub id: String,
    pub model: String,
    pub firmware: String,
    pub simulated: bool,
    pub detail: String,
    pub channels: Vec<ChannelOption>,
    pub speeds: Vec<SpeedOption>,
    pub default_speed: usize,
}

impl DeviceInfo {
    pub fn label(&self, lang: Lang) -> String {
        i18n::device_label(lang, &self.model, &self.firmware, self.simulated)
    }
}

pub fn mock_device_info(profile: MockProfile) -> DeviceInfo {
    let (id, model, firmware, detail) = match profile {
        MockProfile::Xtw5f => (
            "mock-xtw5f",
            "XTW-5F",
            "XTW5F-1.2.3",
            format!(
                "XTW-5 via {} · 固件 XTW5F-1.2.3 · 型号 XTW-5F · 序列号 SIM-XTW5F-0001",
                omniprog_transport::usb_stack_label()
            ),
        ),
        MockProfile::Ch341a => (
            "mock-ch341a",
            "CH341A 3.3V",
            "",
            "CH341A 3.3V · simulated profile ch341a_3v3".to_string(),
        ),
        MockProfile::Generic => ("mock", "Mock", "", "in-memory simulator".to_string()),
    };
    DeviceInfo {
        target: DeviceTarget::Mock(profile),
        id: id.into(),
        model: model.into(),
        firmware: firmware.into(),
        simulated: true,
        detail,
        channels: vec![ChannelOption::Spi1],
        speeds: vec![SpeedOption::Mhz18],
        default_speed: 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipFamily {
    SpiNor,
    SpiNand,
    I2cEeprom,
    Microwire,
    Other,
}

impl ChipFamily {
    pub fn key(self) -> Key {
        match self {
            Self::SpiNor => Key::FamilyNor,
            Self::SpiNand => Key::FamilyNand,
            Self::I2cEeprom => Key::FamilyI2c,
            Self::Microwire => Key::FamilyMicrowire,
            Self::Other => Key::FamilyOther,
        }
    }

    pub fn from_core(family: CoreChipFamily) -> Self {
        match family {
            CoreChipFamily::SpiNor => Self::SpiNor,
            CoreChipFamily::SpiNand => Self::SpiNand,
            CoreChipFamily::I2cEeprom => Self::I2cEeprom,
            CoreChipFamily::Microwire => Self::Microwire,
            _ => Self::Other,
        }
    }

    pub fn to_core(self) -> Option<CoreChipFamily> {
        match self {
            Self::SpiNor => Some(CoreChipFamily::SpiNor),
            Self::SpiNand => Some(CoreChipFamily::SpiNand),
            Self::I2cEeprom => Some(CoreChipFamily::I2cEeprom),
            Self::Microwire => Some(CoreChipFamily::Microwire),
            Self::Other => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FamilyFilter {
    All,
    One(ChipFamily),
}

impl FamilyFilter {
    pub const ALL: [FamilyFilter; 5] = [
        FamilyFilter::All,
        FamilyFilter::One(ChipFamily::SpiNor),
        FamilyFilter::One(ChipFamily::I2cEeprom),
        FamilyFilter::One(ChipFamily::Microwire),
        FamilyFilter::One(ChipFamily::SpiNand),
    ];

    pub fn to_core(self) -> Option<CoreChipFamily> {
        match self {
            FamilyFilter::All => None,
            FamilyFilter::One(family) => family.to_core(),
        }
    }

    pub fn key(self) -> Key {
        match self {
            Self::All => Key::FamilyAll,
            Self::One(f) => f.key(),
        }
    }

    pub fn matches(self, family: ChipFamily) -> bool {
        match self {
            Self::All => true,
            Self::One(f) => f == family,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipSource {
    Detected,
    Manual,
    Database,
}

impl ChipSource {
    pub fn key(self) -> Key {
        match self {
            Self::Detected => Key::SourceDetected,
            Self::Manual => Key::SourceManual,
            Self::Database => Key::SourceDatabase,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelOption {
    Auto,
    Ch0,
    Ch1,
    Spi1,
}

impl ChannelOption {
    pub fn key(self) -> Key {
        match self {
            Self::Auto => Key::ChannelAuto,
            Self::Ch0 => Key::ChannelCh0,
            Self::Ch1 => Key::ChannelCh1,
            Self::Spi1 => Key::ChannelSpi1,
        }
    }

    pub fn to_setting(self) -> SpiChannelSetting {
        match self {
            Self::Auto => SpiChannelSetting::Auto,
            Self::Ch0 | Self::Spi1 => SpiChannelSetting::Fixed(0),
            Self::Ch1 => SpiChannelSetting::Fixed(1),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeedOption {
    Mhz60,
    Mhz36,
    Mhz30,
    Mhz18,
    Mhz15,
    Mhz9,
    Mhz7_5,
    Mhz4_5,
    Mhz3_75,
    Mhz2_25,
    Mhz1_875,
    Mhz1_125,
    Khz937_5,
    Khz562_5,
    Khz468_75,
    Khz281_25,
}

impl SpeedOption {
    pub fn key(self) -> Key {
        match self {
            Self::Mhz60 => Key::Speed60,
            Self::Mhz36 => Key::Speed36,
            Self::Mhz30 => Key::Speed30,
            Self::Mhz18 => Key::Speed18,
            Self::Mhz15 => Key::Speed15,
            Self::Mhz9 => Key::Speed9,
            Self::Mhz7_5 => Key::Speed75,
            Self::Mhz4_5 => Key::Speed45,
            Self::Mhz3_75 => Key::Speed375,
            Self::Mhz2_25 => Key::Speed225,
            Self::Mhz1_875 => Key::Speed1875,
            Self::Mhz1_125 => Key::Speed1125,
            Self::Khz937_5 => Key::Speed937_5,
            Self::Khz562_5 => Key::Speed562_5,
            Self::Khz468_75 => Key::Speed468_75,
            Self::Khz281_25 => Key::Speed281_25,
        }
    }

    pub fn to_engine(self) -> SpiSpeed {
        match self {
            Self::Mhz60 => SpiSpeed::Mhz60,
            Self::Mhz36 => SpiSpeed::Mhz36,
            Self::Mhz30 => SpiSpeed::Mhz30,
            Self::Mhz18 => SpiSpeed::Mhz18,
            Self::Mhz15 => SpiSpeed::Mhz15,
            Self::Mhz9 => SpiSpeed::Mhz9,
            Self::Mhz7_5 => SpiSpeed::Mhz7_5,
            Self::Mhz4_5 => SpiSpeed::Mhz4_5,
            Self::Mhz3_75 => SpiSpeed::Mhz3_75,
            Self::Mhz2_25 => SpiSpeed::Mhz2_25,
            Self::Mhz1_875 => SpiSpeed::Mhz1_875,
            Self::Mhz1_125 => SpiSpeed::Mhz1_125,
            Self::Khz937_5 => SpiSpeed::Khz937_5,
            Self::Khz562_5 => SpiSpeed::Khz562_5,
            Self::Khz468_75 => SpiSpeed::Khz468_75,
            Self::Khz281_25 => SpiSpeed::Khz281_25,
        }
    }

    pub fn from_engine(speed: SpiSpeed) -> Self {
        match speed {
            SpiSpeed::Mhz60 => Self::Mhz60,
            SpiSpeed::Mhz36 => Self::Mhz36,
            SpiSpeed::Mhz30 => Self::Mhz30,
            SpiSpeed::Mhz18 => Self::Mhz18,
            SpiSpeed::Mhz15 => Self::Mhz15,
            SpiSpeed::Mhz9 => Self::Mhz9,
            SpiSpeed::Mhz7_5 => Self::Mhz7_5,
            SpiSpeed::Mhz4_5 => Self::Mhz4_5,
            SpiSpeed::Mhz3_75 => Self::Mhz3_75,
            SpiSpeed::Mhz2_25 => Self::Mhz2_25,
            SpiSpeed::Mhz1_875 => Self::Mhz1_875,
            SpiSpeed::Mhz1_125 => Self::Mhz1_125,
            SpiSpeed::Khz937_5 => Self::Khz937_5,
            SpiSpeed::Khz562_5 => Self::Khz562_5,
            SpiSpeed::Khz468_75 => Self::Khz468_75,
            SpiSpeed::Khz281_25 => Self::Khz281_25,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChipInfo {
    pub engine_id: usize,
    pub manufacturer: String,
    pub model: String,
    pub aliases: Vec<String>,
    pub family: ChipFamily,
    pub family_label: String,
    pub geometry: ChipGeometry,
    pub size_bytes: u64,
    pub voltage: String,
    pub jedec: Option<[u8; 3]>,
    pub page_size: u32,
    pub sector_size: u32,
    pub writable: bool,
    pub supported: bool,
    pub source_labels: Vec<String>,
    pub source_details: Vec<String>,
    pub security_registers: Vec<omniprog_core::security::SecurityRegisterSpec>,
    pub security_erase_supported: bool,
}

impl ChipInfo {
    pub fn from_row(row: &ChipRow) -> Self {
        let (page_size, sector_size) = geometry_sizes(&row.geometry);
        Self {
            engine_id: row.id,
            manufacturer: row.manufacturer.clone(),
            model: row.name.clone(),
            aliases: row.aliases.clone(),
            family: ChipFamily::from_core(row.family),
            family_label: row.family.label().to_string(),
            geometry: row.geometry.clone(),
            size_bytes: row.size_bytes,
            voltage: row.voltage.label().to_string(),
            jedec: row.jedec_id,
            page_size,
            sector_size,
            writable: row.writable,
            supported: row.supported,
            source_labels: row.source_labels.clone(),
            source_details: row.source_details.clone(),
            security_registers: row.security_registers.clone(),
            security_erase_supported: row.security_erase_supported,
        }
    }

    /// Full detail rows shown in the chip-details sheet (label, value),
    /// matching the legacy `ChipRow::from_chip` detail rows including
    /// family-specific geometry and security-register summary.
    pub fn detail_rows(&self, lang: Lang) -> Vec<(String, String)> {
        let zh = lang == Lang::Zh;
        let yes = if zh { "是" } else { "Yes" };
        let jedec = self
            .jedec
            .map(|j| format!("{:02X} {:02X} {:02X}", j[0], j[1], j[2]))
            .unwrap_or_else(|| "-".to_string());
        let mut rows = vec![
            (
                if zh { "型号" } else { "Model" }.to_string(),
                self.display_name(),
            ),
            (
                if zh { "系列" } else { "Family" }.to_string(),
                self.family_label.clone(),
            ),
            (
                if zh { "容量" } else { "Capacity" }.to_string(),
                format!(
                    "0x{:X} ({})",
                    self.size_bytes,
                    i18n::fmt_bytes(self.size_bytes)
                ),
            ),
            (
                if zh { "电压" } else { "Voltage" }.to_string(),
                self.voltage.clone(),
            ),
            ("JEDEC ID".to_string(), jedec),
            (
                if zh { "可写" } else { "Writable" }.to_string(),
                if self.writable {
                    yes.to_string()
                } else if zh {
                    "否（只读/不支持）".to_string()
                } else {
                    "No (read-only/unsupported)".to_string()
                },
            ),
        ];
        if !self.source_labels.is_empty() {
            let summary = self
                .source_labels
                .iter()
                .map(|label| {
                    let label = crate::messages::source_label_text(lang, label);
                    if zh {
                        format!("{label} 1 条")
                    } else {
                        format!("{label} 1 entry")
                    }
                })
                .collect::<Vec<_>>()
                .join(if zh { "；" } else { "; " });
            rows.push((if zh { "来源" } else { "Source" }.to_string(), summary));
        }
        rows.extend(geometry_detail_rows(&self.geometry, lang));
        let security = if self.security_registers.is_empty() {
            if zh { "无" } else { "None" }.to_string()
        } else {
            let sizes: Vec<usize> = self.security_registers.iter().map(|r| r.size).collect();
            if sizes.iter().all(|s| *s == sizes[0]) {
                if zh {
                    format!("{} 个 × {} B", sizes.len(), sizes[0])
                } else {
                    format!("{} × {} B", sizes.len(), sizes[0])
                }
            } else {
                let list = sizes
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .join("/");
                if zh {
                    format!("{} 个（{} B）", sizes.len(), list)
                } else {
                    format!("{} ({} B)", sizes.len(), list)
                }
            }
        };
        rows.push((
            if zh {
                "安全寄存器"
            } else {
                "Security registers"
            }
            .to_string(),
            security,
        ));
        if !self.aliases.is_empty() {
            rows.push((
                if zh { "兼容型号" } else { "Aliases" }.to_string(),
                self.aliases.join(", "),
            ));
        }
        rows
    }

    pub fn display_name(&self) -> String {
        format!("{} {}", self.manufacturer, self.model)
    }

    pub fn list_label(&self) -> String {
        self.list_label_lang(Lang::Zh)
    }

    /// Legacy `ChipRow::summary` shown in the chip picker.
    pub fn list_label_lang(&self, lang: Lang) -> String {
        let size = i18n::fmt_bytes(self.size_bytes);
        let family = &self.family_label;

        if self.aliases.is_empty() {
            format!("{}, {family}, {size}, {}", self.model, self.voltage)
        } else if self.aliases.len() == 1 {
            format!(
                "{} / {}, {family}, {size}, {}",
                self.model, self.aliases[0], self.voltage
            )
        } else if lang == Lang::Zh {
            format!(
                "{} 等{}款，{family}，{size}，{}",
                self.model,
                self.aliases.len() + 1,
                self.voltage
            )
        } else {
            format!(
                "{} +{}, {family}, {size}, {}",
                self.model,
                self.aliases.len() + 1,
                self.voltage
            )
        }
    }

    pub fn info_line(&self, _lang: Lang) -> String {
        let capacity = i18n::fmt_bytes(self.size_bytes);
        match self.jedec {
            Some(_) => format!(
                "{capacity}, {}, JEDEC {}",
                self.voltage,
                i18n::fmt_jedec(self.jedec)
            ),
            None => format!("{capacity}, {}", self.voltage),
        }
    }

    pub fn geometry_line(&self, lang: Lang) -> String {
        if let ChipGeometry::Unsupported { reason } = &self.geometry {
            return match lang {
                Lang::Zh => format!("{}（不支持的几何）：{reason}", self.family_label),
                Lang::En => format!("{} (unsupported geometry): {reason}", self.family_label),
            };
        }
        let page = tr(lang, Key::PageLabel);
        let sector = tr(lang, Key::SectorLabel);
        match lang {
            Lang::Zh => format!(
                "{}，{page} {} B，{sector} {}",
                self.family_label,
                self.page_size,
                i18n::fmt_bytes(self.sector_size as u64)
            ),
            Lang::En => format!(
                "{}, {page} {} B, {sector} {}",
                self.family_label,
                self.page_size,
                i18n::fmt_bytes(self.sector_size as u64)
            ),
        }
    }
}

fn geometry_detail_rows(geometry: &ChipGeometry, lang: Lang) -> Vec<(String, String)> {
    let zh = lang == Lang::Zh;
    let label = |cn: &str, en: &str| if zh { cn } else { en }.to_string();
    let yesno = |v: bool| {
        if v {
            if zh { "是" } else { "Yes" }
        } else if zh {
            "否"
        } else {
            "No"
        }
        .to_string()
    };
    match geometry {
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
                .map(|b| format!("{} × {}", i18n::fmt_bytes(b.unit_size), b.count))
                .collect::<Vec<_>>()
                .join(", ");
            let ops = erase_ops
                .iter()
                .map(|op| format!("{} @ 0x{:02X}", i18n::fmt_bytes(op.size), op.opcode))
                .collect::<Vec<_>>()
                .join(", ");
            let addressing_text = if addressing.is_four_byte() {
                if zh {
                    format!("4 字节 ({addressing:?})")
                } else {
                    format!("4-byte ({addressing:?})")
                }
            } else if zh {
                "3 字节".to_string()
            } else {
                "3-byte".to_string()
            };
            vec![
                (label("页大小", "Page size"), format!("{page_size} B")),
                (label("地址模式", "Addressing"), addressing_text),
                (label("擦除映射", "Erase map"), bands),
                (label("擦除指令", "Erase ops"), ops),
                (label("支持整片擦除", "Chip erase"), yesno(*chip_erase)),
            ]
        }
        ChipGeometry::I2cEeprom {
            address_bytes,
            page_size,
            device_address_mask,
            high_address,
        } => vec![
            (
                label("字地址字节", "Word address bytes"),
                address_bytes.to_string(),
            ),
            (label("页大小", "Page size"), format!("{page_size} B")),
            (
                label("设备地址掩码", "Device address mask"),
                format!("0x{device_address_mask:02X}"),
            ),
            (
                label("高地址映射", "High address mapping"),
                format!("{high_address:?}"),
            ),
        ],
        ChipGeometry::Microwire {
            org_bits,
            address_bits,
        } => vec![
            (
                label("字组织", "Word organization"),
                if zh {
                    format!("{org_bits} 位")
                } else {
                    format!("{org_bits}-bit")
                },
            ),
            (label("字宽", "Word width"), format!("{} B", org_bits / 8)),
            (label("地址位数", "Address bits"), address_bits.to_string()),
        ],
        ChipGeometry::SpiEeprom25 {
            page_size,
            address_bytes,
            a8_command,
            chip_erase,
        } => vec![
            (label("页大小", "Page size"), format!("{page_size} B")),
            (
                label("地址字节", "Address bytes"),
                address_bytes.to_string(),
            ),
            (label("A8 命令", "A8 command"), yesno(*a8_command)),
            (label("支持整片擦除", "Chip erase"), yesno(*chip_erase)),
        ],
        ChipGeometry::SpiEeprom95 {
            page_size,
            address_bytes,
            a8_command,
        } => vec![
            (label("页大小", "Page size"), format!("{page_size} B")),
            (
                label("地址字节", "Address bytes"),
                address_bytes.to_string(),
            ),
            (label("A8 命令", "A8 command"), yesno(*a8_command)),
        ],
        ChipGeometry::DataFlash45 {
            page_size,
            page_address_bits,
            full_erase,
        } => vec![
            (label("页大小", "Page size"), format!("{page_size} B")),
            (
                label("页地址位数", "Page address bits"),
                page_address_bits.to_string(),
            ),
            (label("整片擦除", "Full erase"), yesno(*full_erase)),
        ],
        ChipGeometry::SwdArm { page_size } => {
            vec![(label("页大小", "Page size"), format!("{page_size} B"))]
        }
        ChipGeometry::SpiNand {
            page_size,
            oob_size,
            pages_per_block,
            ecc_bytes,
            on_die_ecc,
        } => {
            let block = u64::from(*page_size) * u64::from(*pages_per_block);
            vec![
                (
                    label("页大小", "Page size"),
                    format!("{page_size} B + {oob_size} B OOB"),
                ),
                (
                    label("每块页数", "Pages per block"),
                    pages_per_block.to_string(),
                ),
                (
                    label("块大小", "Block size"),
                    format!("0x{block:X} ({})", i18n::fmt_bytes(block)),
                ),
                (
                    label("片上 ECC 字节", "On-die ECC bytes"),
                    ecc_bytes.to_string(),
                ),
                (label("片上 ECC", "On-die ECC"), yesno(*on_die_ecc)),
            ]
        }
        ChipGeometry::Unsupported { reason } => {
            vec![(
                label("不支持的几何", "Unsupported geometry"),
                reason.clone(),
            )]
        }
    }
}

fn geometry_sizes(geometry: &ChipGeometry) -> (u32, u32) {
    match geometry {
        ChipGeometry::SpiNor {
            page_size,
            erase_map,
            ..
        } => {
            let sector = erase_map
                .bands()
                .iter()
                .map(|band| band.unit_size)
                .min()
                .unwrap_or(4096)
                .min(u64::from(u32::MAX)) as u32;
            (*page_size, sector.max(1))
        }
        ChipGeometry::SpiNand {
            page_size,
            pages_per_block,
            ..
        } => {
            let sector = u64::from(*page_size)
                .saturating_mul(u64::from(*pages_per_block))
                .min(u64::from(u32::MAX)) as u32;
            (*page_size, sector.max(1))
        }
        ChipGeometry::I2cEeprom { page_size, .. } => (*page_size, (*page_size).max(1)),
        ChipGeometry::Microwire { org_bits, .. } => {
            let size = u32::from((*org_bits / 8).max(1));
            (size, size)
        }
        ChipGeometry::SpiEeprom25 { page_size, .. }
        | ChipGeometry::SpiEeprom95 { page_size, .. }
        | ChipGeometry::DataFlash45 { page_size, .. }
        | ChipGeometry::SwdArm { page_size } => (*page_size, (*page_size).max(1)),
        ChipGeometry::Unsupported { .. } => (1, 1),
    }
}

/// Small vocabulary used by the info panel; kept in the catalog.
fn tr(lang: Lang, key: Key) -> &'static str {
    i18n::tr(lang, key)
}

/// Read-only policy explanation kept as structured data so the notice strip
/// and result entries re-render on language changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadOnlyView {
    pub message_id: MessageId,
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct BufferView {
    pub layout: Option<BufferLayoutInfo>,
    pub revision: u64,
    pub read_segments: Vec<ByteRange>,
    pub write_segments: Vec<ByteRange>,
    pub written_ranges: Vec<ByteRange>,
    pub read_source: ReadBufferSource,
    pub write_source: WriteBufferSource,
    pub read_crc32: u32,
    pub write_crc32: u32,
    pub read_spare_crc32: u32,
    pub write_spare_crc32: u32,
    pub diff_ranges: Vec<ByteRange>,
    pub diff_bytes: u64,
    pub spare_edited: bool,
}

impl BufferView {
    pub fn main_size(&self) -> usize {
        self.layout
            .map(|layout| layout.main_size.min(usize::MAX as u64) as usize)
            .unwrap_or(0)
    }

    pub fn spare_size(&self) -> usize {
        self.layout
            .map(|layout| layout.spare_size.min(usize::MAX as u64) as usize)
            .unwrap_or(0)
    }
}

use omniprog_core::range::ByteRange;

// ---------------------------------------------------------------------------
// Actions and operation descriptors
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Open,
    Save,
    Auto,
    Read,
    Blank,
    Verify,
    Program,
    Erase,
    Stop,
    Sfdp,
    BadBlock,
    More,
}

impl Tool {
    pub fn index(self) -> usize {
        match self {
            Self::Open => 0,
            Self::Save => 1,
            Self::Auto => 2,
            Self::Read => 3,
            Self::Blank => 4,
            Self::Verify => 5,
            Self::Program => 6,
            Self::Erase => 7,
            Self::Stop => 8,
            Self::Sfdp => 9,
            Self::BadBlock => 10,
            Self::More => 11,
        }
    }

    pub const ALL: [Tool; 12] = [
        Tool::Open,
        Tool::Save,
        Tool::Auto,
        Tool::Read,
        Tool::Blank,
        Tool::Verify,
        Tool::Program,
        Tool::Erase,
        Tool::Stop,
        Tool::Sfdp,
        Tool::BadBlock,
        Tool::More,
    ];

    pub fn label_key(self) -> Key {
        match self {
            Self::Open => Key::ToolOpen,
            Self::Save => Key::ToolSave,
            Self::Auto => Key::ToolAuto,
            Self::Read => Key::ToolRead,
            Self::Blank => Key::ToolBlank,
            Self::Verify => Key::ToolVerify,
            Self::Program => Key::ToolProgram,
            Self::Erase => Key::ToolErase,
            Self::Stop => Key::ToolStop,
            Self::Sfdp => Key::ToolSfdp,
            Self::BadBlock => Key::ToolBadBlock,
            Self::More => Key::ToolMore,
        }
    }

    pub fn width(self) -> f64 {
        match self {
            Self::Open => 62.0,
            Self::Save => 62.0,
            Self::Auto => 94.0,
            Self::Read => 60.0,
            Self::Blank => 60.0,
            Self::Verify => 60.0,
            Self::Program => 66.0,
            Self::Erase => 66.0,
            Self::Stop => 72.0,
            Self::Sfdp => 60.0,
            Self::BadBlock => 66.0,
            Self::More => 60.0,
        }
    }

    pub fn action(self) -> Action {
        match self {
            Self::Open => Action::OpenFile,
            Self::Save => Action::SaveSelection,
            Self::Auto => Action::ToggleAutoPanel,
            Self::Read => Action::Read,
            Self::Blank => Action::Blank,
            Self::Verify => Action::Verify,
            Self::Program => Action::Program,
            Self::Erase => Action::Erase,
            Self::Stop => Action::Stop,
            Self::Sfdp => Action::Sfdp,
            Self::BadBlock => Action::BadBlock,
            Self::More => Action::More,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    OpenFile,
    SaveBuffer,
    SaveSelection,
    ExportBackup,
    SaveBackupDir,
    SaveReadBuffer,
    CloseBuffer,
    Exit,
    Copy,
    CopyLog,
    CopyResults,
    CopyChipInfo,
    Paste,
    InsertPaste,
    FillFF,
    FillDialog,
    SelectAll,
    JumpTo,
    DefineBlock,
    FocusSearch,
    CopyReadToWrite,
    SwapBuffers,
    ClearRead,
    LoadDemo,
    ClearAll,
    AutoConnect,
    Connect,
    Disconnect,
    RefreshDevices,
    DeviceDetails,
    DetectChip,
    DetectNor,
    DetectNand,
    ProbeI2c,
    Read,
    Blank,
    Verify,
    AutoProgram,
    StartAuto,
    Program,
    RepeatWrite,
    Erase,
    Stop,
    Sfdp,
    BadBlock,
    PatternCheck,
    PreviewPlan,
    Benchmark,
    MassCopy,
    ToggleCopyDirection,
    Advanced,
    More,
    ToggleErasePreserveOutside,
    ToggleForceSlowVerify,
    FirmwareUpgrade,
    ToggleLang,
    ToggleSingleView,
    ToggleSyncScroll,
    ToggleAlwaysOnTop,
    ToggleAutoPanel,
    OpenChipDetails,
    CloseOverlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionTab {
    Main,
    Spare,
    Security,
}

impl RegionTab {
    pub fn key(self) -> Key {
        match self {
            Self::Main => Key::TabMain,
            Self::Spare => Key::TabSpare,
            Self::Security => Key::TabSecurity,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeMode {
    OffsetLength,
    StartEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiAction {
    SelectTab(RegionTab),
    ToggleRangeMode,
    FillAll,
    Jump,
    ToggleView,
    CopyReadToWrite,
    JumpFirstMismatch,
    SelectSecurityRegister(usize),
    SecurityRefresh,
    SecurityRead,
    SecurityWrite,
    SecurityErase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKind {
    Read,
    Blank,
    Verify,
    Program,
    Erase,
    Auto,
    PatternCheck,
    ChipId,
    SecurityRead,
    SecurityWrite,
    SecurityErase,
    Copy,
    Firmware,
    Train,
    Benchmark,
    Sfdp,
    BadBlock,
}

impl OpKind {
    pub fn label_key(self) -> Key {
        match self {
            Self::Read => Key::ToolRead,
            Self::Blank => Key::ToolBlank,
            Self::Verify => Key::ToolVerify,
            Self::Program => Key::ToolProgram,
            Self::Erase => Key::ToolErase,
            Self::Auto => Key::ToolAuto,
            Self::PatternCheck => Key::MiPatternCheck,
            Self::ChipId => Key::AutoIdCheck,
            Self::SecurityRead => Key::SecRead,
            Self::SecurityWrite => Key::SecWrite,
            Self::SecurityErase => Key::SecErase,
            Self::Copy => Key::MiMassCopy,
            Self::Firmware => Key::FwUpgradeShort,
            Self::Train => Key::Train,
            Self::Benchmark => Key::Benchmark,
            Self::Sfdp => Key::ToolSfdp,
            Self::BadBlock => Key::ToolBadBlock,
        }
    }

    pub fn busy_key(self) -> Key {
        match self {
            Self::Read => Key::BusyRead,
            Self::Blank => Key::BusyBlank,
            Self::Verify => Key::BusyVerify,
            Self::Program => Key::BusyProgram,
            Self::Erase => Key::BusyErase,
            Self::Auto => Key::BusyAuto,
            Self::PatternCheck => Key::MiPatternCheck,
            Self::ChipId => Key::AutoIdCheck,
            Self::SecurityRead => Key::SecRead,
            Self::SecurityWrite => Key::SecWrite,
            Self::SecurityErase => Key::SecErase,
            Self::Copy => Key::MiMassCopy,
            Self::Firmware => Key::FwUpgradeShort,
            Self::Train => Key::Train,
            Self::Benchmark => Key::Benchmark,
            Self::Sfdp => Key::BusySfdp,
            Self::BadBlock => Key::BusyBadBlock,
        }
    }

    pub fn is_write(self) -> bool {
        matches!(
            self,
            Self::Program
                | Self::Erase
                | Self::Auto
                | Self::SecurityWrite
                | Self::SecurityErase
                | Self::Copy
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteDeny {
    Busy,
    Uncertain,
    Offline,
    NoChip,
    ReadOnlyDevice,
    Mismatch,
    NoWriteBuffer,
    NoReadBuffer,
    Unsupported,
    ChannelAuto,
    NoBuffer,
}

impl WriteDeny {
    pub fn key(self) -> Key {
        match self {
            Self::Busy => Key::DenyBusy,
            Self::Uncertain => Key::DenyUncertain,
            Self::Offline => Key::DenyOffline,
            Self::NoChip => Key::DenyNoChip,
            Self::ReadOnlyDevice => Key::DenyReadOnly,
            Self::Mismatch => Key::DenyMismatch,
            Self::NoWriteBuffer => Key::DenyNoBuffer,
            Self::NoReadBuffer => Key::DenyNoReadBuffer,
            Self::Unsupported => Key::DenyUnsupported,
            Self::ChannelAuto => Key::DenyChannelAuto,
            Self::NoBuffer => Key::DenyNoBuffer2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WritePolicy {
    pub allowed: bool,
    pub deny: Option<WriteDeny>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeError {
    BadOffset,
    BadLength,
    ZeroLength,
    EndBeforeStart,
    Overflow,
}

impl RangeError {
    pub fn key(self) -> Key {
        match self {
            Self::BadOffset => Key::RangeErrBadOffset,
            Self::BadLength => Key::RangeErrBadLength,
            Self::ZeroLength => Key::RangeErrZeroLength,
            Self::EndBeforeStart => Key::RangeErrEndBeforeStart,
            Self::Overflow => Key::RangeErrOverflow,
        }
    }
}

#[derive(Clone, Debug)]
pub enum ErrorNotice {
    Ui(UiError),
    Key(Key),
    File(String),
    Engine(EngineError),
    PlanFailure(Box<crate::i18n::PlanFailure>),
}

impl ErrorNotice {
    pub fn text(&self, lang: Lang) -> String {
        match self {
            Self::Ui(err) => format!("{}: {}", err.title(lang), err.detail(lang)),
            Self::Key(key) => i18n::tr(lang, *key).to_string(),
            Self::File(detail) => {
                let title = match lang {
                    Lang::Zh => "文件操作失败",
                    Lang::En => "File operation failed",
                };
                if detail.is_empty() {
                    title.to_string()
                } else {
                    format!("{title}: {detail}")
                }
            }
            Self::Engine(err) => crate::messages::engine_log_text(
                lang,
                err.message_id,
                &err.params,
                err.detail.as_deref(),
            ),
            Self::PlanFailure(failure) => failure.text(lang),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Offline,
    ReadOnlyDevice,
    Mismatch,
    Uncertain,
    ChannelAuto,
    Diagnostic,
    ConnectionFailed,
    Error,
}

impl NoticeKind {
    pub fn key(self) -> Key {
        match self {
            Self::Offline => Key::NoticeOffline,
            Self::ReadOnlyDevice => Key::NoticeReadOnly,
            Self::Mismatch => Key::NoticeMismatch,
            Self::Uncertain => Key::NoticeUncertain,
            Self::ChannelAuto => Key::NoticeChannelAuto,
            Self::Diagnostic | Self::ConnectionFailed | Self::Error => Key::NoticeOffline,
        }
    }

    pub fn is_error(self) -> bool {
        matches!(
            self,
            Self::Uncertain | Self::Diagnostic | Self::ConnectionFailed | Self::Error
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperationOptions {
    pub verify_after_write: bool,
    pub differential_write: bool,
    pub skip_blank: bool,
    pub erase_preserve_outside: bool,
    pub force_slow_verify: bool,
}

impl Default for OperationOptions {
    fn default() -> Self {
        Self {
            verify_after_write: true,
            differential_write: true,
            skip_blank: false,
            erase_preserve_outside: false,
            force_slow_verify: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct OperationState {
    pub kind: Option<OpKind>,
    pub stopping: bool,
    pub range: (u64, u64),
    pub phases: u32,
    pub(crate) active: bool,
    pub(crate) elapsed_value_ms: u64,
    pub(crate) eta_value_ms: Option<u64>,
    pub(crate) rate_bps: Option<f64>,
    pub(crate) phase_current: u32,
    pub(crate) phase_total: u32,
    pub(crate) total_fraction: f32,
    pub(crate) chunk_fraction: f32,
    pub(crate) offset: Option<u64>,
    pub(crate) segment: Option<ByteRange>,
    pub(crate) chip_size: Option<u64>,
}

impl OperationState {
    pub fn idle() -> Self {
        Self {
            kind: None,
            stopping: false,
            range: (0, 0),
            phases: 1,
            active: false,
            elapsed_value_ms: 0,
            eta_value_ms: None,
            rate_bps: None,
            phase_current: 1,
            phase_total: 1,
            total_fraction: 0.0,
            chunk_fraction: 0.0,
            offset: None,
            segment: None,
            chip_size: None,
        }
    }

    pub fn busy(&self) -> bool {
        self.kind.is_some()
    }

    pub fn active(&self) -> bool {
        self.active
    }

    pub fn rate_bps(&self) -> Option<f64> {
        self.rate_bps
    }

    pub fn clear_stats(&mut self) {
        self.elapsed_value_ms = 0;
        self.eta_value_ms = None;
        self.rate_bps = None;
        self.total_fraction = 0.0;
        self.chunk_fraction = 0.0;
        self.active = false;
    }

    /// Finish the current operation while retaining legacy footer statistics:
    /// success pins progress at 100%, and elapsed/rate remain visible until the
    /// next operation or connection reset.
    pub(crate) fn finish(&mut self, ok: bool, elapsed_ms: u64, rate_bps: Option<f64>) {
        self.kind = None;
        self.stopping = false;
        self.active = true;
        self.elapsed_value_ms = elapsed_ms;
        self.eta_value_ms = None;
        self.rate_bps = rate_bps;
        self.segment = None;
        if ok {
            self.total_fraction = 1.0;
            self.chunk_fraction = 1.0;
        }
    }

    pub(crate) fn reset_overall(&mut self, chip_size: Option<u64>) {
        self.offset = None;
        self.segment = None;
        self.chip_size = chip_size;
    }

    pub fn progress(&self) -> f32 {
        if self.total_fraction > 0.0 {
            return self.total_fraction.clamp(0.0, 1.0);
        }

        self.progress_from_phase()
    }

    fn progress_from_phase(&self) -> f32 {
        if self.chunk_fraction > 0.0 {
            return self.chunk_fraction.clamp(0.0, 1.0);
        }
        0.0
    }

    pub fn chunk_progress(&self) -> f32 {
        if self.chunk_fraction > 0.0 {
            self.chunk_fraction.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    pub fn phase(&self) -> (u32, u32) {
        if self.phase_total > 0 {
            let total = self.phase_total;
            let current = self.phase_current.clamp(1, total);
            (current, total)
        } else {
            let phases = self.phases.max(1);
            (1, phases)
        }
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.elapsed_value_ms
    }

    pub fn eta_ms(&self) -> Option<u64> {
        self.eta_value_ms
    }

    pub fn rate_mib_s(&self, bytes: u64) -> Option<f64> {
        if let Some(bps) = self.rate_bps
            && bps > 0.0
        {
            return Some(bps / (1024.0 * 1024.0));
        }
        let ms = self.elapsed_ms();
        if ms == 0 || bytes == 0 {
            return None;
        }
        Some((bytes as f64 / (1024.0 * 1024.0)) / (ms as f64 / 1000.0))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn set_progress(
        &mut self,
        done: u64,
        total: u64,
        elapsed_ms: u64,
        eta_ms: Option<u64>,
        rate_bps: Option<f64>,
        phase_current: u32,
        phase_total: u32,
        total_fraction: f32,
    ) {
        self.active = true;
        self.elapsed_value_ms = elapsed_ms;
        self.eta_value_ms = eta_ms;
        self.rate_bps = rate_bps;
        self.phase_current = phase_current;
        self.phase_total = phase_total;
        self.total_fraction = total_fraction.clamp(0.0, 1.0);
        self.chunk_fraction = if total > 0 {
            (done as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionInfo {
    pub start: usize,
    pub end_inclusive: usize,
    pub len: usize,
    pub crc32: u32,
    pub raw_count: usize,
    pub raw: [u8; 8],
    pub pending_high: Option<u8>,
}

// ---------------------------------------------------------------------------
// Engine session / sync metadata (populated by engine_sync.rs)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct SessionView {
    pub model: String,
    pub firmware: String,
    pub serial: Option<String>,
    pub programmer_id: String,
    pub backend: Option<String>,
    pub profile_id: String,
    pub detail: String,
    pub simulated: bool,
    pub read_only: Option<ReadOnlyView>,
    pub channels: Vec<ChannelOption>,
    pub speeds: Vec<SpeedOption>,
    pub channel_capable: bool,
    pub channel_setting: SpiChannelSetting,
    pub default_speed: usize,
    pub capabilities: CapabilityFlags,
    pub settings: OperationSettings,
    pub channel_binding: ChannelBinding,
}

impl SessionView {
    pub fn is_xtw5(&self) -> bool {
        self.backend.as_deref() == Some("xtw5") || self.programmer_id.eq_ignore_ascii_case("xtw5")
    }

    /// True when the active channel (or pending channel selection) permits the
    /// SPI1-only read/write boost doubling.
    pub fn channel_allows_boost(&self, fallback_channel_index: usize) -> bool {
        if self.channel_capable {
            match self.channel_binding.active {
                Some(active) => active != 1,
                None => fallback_channel_index != 2,
            }
        } else {
            true
        }
    }

    pub fn read_boost_supported(&self, fallback_channel_index: usize) -> bool {
        self.capabilities.read_boost
            && self.is_xtw5()
            && self.channel_allows_boost(fallback_channel_index)
    }

    pub fn write_boost_supported(&self, fallback_channel_index: usize) -> bool {
        self.capabilities.write_boost
            && self.is_xtw5()
            && self.channel_allows_boost(fallback_channel_index)
    }

    pub fn vcc_override_supported(&self) -> bool {
        self.capabilities.vcc_override && self.is_xtw5()
    }

    pub fn fast_verify_supported(&self) -> bool {
        self.capabilities.fast_verify && self.is_xtw5()
    }

    pub fn training_supported(&self) -> bool {
        self.capabilities.spi_training && self.is_xtw5()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionFailure {
    pub message_id: MessageId,
    pub params: omniprog_engine::Params,
    pub detail: Option<String>,
}

pub(crate) struct PendingConnect {
    pub choice: DeviceChoice,
    pub auto_default: bool,
    pub offline: bool,
}

#[derive(Clone, Debug)]
pub struct DetectionView {
    pub outcome: crate::i18n::DetectionOutcomeKind,
    pub family: ChipFamily,
    pub family_label: String,
    pub id: Vec<u8>,
    pub candidate_indices: Vec<usize>,
    pub notes: Vec<DetectionNote>,
    pub simulated: bool,
}

impl DetectionView {
    /// Detection summary line: `{family} ID {id}：{n} 个候选；{notes}`.
    pub fn summary_text(&self, lang: Lang) -> String {
        let id = if self.id.is_empty() {
            "-".to_string()
        } else {
            self.id
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let count = match self.outcome {
            crate::i18n::DetectionOutcomeKind::Unique => self.candidate_indices.len().max(1),
            _ => self.candidate_indices.len(),
        };
        let mut text = match lang {
            Lang::Zh => format!("{} ID {id}：{count} 个候选", self.family_label),
            Lang::En => format!("{} ID {id}: {count} candidate(s)", self.family_label),
        };
        if !self.notes.is_empty() {
            let notes = self
                .notes
                .iter()
                .map(|note| i18n::detection_note_text(lang, note))
                .collect::<Vec<_>>()
                .join(match lang {
                    Lang::Zh => "；",
                    Lang::En => "; ",
                });
            text.push_str(match lang {
                Lang::Zh => "；",
                Lang::En => "; ",
            });
            text.push_str(&notes);
        }
        if self.simulated {
            text.push_str(match lang {
                Lang::Zh => "（模拟器）",
                Lang::En => " (simulator)",
            });
        }
        text
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PreviewIntent {
    pub view: PlanView,
    pub open_confirm: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingCopyUi {
    pub source_channel: u8,
    pub destination_channel: u8,
    pub source_chip: String,
    pub destination_chip: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutoStage {
    IdCheck,
    Erase,
    Blank,
    Write,
    Verify,
}

pub(crate) fn auto_stage_key(stage: AutoStage) -> Key {
    match stage {
        AutoStage::IdCheck => Key::AutoIdCheck,
        AutoStage::Erase => Key::AutoErase,
        AutoStage::Blank => Key::AutoBlank,
        AutoStage::Write => Key::AutoWrite,
        AutoStage::Verify => Key::AutoVerify,
    }
}

#[derive(Clone)]
pub(crate) struct AutoFlow {
    pub steps: AutoSteps,
    pub stage: AutoStage,
    pub range: ByteRange,
    pub verify: bool,
    pub differential: bool,
    pub skip_blank: bool,
    pub waiting_prepare: bool,
}

// ---------------------------------------------------------------------------
// Parity UI state: dialogs, security registers, per-channel UI cache
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmActionKind {
    Write,
    Erase,
}

/// Structured plan preview rendered on demand so language changes update an
/// open confirmation dialog and existing result entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanView {
    pub action: ConfirmActionKind,
    pub range: ByteRange,
    pub preserve_outside: bool,
    pub verify: bool,
    pub differential: bool,
    pub skip_blank: bool,
    pub fast_verify: bool,
    pub plan: Option<PlanSummary>,
    pub diff: Option<BufferDiffSummary>,
}

impl PlanView {
    pub fn request(&self) -> MutationRequest {
        match self.action {
            ConfirmActionKind::Write => MutationRequest::Write(WriteRequest {
                range: self.range,
                verify: self.verify,
                differential: self.differential,
                skip_blank: self.skip_blank,
                fast_verify: self.fast_verify,
            }),
            ConfirmActionKind::Erase => MutationRequest::Erase(EraseRequest {
                range: self.range,
                verify: self.verify,
                preserve_outside: self.preserve_outside,
            }),
        }
    }

    /// Compact, jargon-dense confirmation summary shown in the main UI.
    /// Technical rationale lives in [`Self::detail_lines`] behind the info icon.
    pub fn lines(&self, lang: Lang) -> Vec<String> {
        let zh = lang == Lang::Zh;
        let mut lines = Vec::new();
        let start = self.range.offset;
        let end = self.range.end().unwrap_or(start);
        let len = crate::i18n::fmt_bytes(self.range.len);
        let action = match (zh, self.action) {
            (true, ConfirmActionKind::Write) => format!("写入  0x{start:X}–0x{end:X} ({len})"),
            (true, ConfirmActionKind::Erase) => format!("擦除  0x{start:X}–0x{end:X} ({len})"),
            (false, ConfirmActionKind::Write) => {
                format!("Write  0x{start:X}–0x{end:X} ({len})")
            }
            (false, ConfirmActionKind::Erase) => {
                format!("Erase  0x{start:X}–0x{end:X} ({len})")
            }
        };
        lines.push(action);

        if let Some(plan) = &self.plan {
            let units = if zh {
                format!(
                    "擦除域  {} 单元，{}",
                    plan.affected_units,
                    crate::i18n::fmt_bytes(plan.unit_bytes)
                )
            } else {
                format!(
                    "Erase span  {} unit(s), {}",
                    plan.affected_units,
                    crate::i18n::fmt_bytes(plan.unit_bytes)
                )
            };
            lines.push(units);
            let io = if zh {
                format!(
                    "回写 {}，备份 {}，校验 {}",
                    crate::i18n::fmt_bytes(plan.program_bytes_estimate),
                    crate::i18n::fmt_bytes(plan.backup_bytes),
                    crate::i18n::fmt_bytes(plan.verify_bytes_estimate)
                )
            } else {
                format!(
                    "Write-back {}, backup {}, verify {}",
                    crate::i18n::fmt_bytes(plan.program_bytes_estimate),
                    crate::i18n::fmt_bytes(plan.backup_bytes),
                    crate::i18n::fmt_bytes(plan.verify_bytes_estimate)
                )
            };
            lines.push(io);
        }

        let preserve = if self.plan.is_some() {
            self.plan.as_ref().is_some_and(|p| p.preserve_outside)
        } else {
            self.preserve_outside
        };
        if self.action == ConfirmActionKind::Erase
            || self
                .plan
                .as_ref()
                .is_some_and(|p| p.mode == omniprog_core::plan::PlanMode::Erase)
        {
            lines.push(if zh {
                format!(
                    "范围外数据  {}",
                    if preserve {
                        "保留"
                    } else {
                        "同单元擦除"
                    }
                )
            } else {
                format!(
                    "Outside range  {}",
                    if preserve {
                        "preserve"
                    } else {
                        "erase in-unit"
                    }
                )
            });
        }

        if self.action == ConfirmActionKind::Write {
            let mode = if self.skip_blank && self.differential {
                if zh {
                    "跳空（覆盖差分）"
                } else {
                    "Skip blank (Diff ignored)"
                }
            } else if self.skip_blank {
                if zh { "跳空" } else { "Skip blank" }
            } else if self.differential {
                match self.diff.as_ref().and_then(|d| d.differential_mode) {
                    Some(DifferentialMode::FullRange) => {
                        if zh {
                            "全量差分"
                        } else {
                            "Full-range diff"
                        }
                    }
                    _ => {
                        if zh {
                            "实时差分 (RMW)"
                        } else {
                            "Realtime diff (RMW)"
                        }
                    }
                }
            } else if zh {
                "直接编程"
            } else {
                "Direct program"
            };
            let verify = if !self.verify {
                if zh { "关闭" } else { "Off" }
            } else if self.fast_verify {
                if zh { "快速" } else { "Fast" }
            } else if zh {
                "完整"
            } else {
                "Full"
            };
            lines.push(if zh {
                format!("模式  {mode}；校验 {verify}")
            } else {
                format!("Mode  {mode}; verify {verify}")
            });

            if self.skip_blank {
                if let Some(non_ff) = self.diff.as_ref().and_then(|d| d.non_ff_bytes) {
                    let blank = self.range.len.saturating_sub(non_ff);
                    lines.push(if zh {
                        format!(
                            "数据  FF {}，非 FF {}",
                            crate::i18n::fmt_bytes(blank),
                            crate::i18n::fmt_bytes(non_ff)
                        )
                    } else {
                        format!(
                            "Data  FF {}, non-FF {}",
                            crate::i18n::fmt_bytes(blank),
                            crate::i18n::fmt_bytes(non_ff)
                        )
                    });
                }
                if self.differential {
                    lines.push(if zh {
                        "! 跳过查空校验；需确保芯片空白".into()
                    } else {
                        "! No auto blank check; ensure chip is blank".to_string()
                    });
                }
            } else if self.differential {
                match self.diff.as_ref().and_then(|d| d.differential_mode) {
                    Some(DifferentialMode::FullRange) => {
                        if let Some(diff) = &self.diff {
                            lines.push(if zh {
                                format!(
                                    "差异  {} B / {} 段",
                                    diff.changed_bytes,
                                    diff.changed_ranges.len()
                                )
                            } else {
                                format!(
                                    "Diff  {} B / {} run(s)",
                                    diff.changed_bytes,
                                    diff.changed_ranges.len()
                                )
                            });
                        }
                        if self.diff.as_ref().is_some_and(|d| d.changed_bytes == 0) {
                            lines.push(if zh {
                                "! 无差异，不修改芯片".into()
                            } else {
                                "! No diff; chip unchanged".to_string()
                            });
                        }
                    }
                    _ => {
                        if let Some(count) = self.diff.as_ref().and_then(|d| d.segment_count) {
                            lines.push(if zh {
                                format!("分段  {count}")
                            } else {
                                format!("Segments  {count}")
                            });
                        }
                        if self.diff.as_ref().is_some_and(|d| d.changed_bytes == 0) {
                            lines.push(if zh {
                                "! 无差异，不修改芯片".into()
                            } else {
                                "! No diff; chip unchanged".to_string()
                            });
                        }
                    }
                }
            }
        }

        // Compact geometric warnings; full explanations stay in details.
        if let Some(plan) = &self.plan {
            let plan_mode_erase = plan.mode == omniprog_core::plan::PlanMode::Erase
                && self.action == ConfirmActionKind::Erase;
            if plan_mode_erase && !plan.preserve_outside && plan.unit_bytes > self.range.len {
                lines.push(if zh {
                    "! 范围未对齐擦除单元".into()
                } else {
                    "! Range not erase-unit aligned".to_string()
                });
            }
            if plan.mode == omniprog_core::plan::PlanMode::Write && plan.unit_bytes > self.range.len
            {
                lines.push(if zh {
                    "! 跨擦除单元；0→1 变更触发整单元擦写".into()
                } else {
                    "! Partial erase unit; 0→1 changes trigger unit erase".to_string()
                });
            }
        }
        lines
    }

    /// Detailed mechanism/rationale lines behind the confirmation info icon.
    pub fn detail_lines(&self, lang: Lang) -> Vec<String> {
        let zh = lang == Lang::Zh;
        let mut lines = Vec::new();
        if let Some(plan) = &self.plan {
            lines.push(if zh {
                format!("擦除语义  preserve_outside={}", plan.preserve_outside)
            } else {
                format!(
                    "Erase semantics  preserve_outside={}",
                    plan.preserve_outside
                )
            });
            lines.push(if zh {
                if plan.preserve_outside {
                    "范围外数据在擦除前读出并回写，保持原值。".into()
                } else {
                    "关闭保留范围外数据：同一擦除单元内、范围外的数据一并擦除。".into()
                }
            } else if plan.preserve_outside {
                "Out-of-range bytes in each erase unit are read out and restored.".into()
            } else {
                "Preserve-outside disabled: bytes outside the range within the same erase unit are erased too.".into()
            });
            for note in &plan.notes {
                let note = crate::messages::core_note_text(lang, note);
                lines.push(note);
            }
        } else {
            lines.push(if zh {
                format!("擦除语义  preserve_outside={}", self.preserve_outside)
            } else {
                format!(
                    "Erase semantics  preserve_outside={}",
                    self.preserve_outside
                )
            });
        }
        if self.action == ConfirmActionKind::Write {
            if self.skip_blank {
                lines.push(if zh {
                    if self.differential {
                        "跳空优先：忽略差分选项，按写入缓冲跳过全 FF 页，直接编程非 FF 页；不执行 RMW、不擦除、不自动查空。".into()
                    } else {
                        "按写入缓冲跳过全 0xFF 页，仅直接编程非 FF 页；不执行 RMW、不擦除、不自动查空。".into()
                    }
                } else if self.differential {
                    "Skip blank takes precedence: Differential is ignored; all-FF pages are skipped from the write buffer and non-FF pages programmed directly, without RMW, erase, or automatic blank check.".into()
                } else {
                    "All-0xFF pages are skipped from the write buffer; non-FF pages are programmed directly without RMW, erase, or automatic blank check.".into()
                });
            } else if self.differential {
                match self.diff.as_ref().and_then(|d| d.differential_mode) {
                    Some(DifferentialMode::FullRange) => {
                        lines.push(if zh {
                            "全量差分：复用完整读出基线，一次比较后仅改写差异擦除单元；写入缓冲中未加载/未编辑的字节采用读回基线。".into()
                        } else {
                            "Full-range differential: reuses the complete read baseline, compares once, and modifies only differing erase units; untouched write-buffer bytes use the read baseline.".into()
                        });
                    }
                    _ => {
                        lines.push(if zh {
                            "实时差分：按擦除单元分段执行 读取 → 比较 → 差分写入；保留写入缓冲中已加载/已编辑的字节，仅改写差异单元。".into()
                        } else {
                            "Realtime differential: per erase unit — read → compare → differential write; loaded/edited write-buffer bytes are kept and only differing units are rewritten.".into()
                        });
                    }
                }
            }
            lines.push(if !self.verify {
                if zh {
                    "写后校验关闭：不执行写后读回比对。".into()
                } else {
                    "Verify after write is off: no post-write readback comparison.".into()
                }
            } else if self.fast_verify {
                if zh {
                    "写后校验：固件快速校验（非逐字节回读）；强制完整校验可在高级设置开启。".into()
                } else {
                    "Verify after write: firmware fast verify (not byte readback); enable Force full verify in Advanced Settings to compare every byte.".into()
                }
            } else if zh {
                "写后校验：逐字节读回并与写入缓冲比对。".into()
            } else {
                "Verify after write: full byte readback compared against the write buffer.".into()
            });
        }
        lines
    }

    pub fn confirm_title(&self, lang: Lang) -> String {
        let zh = lang == Lang::Zh;
        match (zh, self.action, self.differential, self.skip_blank) {
            (true, ConfirmActionKind::Write, true, true) => "确认跳空+差分写入".into(),
            (true, ConfirmActionKind::Write, true, false) => "确认差分写入".into(),
            (true, ConfirmActionKind::Write, false, true) => "确认跳空写入".into(),
            (true, ConfirmActionKind::Write, false, false) => "确认写入".into(),
            (true, ConfirmActionKind::Erase, _, _) => "确认擦除".into(),
            (false, ConfirmActionKind::Write, true, true) => {
                "Confirm skip-blank + differential write".into()
            }
            (false, ConfirmActionKind::Write, true, false) => "Confirm differential write".into(),
            (false, ConfirmActionKind::Write, false, true) => "Confirm skip-blank write".into(),
            (false, ConfirmActionKind::Write, false, false) => "Confirm write".into(),
            (false, ConfirmActionKind::Erase, _, _) => "Confirm erase".into(),
        }
    }

    pub fn confirm_label(&self, lang: Lang) -> String {
        let zh = lang == Lang::Zh;
        match (zh, self.action, self.differential, self.skip_blank) {
            (true, ConfirmActionKind::Write, true, true) => "执行跳空+差分写入".into(),
            (true, ConfirmActionKind::Write, true, false) => "执行差分写入".into(),
            (true, ConfirmActionKind::Write, false, true) => "执行跳空写入".into(),
            (true, ConfirmActionKind::Write, false, false) => "执行写入".into(),
            (true, ConfirmActionKind::Erase, _, _) => "执行擦除".into(),
            (false, ConfirmActionKind::Write, true, true) => {
                "Run skip-blank + differential write".into()
            }
            (false, ConfirmActionKind::Write, true, false) => "Run differential write".into(),
            (false, ConfirmActionKind::Write, false, true) => "Run skip-blank write".into(),
            (false, ConfirmActionKind::Write, false, false) => "Run write".into(),
            (false, ConfirmActionKind::Erase, _, _) => "Run erase".into(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PendingConfirm {
    pub preview: PlanView,
}

#[derive(Clone, Debug)]
pub(crate) struct LastWriteIntent {
    pub range: ByteRange,
    pub differential: bool,
    pub skip_blank: bool,
    pub verify: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FillTarget {
    pub plane: omniprog_engine::BufferPlane,
    pub security: Option<usize>,
}

impl FillTarget {
    pub const MAIN: Self = Self {
        plane: omniprog_engine::BufferPlane::Main,
        security: None,
    };
    pub const SPARE: Self = Self {
        plane: omniprog_engine::BufferPlane::Spare,
        security: None,
    };
    pub fn security(index: usize) -> Self {
        Self {
            plane: omniprog_engine::BufferPlane::Main,
            security: Some(index),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillField {
    Offset,
    Length,
    Start,
    End,
    Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillMode {
    Byte,
    Word,
    Random,
}

impl FillMode {
    pub const fn next(self) -> Self {
        match self {
            Self::Byte => Self::Word,
            Self::Word => Self::Random,
            Self::Random => Self::Byte,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoStepChoice {
    IdCheck,
    Erase,
    Blank,
    Write,
    Verify,
}

#[derive(Clone, Debug)]
pub struct FillDialogState {
    pub target: FillTarget,
    pub mode: RangeMode,
    pub fill_mode: FillMode,
    pub offset_text: String,
    pub length_text: String,
    pub start_text: String,
    pub end_text: String,
    pub value_text: String,
    pub word_text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HexEditTarget {
    Main,
    Spare,
    Security(usize),
}

#[derive(Clone, Debug)]
pub struct PatternDialogState {
    pub range: ByteRange,
    pub dword: bool,
    pub value_text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadBoostRiskAction {
    EnableReadBoost,
    SelectSpeed(SpeedOption),
}

#[derive(Clone, Debug)]
pub enum Overlay {
    None,
    Advanced,
    More,
    Confirm(PlanView),
    Fill(FillDialogState),
    Pattern(PatternDialogState),
    ReadBoostRisk(ReadBoostRiskAction),
    FirmwareConfirm(PathBuf),
    ChipDetails,
    HexMenu { x: f64, y: f64 },
}

impl Overlay {
    pub fn is_open(&self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Per-register security data captured from the engine or edited locally.
#[derive(Clone, Debug)]
pub struct SecurityRegView {
    pub index: usize,
    pub number: u8,
    pub address: u16,
    pub size: usize,
    pub data: Option<Vec<u8>>,
    pub elapsed_ms: u64,
    pub modified: bool,
    pub loading: bool,
}

impl SecurityRegView {
    pub fn from_spec(index: usize, spec: &omniprog_core::security::SecurityRegisterSpec) -> Self {
        Self {
            index,
            number: spec.number,
            address: spec.address,
            size: spec.size,
            data: None,
            elapsed_ms: 0,
            modified: false,
            loading: false,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ChannelUiCache {
    pub initialized: bool,
    pub tab: RegionTab,
    pub range_mode: RangeMode,
    pub offset_text: String,
    pub length_text: String,
    pub alt_offset_text: String,
    pub alt_length_text: String,
    pub security: Vec<SecurityRegView>,
    pub security_index: usize,
    pub hex_selection: [Option<crate::hex::Selection>; 2],
    pub hex_cursor: [Option<crate::hex::SideCursor>; 2],
    pub hex_scroll: [usize; 2],
    pub hex_active: HexSide,
    pub selected_chip: Option<usize>,
    pub chip_source: Option<ChipSource>,
    pub detected_chip: Option<usize>,
    pub detection: Option<DetectionView>,
    pub has_backup: bool,
    pub hex_pending: [Option<(usize, u8)>; 2],
    pub spare_pending: [Option<(usize, u8)>; 2],
    pub security_pending: [Option<(usize, u8)>; 2],
    pub spare_selection: [Option<crate::hex::Selection>; 2],
    pub spare_cursor: [Option<crate::hex::SideCursor>; 2],
    pub spare_scroll: [usize; 2],
    pub spare_active: HexSide,
    pub security_selection: [Option<crate::hex::Selection>; 2],
    pub security_cursor: [Option<crate::hex::SideCursor>; 2],
    pub security_scroll: [usize; 2],
    pub buffer: BufferView,
    pub buffers_ready: bool,
    pub hex_buffers: [HexBuffer; 2],
    pub spare_buffers: [HexBuffer; 2],
}

impl Default for ChannelUiCache {
    fn default() -> Self {
        Self {
            initialized: false,
            tab: RegionTab::Main,
            range_mode: RangeMode::OffsetLength,
            offset_text: "0x0".into(),
            length_text: "0x100".into(),
            alt_offset_text: "0x0".into(),
            alt_length_text: "0x100".into(),
            security: Vec::new(),
            security_index: 0,
            hex_selection: [None, None],
            hex_cursor: [None, None],
            hex_scroll: [0, 0],
            hex_active: HexSide::Write,
            selected_chip: None,
            chip_source: None,
            detected_chip: None,
            detection: None,
            has_backup: false,
            hex_pending: [None, None],
            spare_pending: [None, None],
            security_pending: [None, None],
            spare_selection: [None, None],
            spare_cursor: [None, None],
            spare_scroll: [0, 0],
            spare_active: HexSide::Write,
            security_selection: [None, None],
            security_cursor: [None, None],
            security_scroll: [0, 0],
            buffer: BufferView::default(),
            buffers_ready: false,
            hex_buffers: [HexBuffer::empty(false), HexBuffer::empty(true)],
            spare_buffers: [HexBuffer::empty(false), HexBuffer::empty(true)],
        }
    }
}

// ---------------------------------------------------------------------------
// Workbench state
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum FooterBusy {
    Read,
    Blank,
    Verify,
    Write {
        differential: bool,
        skip_blank: bool,
    },
    Erase,
    AutoStep(Key),
    Pattern,
    Copy,
    Firmware,
    AutoProbe,
    Connect,
    Sfdp,
    BadBlocks,
    Benchmark,
    Train,
    Security {
        action: SecurityActionKind,
        number: u8,
    },
}

#[derive(Clone, Debug)]
pub enum FooterFailure {
    Read,
    Verify,
    Blank,
    Pattern,
    Write,
    Erase,
    Copy,
    Benchmark,
    Train,
    Firmware,
    ChipId,
    Sfdp,
    BadBlocks,
    Connect,
    SecurityRead,
    SecurityWrite,
    SecurityErase,
}

impl FooterFailure {
    pub fn title(&self, lang: Lang) -> String {
        match (self, lang) {
            (Self::Read, Lang::Zh) => "读取失败".into(),
            (Self::Read, Lang::En) => "Read failed".into(),
            (Self::Verify, Lang::Zh) => "校验失败".into(),
            (Self::Verify, Lang::En) => "Verify failed".into(),
            (Self::Blank, Lang::Zh) => "查空失败".into(),
            (Self::Blank, Lang::En) => "Blank check failed".into(),
            (Self::Pattern, Lang::Zh) => "图案检查失败".into(),
            (Self::Pattern, Lang::En) => "Pattern check failed".into(),
            (Self::Write, Lang::Zh) => "写入失败".into(),
            (Self::Write, Lang::En) => "Write failed".into(),
            (Self::Erase, Lang::Zh) => "擦除失败".into(),
            (Self::Erase, Lang::En) => "Erase failed".into(),
            (Self::Copy, Lang::Zh) => "片内复制失败".into(),
            (Self::Copy, Lang::En) => "Production copy failed".into(),
            (Self::Benchmark, Lang::Zh) => "测速失败".into(),
            (Self::Benchmark, Lang::En) => "Benchmark failed".into(),
            (Self::Train, Lang::Zh) => "SPI训练失败".into(),
            (Self::Train, Lang::En) => "SPI training failed".into(),
            (Self::Firmware, Lang::Zh) => "XTW-5 固件更新失败".into(),
            (Self::Firmware, Lang::En) => "XTW-5 firmware update failed".into(),
            (Self::ChipId, Lang::Zh) => "ID 校验失败".into(),
            (Self::ChipId, Lang::En) => "ID check failed".into(),
            (Self::Sfdp, Lang::Zh) => "SFDP 读取失败".into(),
            (Self::Sfdp, Lang::En) => "SFDP read failed".into(),
            (Self::BadBlocks, Lang::Zh) => "坏块扫描失败".into(),
            (Self::BadBlocks, Lang::En) => "Bad block scan failed".into(),
            (Self::Connect, Lang::Zh) => "连接失败".into(),
            (Self::Connect, Lang::En) => "Connection failed".into(),
            (Self::SecurityRead, Lang::Zh) => "读取安全寄存器失败".into(),
            (Self::SecurityRead, Lang::En) => "Read security register failed".into(),
            (Self::SecurityWrite, Lang::Zh) => "写入安全寄存器失败".into(),
            (Self::SecurityWrite, Lang::En) => "Write security register failed".into(),
            (Self::SecurityErase, Lang::Zh) => "擦除安全寄存器失败".into(),
            (Self::SecurityErase, Lang::En) => "Erase security register failed".into(),
        }
    }
}

/// Bilingual footer activity text mirroring the legacy `progress_text`.
/// Structured failure detail retained so switching the UI language re-renders
/// the footer instead of freezing the language used when the error occurred.
#[derive(Clone, Debug)]
pub enum FailureDetail {
    Engine(Box<EngineError>),
    Raw(String),
}

impl FailureDetail {
    pub fn text(&self, lang: Lang) -> String {
        match self {
            Self::Engine(error) => crate::messages::engine_error_detail_text(lang, error),
            Self::Raw(detail) => crate::messages::localize_error_detail(lang, detail),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Engine(_) => false,
            Self::Raw(detail) => detail.is_empty(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum FooterText {
    Default,
    Busy(FooterBusy),
    Progress {
        phase: Phase,
        message: Option<String>,
        firmware: bool,
        done: u64,
        total: u64,
    },
    Cancelling,
    SecurityDone {
        action: SecurityActionKind,
        number: u8,
    },
    Result(Box<ResultMsg>),
    BadBlocks(Vec<u64>),
    Failure {
        title: FooterFailure,
        detail: Option<FailureDetail>,
    },
    EngineError(Box<ResultMsg>),
}

impl FooterText {
    fn progress_note_text(lang: Lang, note: &str) -> String {
        if lang == Lang::Zh {
            return note.to_string();
        }
        match note {
            "读取源芯片" => "Read source chip".into(),
            "读取目标芯片基线" => "Read destination baseline".into(),
            "目标 RMW 差分写入" => "Destination differential RMW write".into(),
            "校验目标芯片" => "Verify destination chip".into(),
            "按芯片标称擦除时间估算" => "Estimated from chip nominal erase time".into(),
            _ => note.to_string(),
        }
    }

    pub fn text(&self, lang: Lang) -> String {
        let zh = lang == Lang::Zh;
        match self {
            Self::Default => String::new(),
            Self::Busy(busy) => {
                let label = match busy {
                    FooterBusy::Read => if zh { "读取" } else { "Reading" }.to_string(),
                    FooterBusy::Blank => if zh { "查空" } else { "Checking blank" }.to_string(),
                    FooterBusy::Verify => if zh { "校验" } else { "Verifying" }.to_string(),
                    FooterBusy::Write {
                        differential,
                        skip_blank,
                    } => match (*differential, *skip_blank, zh) {
                        (true, true, true) => "跳空+差分写入".into(),
                        (true, true, false) => "Skip blank + differential write".into(),
                        (true, false, true) => "差分写入".into(),
                        (true, false, false) => "Differential write".into(),
                        (false, true, true) => "跳空写入".into(),
                        (false, true, false) => "Skip blank write".into(),
                        (false, false, true) => "写入".into(),
                        (false, false, false) => "Writing".into(),
                    },
                    FooterBusy::Erase => if zh { "擦除" } else { "Erasing" }.to_string(),
                    FooterBusy::AutoStep(key) => {
                        format!(
                            "{} {}",
                            if zh { "自动：" } else { "Auto: " },
                            tr(lang, *key)
                        )
                    }
                    FooterBusy::Pattern => if zh {
                        "图案检查"
                    } else {
                        "Checking pattern"
                    }
                    .to_string(),
                    FooterBusy::Copy => if zh { "量产复制" } else { "Copying chip" }.to_string(),
                    FooterBusy::Firmware => if zh {
                        "XTW-5 固件更新"
                    } else {
                        "XTW-5 firmware update"
                    }
                    .to_string(),
                    FooterBusy::AutoProbe => {
                        if zh { "自动探测" } else { "Auto-detect" }.to_string()
                    }
                    FooterBusy::Connect => if zh { "连接" } else { "Connecting" }.to_string(),
                    FooterBusy::Sfdp => if zh { "读取 SFDP" } else { "Reading SFDP" }.to_string(),
                    FooterBusy::BadBlocks => if zh {
                        "扫描坏块"
                    } else {
                        "Scanning bad blocks"
                    }
                    .to_string(),
                    FooterBusy::Benchmark => if zh { "测速" } else { "Benchmarking" }.to_string(),
                    FooterBusy::Train => if zh {
                        "SPI自动训练"
                    } else {
                        "SPI auto training"
                    }
                    .to_string(),
                    FooterBusy::Security { action, number } => match action {
                        SecurityActionKind::Read => {
                            if zh {
                                format!("读取安全寄存器 {number}")
                            } else {
                                format!("Reading security register {number}")
                            }
                        }
                        SecurityActionKind::Write => {
                            if zh {
                                format!("写入安全寄存器 {number}")
                            } else {
                                format!("Writing security register {number}")
                            }
                        }
                        SecurityActionKind::Erase => {
                            if zh {
                                format!("擦除安全寄存器 {number}")
                            } else {
                                format!("Erasing security register {number}")
                            }
                        }
                    },
                };
                format!("{label}…")
            }
            Self::Progress {
                phase,
                message,
                firmware,
                done,
                total,
            } => {
                if *firmware {
                    let (label, note) = match phase {
                        Phase::Programming => (
                            if zh {
                                "写入固件中"
                            } else {
                                "Writing firmware"
                            }
                            .to_string(),
                            if zh {
                                format!("{done}/{total} 块")
                            } else {
                                format!("{done}/{total} blocks")
                            },
                        ),
                        Phase::Verifying => (
                            if zh {
                                "校验固件中"
                            } else {
                                "Verifying firmware"
                            }
                            .to_string(),
                            if *done > 0 {
                                if zh { "校验通过" } else { "Verify passed" }.to_string()
                            } else {
                                if zh { "校验中" } else { "Verifying" }.to_string()
                            },
                        ),
                        Phase::Polling => (
                            if zh {
                                "等待设备"
                            } else {
                                "Waiting for device"
                            }
                            .to_string(),
                            if *done > 0 {
                                if zh {
                                    "设备已就绪"
                                } else {
                                    "Device ready"
                                }
                                .to_string()
                            } else {
                                if zh {
                                    "等待设备重启"
                                } else {
                                    "Waiting for device reboot"
                                }
                                .to_string()
                            },
                        ),
                        _ => (String::new(), String::new()),
                    };
                    if label.is_empty() {
                        return String::new();
                    }
                    return if note.is_empty() {
                        label
                    } else {
                        format!("{label} {note}")
                    };
                }
                let label = match (phase, zh) {
                    (Phase::Detecting, true) => "检测中",
                    (Phase::Detecting, false) => "Detecting",
                    (Phase::Reading, true) => "读取中",
                    (Phase::Reading, false) => "Reading",
                    (Phase::ReadingBackup, true) => "读取备份中",
                    (Phase::ReadingBackup, false) => "Reading backup",
                    (Phase::Erasing, true) => "擦除中",
                    (Phase::Erasing, false) => "Erasing",
                    (Phase::Programming, true) => "写入中",
                    (Phase::Programming, false) => "Programming",
                    (Phase::Verifying, true) => "校验中",
                    (Phase::Verifying, false) => "Verifying",
                    (Phase::BlankChecking, true) => "查空中",
                    (Phase::BlankChecking, false) => "Checking blank",
                    (Phase::Polling, true) => "等待芯片",
                    (Phase::Polling, false) => "Waiting for chip",
                    (Phase::Sfdp, true) => "读取 SFDP",
                    (Phase::Sfdp, false) => "Reading SFDP",
                    (Phase::Onfi, true) => "读取 ONFI",
                    (Phase::Onfi, false) => "Reading ONFI",
                    (Phase::Copying, true) => "复制中",
                    (Phase::Copying, false) => "Copying",
                };
                let note = message
                    .as_deref()
                    .map(|m| Self::progress_note_text(lang, m))
                    .unwrap_or_default();
                if note.is_empty() {
                    label.to_string()
                } else {
                    format!("{label} {note}")
                }
            }
            Self::Cancelling => if zh {
                "正在取消…"
            } else {
                "Cancelling…"
            }
            .to_string(),
            Self::SecurityDone { action, number } => match action {
                SecurityActionKind::Read => {
                    if zh {
                        format!("安全寄存器 {number} 已读取")
                    } else {
                        format!("Security register {number} read")
                    }
                }
                SecurityActionKind::Write => {
                    if zh {
                        format!("安全寄存器 {number} 已写入")
                    } else {
                        format!("Security register {number} written")
                    }
                }
                SecurityActionKind::Erase => {
                    if zh {
                        format!("安全寄存器 {number} 已擦除")
                    } else {
                        format!("Security register {number} erased")
                    }
                }
            },
            Self::Result(msg) => msg.footer_text(lang).unwrap_or_default(),
            Self::BadBlocks(blocks) => {
                if blocks.is_empty() {
                    if zh {
                        "未发现坏块"
                    } else {
                        "No bad blocks found"
                    }
                    .to_string()
                } else {
                    let list = blocks
                        .iter()
                        .take(64)
                        .map(|b| b.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    if zh {
                        format!("发现 {} 个坏块: {list}", blocks.len())
                    } else {
                        format!("Found {} bad block(s): {list}", blocks.len())
                    }
                }
            }
            Self::Failure { title, detail } => {
                let t = title.title(lang);
                let detail = detail
                    .as_ref()
                    .filter(|detail| !detail.is_empty())
                    .map(|detail| detail.text(lang))
                    .unwrap_or_default();
                if detail.is_empty() {
                    t
                } else {
                    format!("{t}: {detail}")
                }
            }
            Self::EngineError(msg) => {
                if let ResultMsg::EngineError { id, params, detail } = msg.as_ref() {
                    if let Some((title, detail)) = crate::messages::security_failure_parts(
                        lang,
                        *id,
                        params,
                        detail.as_deref(),
                    ) {
                        return if detail.is_empty() {
                            title
                        } else {
                            format!("{title}: {detail}")
                        };
                    }
                    let lines = msg.lines(lang);
                    if lines.len() > 1 {
                        let second = lines[1]
                            .strip_prefix("技术细节：")
                            .or_else(|| lines[1].strip_prefix("Technical detail: "))
                            .unwrap_or(&lines[1]);
                        return format!("{}: {second}", lines[0]);
                    }
                    return lines.first().cloned().unwrap_or_default();
                }
                msg.lines(lang).first().cloned().unwrap_or_default()
            }
        }
    }
}

/// Payload prepared for the system clipboard; the success log is emitted
/// only after the OS clipboard write actually completes.
#[derive(Clone, Debug)]
pub struct ClipboardCopy {
    pub start: usize,
    pub end: usize,
    pub bytes: Vec<u8>,
    pub text: String,
}

pub struct WorkbenchState {
    pub lang: Lang,
    pub(crate) engine: Engine,
    pub(crate) hotplug: Option<Box<dyn HotplugWatcher>>,
    pub(crate) last_hotplug_poll: Instant,
    pub(crate) pending_hotplug_refresh: Option<(DriverBackend, Instant)>,
    pub devices: Vec<DeviceInfo>,
    pub selected_device: usize,
    /// Legacy device combo starts at the `自动选择` entry: connect requests
    /// the first available device (`open_with(None)`) instead of a fixed index.
    pub device_auto_select: bool,
    pub connected: bool,
    pub connecting: bool,
    pub interface_index: usize,
    pub profile_index: usize,
    pub channel_index: usize,
    pub speed_index: usize,
    pub speed_auto_train: bool,
    pub speed_dirty: bool,
    pub read_boost_enabled: bool,
    pub read_boost_applied: bool,
    pub write_boost_enabled: bool,
    pub write_boost_applied: bool,
    pub vcc_index: usize,
    pub vcc_applied_index: usize,
    pub device_rev: u64,
    pub chips: Vec<ChipInfo>,
    pub chips_total: usize,
    pub detected_chip: Option<usize>,
    pub selected_chip: Option<usize>,
    pub chip_source: Option<ChipSource>,
    pub family_index: usize,
    pub search_query: String,
    pub search_open_pending: bool,
    /// Live search debounce: the query is sent once this deadline passes.
    pub(crate) pending_search_due: Option<Instant>,
    /// Multi-match explicit search moves focus to the result list once
    /// (legacy opened and focused the chip dropdown).
    pub chip_list_focus_pending: bool,
    pub candidates: Vec<usize>,
    pub candidates_rev: u64,
    pub options: OperationOptions,
    pub hex: HexWorkspace,
    pub tab: RegionTab,
    pub range_mode: RangeMode,
    pub offset_text: String,
    pub length_text: String,
    /// The inactive range pair, kept in sync like the legacy workbench so a
    /// mode toggle after invalid input restores the last valid values.
    pub alt_offset_text: String,
    pub alt_length_text: String,
    pub range_rev: u64,
    pub op: OperationState,
    pub uncertain: bool,
    pub indeterminate: Option<IndeterminateState>,
    pub logs: Vec<LogEntry>,
    pub results: Vec<ResultEntry>,
    pub log_scroll: usize,
    pub detail_scroll: usize,
    pub overlay_scroll: usize,
    /// Confirmation dialog expanded technical details (info icon).
    pub confirm_details: bool,
    pub footer_text: FooterText,
    pub(crate) overlay_scroll_max: std::cell::Cell<usize>,
    pub(crate) log_view_lines: usize,
    pub(crate) detail_view_lines: usize,
    pub jump_target: Option<usize>,
    pub force_single: bool,
    pub always_on_top: bool,
    pub auto_panel_open: bool,
    pub auto_steps: AutoSteps,
    pub has_backup: bool,
    pub error_notice: Option<ErrorNotice>,
    pub dismissed_notice: Option<NoticeKind>,
    pub xtw_copy_direction: usize,
    pub overlay: Overlay,
    pub security_regs: Vec<SecurityRegView>,
    pub security_index: usize,
    pub security_hex: HexWorkspace,
    pub spare_hex: HexWorkspace,
    pub detection: Option<DetectionView>,
    pub ui_rev: u64,
    pub(crate) clock_seconds: u32,
    pub(crate) session: Option<SessionView>,
    pub(crate) read_only: Option<ReadOnlyView>,
    pub(crate) diagnostic: Option<Diagnostic>,
    pub(crate) connection_error: Option<ConnectionFailure>,
    pub(crate) buffer: BufferView,
    pub(crate) buffers_ready: bool,
    pub(crate) chips_loaded: bool,
    pub(crate) placeholder_device: DeviceInfo,
    pub(crate) real_devices: [Vec<DeviceInfo>; TransportChoice::COUNT],
    pub(crate) listed: [bool; TransportChoice::COUNT],
    pub(crate) list_failed: [bool; TransportChoice::COUNT],
    pub(crate) list_failed_reason: [Option<Key>; TransportChoice::COUNT],
    pub(crate) pending_connect: Option<PendingConnect>,
    pub(crate) probe_slots: Vec<usize>,
    pub(crate) probe_waiting_list: Option<usize>,
    pub(crate) probe_active: bool,
    pub(crate) probe_fallback_mock: bool,
    pub(crate) probe_profile_id: String,
    pub(crate) probe_current: Option<DeviceTarget>,
    pub(crate) active_pattern: Option<(ByteRange, MemoryPattern)>,
    pub(crate) pending_copy: Option<PendingCopyUi>,
    pub(crate) pending_confirm: Option<PendingConfirm>,
    pub(crate) pending_preview: Option<PreviewIntent>,
    pub(crate) pending_prepare: bool,
    pub(crate) pending_prepare_kind: Option<OpKind>,
    pub(crate) auto_flow: Option<AutoFlow>,
    pub(crate) ui_channel: usize,
    pub(crate) channel_ui: [ChannelUiCache; 2],
    pub(crate) pending_demo: bool,
    pub(crate) pending_demo_note: bool,
    pub(crate) demo_file: Option<PathBuf>,
    pub(crate) pending_bad_blocks: Vec<u64>,
    pub(crate) last_write: Option<LastWriteIntent>,
    pub(crate) suppress_next_error: Option<MessageId>,
    pub(crate) suppress_error_downgrade: bool,
    pub(crate) clock_initialized: bool,
    pub(crate) hex_layout_mode: Option<u8>,
}

impl WorkbenchState {
    pub fn new(cfg: Config) -> Self {
        let engine = Engine::spawn();
        let hotplug = cfg.hotplug.then(omniprog_platform::system_hotplug_watcher);
        Self::with_engine_inner(cfg, engine, hotplug)
    }

    /// Construct a workbench around an injected engine (tests use providers
    /// with scripted failures or synchronous mocks).
    pub fn with_engine(cfg: Config, engine: Engine) -> Self {
        Self::with_engine_inner(cfg, engine, None)
    }

    pub(crate) fn with_engine_inner(
        cfg: Config,
        engine: Engine,
        hotplug: Option<Box<dyn HotplugWatcher>>,
    ) -> Self {
        let lang = cfg.lang;
        let selected_device = 0;
        let speed_index = 0;
        let interface_index = match cfg.device {
            Some(DeviceChoice::Mock(_)) => 0,
            Some(DeviceChoice::RealXtw5) => 4,
            Some(DeviceChoice::RealCh341a) => 1,
            Some(DeviceChoice::RealAny) => 4,
            // Legacy starts on the Mock transport, disconnected.
            None => 0,
        };

        let mut state = Self {
            lang,
            engine,
            hotplug,
            last_hotplug_poll: omniprog_platform::monotonic_now(),
            pending_hotplug_refresh: None,
            devices: Vec::new(),
            selected_device,
            device_auto_select: true,
            connected: false,
            connecting: false,
            interface_index,
            profile_index: 0,
            channel_index: 0,
            speed_index,
            speed_auto_train: false,
            speed_dirty: false,
            read_boost_enabled: false,
            read_boost_applied: false,
            write_boost_enabled: false,
            write_boost_applied: false,
            vcc_index: 0,
            vcc_applied_index: 0,
            device_rev: 1,
            chips: Vec::new(),
            chips_total: 0,
            detected_chip: None,
            selected_chip: None,
            chip_source: None,
            family_index: 0,
            search_query: String::new(),
            search_open_pending: false,
            pending_search_due: None,
            chip_list_focus_pending: false,
            candidates: Vec::new(),
            candidates_rev: 1,
            options: OperationOptions::default(),
            hex: HexWorkspace::empty(),
            tab: RegionTab::Main,
            range_mode: RangeMode::OffsetLength,
            offset_text: "0x0".into(),
            length_text: "0x100".into(),
            alt_offset_text: "0x0".into(),
            alt_length_text: "0x100".into(),
            range_rev: 1,
            op: OperationState::idle(),
            uncertain: false,
            indeterminate: None,
            logs: Vec::new(),
            results: Vec::new(),
            log_scroll: 0,
            detail_scroll: 0,
            overlay_scroll: 0,
            confirm_details: false,
            footer_text: FooterText::Default,
            overlay_scroll_max: std::cell::Cell::new(0),
            log_view_lines: 1,
            detail_view_lines: 1,
            jump_target: None,
            force_single: cfg.force_single,
            always_on_top: false,
            auto_panel_open: false,
            auto_steps: AutoSteps::all(),
            has_backup: false,
            error_notice: None,
            dismissed_notice: None,
            xtw_copy_direction: 0,
            overlay: Overlay::None,
            security_regs: Vec::new(),
            security_index: 0,
            security_hex: HexWorkspace::empty(),
            spare_hex: HexWorkspace::empty(),
            detection: None,
            ui_rev: 1,
            clock_seconds: 12 * 3600 + 4 * 60 + 18,
            session: None,
            read_only: None,
            diagnostic: None,
            connection_error: None,
            buffer: BufferView::default(),
            buffers_ready: false,
            chips_loaded: false,
            placeholder_device: DeviceInfo {
                target: DeviceTarget::Mock(MockProfile::Generic),
                id: String::new(),
                model: "—".into(),
                firmware: String::new(),
                simulated: false,
                detail: String::new(),
                channels: vec![ChannelOption::Spi1],
                speeds: vec![SpeedOption::Mhz18],
                default_speed: 0,
            },
            real_devices: std::array::from_fn(|_| Vec::new()),
            listed: std::array::from_fn(|index| index == 0),
            list_failed: [false; TransportChoice::COUNT],
            list_failed_reason: [None; TransportChoice::COUNT],
            pending_connect: None,
            probe_slots: Vec::new(),
            probe_waiting_list: None,
            probe_active: false,
            probe_fallback_mock: false,
            probe_profile_id: String::new(),
            probe_current: None,
            active_pattern: None,
            pending_copy: None,
            pending_confirm: None,
            pending_preview: None,
            pending_prepare: false,
            pending_prepare_kind: None,
            auto_flow: None,
            ui_channel: 0,
            channel_ui: [ChannelUiCache::default(), ChannelUiCache::default()],
            pending_demo: false,
            pending_demo_note: false,
            demo_file: None,
            pending_bad_blocks: Vec::new(),
            last_write: None,
            suppress_next_error: None,
            suppress_error_downgrade: false,
            clock_initialized: false,
            hex_layout_mode: None,
        };
        state.devices = state.rebuild_device_list();
        state.sync_mock_selection();

        // Load the bundled chip database. Like legacy, the default startup
        // does not enumerate real programmers until an interface is chosen.
        state.send(omniprog_engine::Command::SearchChips {
            query: String::new(),
            family: None,
            limit: CHIP_PAGE_LIMIT,
        });
        if cfg.device.is_some() || cfg.offline {
            for choice in TransportChoice::available() {
                if let Some(backend) = choice.backend() {
                    state.send(omniprog_engine::Command::ListDevices { backend });
                }
            }
        }

        let demo_requested = !cfg.empty;
        if cfg.offline {
            state.push_log(Severity::Warn, LogMsg::NeedConnection);
            let choice = cfg
                .device
                .unwrap_or(DeviceChoice::Mock(MockProfile::Generic));
            state.pending_connect = Some(PendingConnect {
                choice,
                auto_default: false,
                offline: true,
            });
        } else if let Some(choice) = cfg.device {
            match choice.mock_profile() {
                Some(profile) => {
                    state.select_mock_target(profile);
                    state.start_connect(choice, demo_requested, false);
                }
                None => {
                    state.pending_connect = Some(PendingConnect {
                        choice,
                        auto_default: false,
                        offline: false,
                    });
                }
            }
        } else {
            // Legacy startup: Mock selected, disconnected, no auto-connect.
            state.select_mock_target(MockProfile::Generic);
        }
        state
    }

    pub(crate) fn rebuild_device_list(&self) -> Vec<DeviceInfo> {
        match TransportChoice::from_index(self.interface_index) {
            TransportChoice::Mock => vec![
                mock_device_info(MockProfile::Generic),
                mock_device_info(MockProfile::Xtw5f),
                mock_device_info(MockProfile::Ch341a),
            ],
            transport => self.real_devices[transport.index()].clone(),
        }
    }

    pub(crate) fn sync_mock_selection(&mut self) {
        if self.devices.is_empty() {
            self.devices = self.rebuild_device_list();
        }
        if self.selected_device >= self.devices.len() {
            self.selected_device = self.devices.len().saturating_sub(1);
        }
        let selected = self.devices.get(self.selected_device).cloned();
        if let Some(dev) = selected {
            let channel_len = if self.is_xtw5_interface() {
                3
            } else {
                dev.channels.len()
            };
            let speed_len = if self.is_xtw5_interface() {
                5
            } else {
                dev.speeds.len()
            };
            self.channel_index = self.channel_index.min(channel_len.saturating_sub(1));
            self.speed_index = self.speed_index.min(speed_len.saturating_sub(1));
        }
        self.device_rev = self.device_rev.wrapping_add(1);
    }

    pub(crate) fn select_mock_target(&mut self, profile: MockProfile) {
        if let Some(index) = self
            .devices
            .iter()
            .position(|d| matches!(&d.target, DeviceTarget::Mock(p) if *p == profile))
        {
            self.selected_device = index;
            let dev = &self.devices[index];
            self.channel_index = 0;
            self.speed_index = dev.default_speed;
            self.device_rev = self.device_rev.wrapping_add(1);
        }
    }

    pub(crate) fn select_real_target(
        &mut self,
        backend: DriverBackend,
        entry_index: usize,
    ) -> bool {
        if let Some(index) = self.devices.iter().position(|d| {
            matches!(&d.target, DeviceTarget::Real { backend: b, index: i, .. } if *b == backend && *i == entry_index)
        }) {
            self.selected_device = index;
            let dev = &self.devices[index];
            self.channel_index = 0;
            self.speed_index = dev.default_speed;
            self.device_rev = self.device_rev.wrapping_add(1);
            true
        } else {
            false
        }
    }

    // -- helpers -----------------------------------------------------------

    pub(crate) fn next_time(&mut self) -> String {
        self.clock_seconds = self.clock_seconds.wrapping_add(1);
        fmt_clock(self.clock_seconds)
    }

    pub fn push_log(&mut self, level: Severity, msg: LogMsg) {
        let pinned = self.log_scroll > 0;
        let time = self.next_time();
        self.logs.push(LogEntry { time, level, msg });
        if self.logs.len() > 400 {
            let drop = self.logs.len() - 400;
            self.logs.drain(..drop);
        }
        if pinned {
            // Legacy disables log auto-follow while the user is reading older
            // lines: keep the same top line visible when new entries arrive.
            self.log_scroll = self.log_scroll.saturating_add(1).min(self.log_max_scroll());
        }
    }

    pub fn push_result(&mut self, level: Severity, msg: ResultMsg) {
        let pinned = self.detail_scroll > 0;
        let added_lines = if pinned {
            msg.lines(self.lang).len()
        } else {
            0
        };
        if msg.footer_text(Lang::Zh).is_some() {
            self.footer_text = FooterText::Result(Box::new(msg.clone()));
        }
        self.results.push(ResultEntry { level, msg });
        if self.results.len() > 60 {
            let drop = self.results.len() - 60;
            self.results.drain(..drop);
        }
        if pinned {
            self.detail_scroll = self
                .detail_scroll
                .saturating_add(added_lines)
                .min(self.detail_max_scroll());
        }
    }

    pub(crate) fn log_deny(&mut self, deny: WriteDeny) {
        if deny == WriteDeny::Busy {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
        } else {
            self.push_log(Severity::Warn, LogMsg::Blocked(deny));
        }
    }

    pub fn device(&self) -> &DeviceInfo {
        if self.devices.is_empty() {
            &self.placeholder_device
        } else {
            &self.devices[self
                .selected_device
                .min(self.devices.len().saturating_sub(1))]
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only.is_some()
    }

    pub fn selected_chip_info(&self) -> Option<&ChipInfo> {
        self.selected_chip.and_then(|i| self.chips.get(i))
    }

    pub fn detected_chip_info(&self) -> Option<&ChipInfo> {
        self.detected_chip.and_then(|i| self.chips.get(i))
    }

    pub fn chip_mismatch(&self) -> bool {
        match (self.detected_chip, self.selected_chip) {
            (Some(d), Some(s)) => {
                self.chips.get(d).map(|c| c.engine_id) != self.chips.get(s).map(|c| c.engine_id)
            }
            _ => false,
        }
    }

    pub fn notice(&self) -> Option<NoticeKind> {
        if self.uncertain {
            return Some(NoticeKind::Uncertain);
        }
        if self.error_notice.is_some() {
            return Some(NoticeKind::Error);
        }
        if self.connection_error.is_some() || self.diagnostic.is_some() {
            return Some(if self.diagnostic.is_some() {
                NoticeKind::Diagnostic
            } else {
                NoticeKind::ConnectionFailed
            });
        }
        if !self.connected {
            return Some(NoticeKind::Offline);
        }
        if self.read_only.is_some() {
            return Some(NoticeKind::ReadOnlyDevice);
        }
        if self.chip_mismatch() {
            return Some(NoticeKind::Mismatch);
        }
        None
    }

    pub fn visible_notice(&self) -> Option<NoticeKind> {
        let kind = self.notice()?;
        (self.dismissed_notice != Some(kind)).then_some(kind)
    }

    pub fn dismiss_notice(&mut self) -> bool {
        let Some(kind) = self.notice() else {
            return false;
        };
        if self.dismissed_notice == Some(kind) {
            return false;
        }
        self.dismissed_notice = Some(kind);
        true
    }

    pub fn notice_text(&self, lang: Lang) -> Option<String> {
        let kind = self.notice()?;
        Some(match kind {
            NoticeKind::Error => self
                .error_notice
                .as_ref()
                .map(|notice| notice.text(lang))
                .unwrap_or_else(|| tr(lang, Key::NoticeOffline).to_string()),
            NoticeKind::Uncertain => tr(lang, Key::NoticeUncertain).to_string(),
            NoticeKind::ChannelAuto => tr(lang, Key::NoticeChannelAuto).to_string(),
            NoticeKind::Diagnostic => match &self.diagnostic {
                Some(diagnostic) => crate::messages::diagnostic_notice_text(lang, diagnostic),
                None => tr(lang, Key::NoticeOffline).to_string(),
            },
            NoticeKind::ConnectionFailed => match &self.connection_error {
                Some(failure) => crate::messages::engine_log_text(
                    lang,
                    failure.message_id,
                    &failure.params,
                    failure.detail.as_deref(),
                ),
                None => tr(lang, Key::NoticeOffline).to_string(),
            },
            NoticeKind::ReadOnlyDevice => match &self.read_only {
                Some(reason) => crate::messages::read_only_reason_text(
                    lang,
                    reason.message_id,
                    reason.model.as_deref(),
                    reason.firmware.as_deref(),
                ),
                None => tr(lang, Key::NoticeReadOnly).to_string(),
            },
            NoticeKind::Mismatch => tr(lang, Key::NoticeMismatch).to_string(),
            NoticeKind::Offline => tr(lang, Key::NoticeOffline).to_string(),
        })
    }

    /// Apply the rendered HEX layout. Legacy resets the HEX window to the top
    /// when resizing crosses a layout breakpoint (single, dual compact, dual
    /// with ASCII); ordinary row/height changes only clamp scroll.
    pub(crate) fn set_hex_layout(&mut self, single_view: bool, show_ascii: bool, rows: usize) {
        let mode = if single_view {
            0
        } else if show_ascii {
            2
        } else {
            1
        };
        if self
            .hex_layout_mode
            .is_some_and(|previous| previous != mode)
        {
            for ws in [&mut self.hex, &mut self.spare_hex, &mut self.security_hex] {
                ws.scroll_rows = [0, 0];
            }
        }
        self.hex_layout_mode = Some(mode);
        let dual = !single_view;
        self.hex.dual = dual;
        self.spare_hex.dual = dual;
        self.security_hex.dual = dual;
        self.hex.set_view_rows(rows);
        self.spare_hex.set_view_rows(rows);
        self.security_hex.set_view_rows(rows);
    }

    pub(crate) fn set_pane_view_lines(&mut self, log: usize, detail: usize) {
        self.log_view_lines = log.max(1);
        self.detail_view_lines = detail.max(1);
        let log_max = self.logs.len().saturating_sub(self.log_view_lines);
        self.log_scroll = self.log_scroll.min(log_max);
        let detail_max = self
            .result_line_count()
            .saturating_sub(self.detail_view_lines);
        self.detail_scroll = self.detail_scroll.min(detail_max);
    }

    pub(crate) fn result_line_count(&self) -> usize {
        self.results
            .iter()
            .map(|entry| entry.lines(self.lang).len())
            .sum()
    }

    pub(crate) fn log_max_scroll(&self) -> usize {
        self.logs.len().saturating_sub(self.log_view_lines.max(1))
    }

    pub(crate) fn detail_max_scroll(&self) -> usize {
        self.result_line_count()
            .saturating_sub(self.detail_view_lines.max(1))
    }

    /// Scroll the log pane; positive delta moves toward older lines.
    pub fn scroll_log_lines(&mut self, delta: i32) -> bool {
        let max = self.log_max_scroll();
        let old = self.log_scroll.min(max);
        let new = if delta >= 0 {
            old.saturating_add(delta as usize).min(max)
        } else {
            old.saturating_sub(delta.unsigned_abs() as usize)
        };
        if new == old {
            return false;
        }
        self.log_scroll = new;
        true
    }

    pub fn scroll_detail_lines(&mut self, delta: i32) -> bool {
        let max = self.detail_max_scroll();
        let old = self.detail_scroll.min(max);
        let new = if delta >= 0 {
            old.saturating_add(delta as usize).min(max)
        } else {
            old.saturating_sub(delta.unsigned_abs() as usize)
        };
        if new == old {
            return false;
        }
        self.detail_scroll = new;
        true
    }

    pub fn scroll_overlay_lines(&mut self, delta: i32) -> bool {
        let max = self.overlay_scroll_max.get();
        let old = self.overlay_scroll.min(max);
        let new = if delta < 0 {
            old.saturating_sub((-delta) as usize)
        } else {
            old.saturating_add(delta as usize).min(max)
        };
        if new == old {
            return false;
        }
        self.overlay_scroll = new;
        true
    }

    pub fn toggle_confirm_details(&mut self) -> bool {
        if !matches!(self.overlay, Overlay::Confirm(_)) {
            return false;
        }
        self.confirm_details = !self.confirm_details;
        self.overlay_scroll = 0;
        true
    }

    pub fn jump_log_latest(&mut self) -> bool {
        if self.log_scroll == 0 {
            return false;
        }
        self.log_scroll = 0;
        true
    }

    pub fn jump_detail_latest(&mut self) -> bool {
        if self.detail_scroll == 0 {
            return false;
        }
        self.detail_scroll = 0;
        true
    }

    pub fn fork_device_labels(&self) -> Vec<String> {
        if self.interface_index == TransportChoice::Mock.index() {
            // Legacy Mock transport shows only the disabled `自动选择` entry.
            return vec![tr(self.lang, Key::DeviceAutoSelect).to_string()];
        }
        let mut labels: Vec<String> = self.devices.iter().map(|d| d.label(self.lang)).collect();
        labels.insert(0, tr(self.lang, Key::DeviceAutoSelect).to_string());
        labels
    }

    /// Combo index corresponding to the current device selection.
    pub fn device_combo_selection(&self) -> usize {
        if self.interface_index == TransportChoice::Mock.index() || self.device_auto_select {
            0
        } else {
            self.selected_device + 1
        }
    }

    pub fn channel_labels(&self) -> Vec<String> {
        if self.is_xtw5_interface() {
            return vec![
                tr(self.lang, Key::ChannelAuto).to_string(),
                tr(self.lang, Key::ChannelCh0).to_string(),
                tr(self.lang, Key::ChannelCh1).to_string(),
            ];
        }
        self.device()
            .channels
            .iter()
            .map(|c| i18n::tr(self.lang, c.key()).to_string())
            .collect()
    }

    pub fn interface_labels(&self) -> Vec<String> {
        TransportChoice::available()
            .iter()
            .map(|c| i18n::tr(self.lang, c.label_key()).to_string())
            .collect()
    }

    /// Menu row corresponding to the active interface.
    pub fn interface_selection(&self) -> usize {
        TransportChoice::from_index(self.interface_index).combo_index()
    }

    /// True once every selectable real transport has answered enumeration.
    pub fn lists_ready(&self) -> bool {
        TransportChoice::real_slots().all(|slot| self.listed[slot])
    }

    pub fn profile_labels(&self) -> Vec<String> {
        let choice = TransportChoice::from_index(self.interface_index);
        choice
            .profiles()
            .iter()
            .map(|p| i18n::profile_label(self.lang, p.id).to_string())
            .collect()
    }

    pub fn profile_id_current(&self) -> &'static str {
        let choice = TransportChoice::from_index(self.interface_index);
        choice
            .profiles()
            .get(
                self.profile_index
                    .min(choice.profiles().len().saturating_sub(1)),
            )
            .map(|p| p.id)
            .unwrap_or_else(|| choice.default_profile_id())
    }

    pub fn vcc_labels(&self) -> Vec<String> {
        let mut labels = vec![tr(self.lang, Key::VccAuto).to_string()];
        labels.extend(SpiVcc::ALL.iter().map(|v| v.label().to_string()));
        labels
    }

    pub fn vcc_setting(&self) -> Option<SpiVcc> {
        if self.vcc_index == 0 {
            None
        } else {
            SpiVcc::ALL.get(self.vcc_index - 1).copied()
        }
    }

    pub fn vcc_index_of(vcc: Option<SpiVcc>) -> usize {
        vcc.and_then(|value| SpiVcc::ALL.iter().position(|item| *item == value))
            .map(|index| index + 1)
            .unwrap_or(0)
    }

    /// Speed options exposed by the current programmer. The XTW-5 menu is
    /// fixed (all five base clocks) even before a device is enumerated.
    pub fn base_speeds(&self) -> Vec<SpeedOption> {
        if self.is_xtw5_interface() {
            vec![
                SpeedOption::Mhz18,
                SpeedOption::Mhz9,
                SpeedOption::Mhz4_5,
                SpeedOption::Mhz2_25,
                SpeedOption::Mhz1_125,
            ]
        } else {
            self.device().speeds.clone()
        }
    }

    /// Device base speeds without the synthetic "Auto train" selector entry.
    pub fn base_speed_labels(&self) -> Vec<String> {
        self.base_speeds()
            .iter()
            .map(|s| i18n::tr(self.lang, s.key()).to_string())
            .collect()
    }

    pub fn channel_selector_label(&self, index: usize) -> String {
        let setting = match index {
            0 => SpiChannelSetting::Auto,
            1 => SpiChannelSetting::Fixed(0),
            _ => SpiChannelSetting::Fixed(1),
        };
        match setting {
            SpiChannelSetting::Auto => tr(self.lang, Key::ChannelAuto).to_string(),
            SpiChannelSetting::Fixed(0) => tr(self.lang, Key::ChannelCh0).to_string(),
            SpiChannelSetting::Fixed(_) => tr(self.lang, Key::ChannelCh1).to_string(),
        }
    }

    /// Speed selector entries: index 0 is "Auto train", followed by base speeds.
    pub fn speed_labels(&self) -> Vec<String> {
        let mut labels = vec![tr(self.lang, Key::AutoTrain).to_string()];
        labels.extend(self.base_speed_labels());
        labels
    }

    pub fn speed_selector_index(&self) -> usize {
        if self.speed_auto_train {
            0
        } else {
            self.speed_index + 1
        }
    }

    pub fn is_xtw5_interface(&self) -> bool {
        self.interface_index == TransportChoice::Xtw5.index()
    }

    pub fn active_hex(&self) -> &HexWorkspace {
        match self.tab {
            RegionTab::Spare => &self.spare_hex,
            RegionTab::Security => &self.security_hex,
            RegionTab::Main => &self.hex,
        }
    }

    pub fn active_hex_mut(&mut self) -> &mut HexWorkspace {
        match self.tab {
            RegionTab::Spare => &mut self.spare_hex,
            RegionTab::Security => &mut self.security_hex,
            RegionTab::Main => &mut self.hex,
        }
    }

    pub fn spare_available(&self) -> bool {
        self.spare_hex
            .buffers
            .iter()
            .any(|buffer| !buffer.bytes.is_empty())
    }

    fn spare_available_for(&self, side: HexSide) -> bool {
        !self.spare_hex.buffer(side).bytes.is_empty()
    }

    /// Legacy `has_spare_view`: dual layout checks either side, single layout
    /// checks the currently selected buffer.
    fn spare_tab_available(&self, view: HexSide) -> bool {
        if self.hex.dual {
            self.spare_available()
        } else {
            self.spare_available_for(view)
        }
    }

    pub fn view_toggle_enabled(&self) -> bool {
        !self.op.busy() && !self.connecting && self.buffer.layout.is_some()
    }

    pub fn security_register_count(&self) -> usize {
        self.selected_chip_info()
            .map(|chip| chip.security_registers.len())
            .unwrap_or(0)
    }

    pub fn security_erase_supported(&self) -> bool {
        self.selected_chip_info()
            .is_some_and(|chip| chip.security_erase_supported)
    }

    pub fn security_current(&self) -> Option<&SecurityRegView> {
        self.security_regs.get(self.security_index)
    }

    pub fn security_current_mut(&mut self) -> Option<&mut SecurityRegView> {
        self.security_regs.get_mut(self.security_index)
    }

    pub fn family_labels(&self) -> Vec<String> {
        FamilyFilter::ALL
            .iter()
            .map(|f| i18n::tr(self.lang, f.key()).to_string())
            .collect()
    }

    pub fn channel_label_current(&self) -> String {
        self.device()
            .channels
            .get(self.channel_index)
            .map(|c| i18n::tr(self.lang, c.key()).to_string())
            .unwrap_or_else(|| "—".into())
    }

    pub fn speed_label_current(&self) -> String {
        self.speed_labels()
            .get(self.speed_selector_index())
            .cloned()
            .unwrap_or_else(|| "—".into())
    }

    pub fn can_edit_interface(&self) -> bool {
        !self.op.busy() && !self.connecting
    }

    pub fn can_edit_profile(&self) -> bool {
        !self.op.busy() && !self.connecting
    }

    pub fn can_edit_vcc(&self) -> bool {
        if self.op.busy() || self.connecting || !self.is_xtw5_interface() {
            return false;
        }
        !self.connected
            || self
                .session
                .as_ref()
                .is_some_and(|s| s.vcc_override_supported())
    }

    /// Legacy `xtw_channel_allows_boost`: connected devices use the resolved
    /// channel, while offline selections use channel selector index 2
    /// (channel 1 / SPI2) as the blocked choice.
    pub fn xtw_channel_allows_boost(&self) -> bool {
        if self.connected && self.session.as_ref().is_some_and(|s| s.channel_capable) {
            self.session
                .as_ref()
                .is_some_and(|s| s.channel_allows_boost(self.channel_index))
        } else {
            self.channel_index != 2
        }
    }

    pub fn is_xtw_36mhz_read_combo(&self, speed_index: usize, read_boost_enabled: bool) -> bool {
        self.is_xtw5_interface()
            && read_boost_enabled
            && self.xtw_channel_allows_boost()
            && self.base_speeds().get(speed_index).copied() == Some(SpeedOption::Mhz18)
    }

    pub fn can_edit_read_boost(&self) -> bool {
        if self.op.busy() || self.connecting || self.speed_auto_train {
            return false;
        }
        if !self.is_xtw5_interface() || !self.xtw_channel_allows_boost() {
            return false;
        }
        !self.connected
            || self
                .session
                .as_ref()
                .is_some_and(|s| s.read_boost_supported(self.channel_index))
    }

    pub fn can_edit_write_boost(&self) -> bool {
        if self.op.busy() || self.connecting || self.speed_auto_train {
            return false;
        }
        if !self.is_xtw5_interface() || !self.xtw_channel_allows_boost() {
            return false;
        }
        !self.connected
            || self
                .session
                .as_ref()
                .is_some_and(|s| s.write_boost_supported(self.channel_index))
    }

    pub fn can_train_spi(&self) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        self.is_xtw5_interface()
    }

    pub fn can_edit_channel(&self) -> bool {
        if self.op.busy() || self.connecting || !self.is_xtw5_interface() {
            return false;
        }
        !self.connected || self.session.as_ref().is_some_and(|s| s.channel_capable)
    }

    pub fn can_edit_speed(&self) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        self.is_xtw5_interface()
    }

    // -- capability / safety policy ---------------------------------------

    pub fn write_base_deny(&self) -> Option<WriteDeny> {
        if self.uncertain {
            return Some(WriteDeny::Uncertain);
        }
        if !self.connected {
            return Some(WriteDeny::Offline);
        }
        if self.read_only.is_some() {
            return Some(WriteDeny::ReadOnlyDevice);
        }
        if self.selected_chip.is_none() {
            return Some(WriteDeny::NoChip);
        }
        if self.chip_mismatch() {
            return Some(WriteDeny::Mismatch);
        }
        if self
            .selected_chip_info()
            .is_some_and(|chip| !chip.supported || !chip.writable)
        {
            return Some(WriteDeny::Unsupported);
        }
        if self.buffer.layout.is_none() {
            return Some(WriteDeny::NoBuffer);
        }
        None
    }

    pub fn program_deny(&self) -> Option<WriteDeny> {
        self.write_base_deny()
    }

    pub fn erase_deny(&self) -> Option<WriteDeny> {
        self.write_base_deny()
    }

    pub fn read_deny(&self) -> Option<WriteDeny> {
        if !self.connected {
            return Some(WriteDeny::Offline);
        }
        if self.selected_chip.is_none() {
            return Some(WriteDeny::NoChip);
        }
        if self
            .selected_chip_info()
            .is_some_and(|chip| !chip.supported)
        {
            return Some(WriteDeny::Unsupported);
        }
        if self.buffer.layout.is_none() {
            return Some(WriteDeny::NoBuffer);
        }
        None
    }

    pub fn blank_deny(&self) -> Option<WriteDeny> {
        self.read_deny()
    }

    pub fn verify_deny(&self) -> Option<WriteDeny> {
        self.read_deny()
    }

    fn connected_chip_deny(&self) -> Option<WriteDeny> {
        if !self.connected {
            return Some(WriteDeny::Offline);
        }
        match self.selected_chip_info() {
            Some(chip) if chip.supported => None,
            Some(_) => Some(WriteDeny::Unsupported),
            None => Some(WriteDeny::NoChip),
        }
    }

    /// Legacy SFDP/bad-block actions only require a connected programmer and
    /// a selected supported chip; unsupported families surface the core
    /// protocol error instead of a UI-side allowlist.
    pub fn sfdp_deny(&self) -> Option<WriteDeny> {
        self.connected_chip_deny()
    }

    pub fn badblock_deny(&self) -> Option<WriteDeny> {
        self.connected_chip_deny()
    }

    pub fn write_policy(&self) -> WritePolicy {
        let deny = self.program_deny();
        WritePolicy {
            allowed: deny.is_none(),
            deny,
        }
    }

    pub fn tool_enabled(&self, tool: Tool) -> bool {
        let idle = !self.op.busy() && !self.connecting;
        match tool {
            Tool::Open => idle && self.buffer.layout.is_some(),
            Tool::Save => idle && self.buffer.layout.is_some(),
            Tool::Auto => idle && self.selected_chip_info().is_none_or(|chip| chip.supported),
            Tool::Read => idle && self.read_deny().is_none(),
            Tool::Blank => idle && self.blank_deny().is_none(),
            Tool::Verify => idle && self.verify_deny().is_none(),
            Tool::Program => idle && self.program_deny().is_none(),
            Tool::Erase => idle && self.erase_deny().is_none(),
            Tool::Stop => {
                self.op.busy() && self.op.kind != Some(OpKind::Firmware) && !self.op.stopping
            }
            Tool::Sfdp => idle && self.sfdp_deny().is_none(),
            Tool::BadBlock => idle && self.badblock_deny().is_none(),
            Tool::More => idle,
        }
    }

    fn active_can_edit_write(&self) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        match self.tab {
            RegionTab::Main => self.hex_has_data(HexSide::Write),
            RegionTab::Spare => !self.spare_hex.buffer(HexSide::Write).is_empty(),
            RegionTab::Security => self
                .security_current()
                .is_some_and(|reg| reg.data.is_some()),
        }
    }

    pub fn active_has_data(&self) -> bool {
        match self.tab {
            RegionTab::Main => {
                if self.hex.dual {
                    self.hex_has_data(HexSide::Write) || self.hex_has_data(HexSide::Read)
                } else {
                    self.hex_has_data(self.hex.active)
                }
            }
            RegionTab::Spare => {
                if self.spare_hex.dual {
                    self.spare_hex.buffers.iter().any(|b| !b.bytes.is_empty())
                } else {
                    !self
                        .spare_hex
                        .buffer(self.spare_hex.active)
                        .bytes
                        .is_empty()
                }
            }
            RegionTab::Security => self
                .security_current()
                .is_some_and(|reg| reg.data.is_some()),
        }
    }

    pub fn action_enabled(&self, action: Action) -> bool {
        let idle = !self.op.busy() && !self.connecting;
        match action {
            Action::Exit
            | Action::ToggleLang
            | Action::ToggleSyncScroll
            | Action::ToggleSingleView
            | Action::ToggleAlwaysOnTop
            | Action::CloseOverlay => true,
            Action::OpenFile => idle && self.buffer.layout.is_some(),
            Action::SaveBuffer => idle && self.hex_has_data(HexSide::Write),
            Action::SaveSelection => idle && self.buffer.layout.is_some(),
            Action::ExportBackup | Action::SaveBackupDir => self.has_backup && idle,
            Action::SaveReadBuffer => self.hex_has_data(HexSide::Read),
            Action::CloseBuffer => idle && self.hex_has_data(HexSide::Write),
            Action::Copy => self
                .active_hex()
                .selected_bytes(self.active_hex().active)
                .is_some(),
            Action::CopyLog => !self.logs.is_empty(),
            Action::CopyResults => !self.results.is_empty(),
            Action::CopyChipInfo => self.selected_chip.is_some(),
            Action::Paste | Action::InsertPaste | Action::FillDialog => {
                self.active_can_edit_write() && self.tab != RegionTab::Security
                    || (self.tab == RegionTab::Security
                        && idle
                        && self.security_current().is_some_and(|r| r.data.is_some()))
            }
            Action::FillFF => self.active_can_edit_write(),
            Action::SelectAll => self.active_has_data(),
            Action::JumpTo => true,
            Action::DefineBlock => idle && self.tab != RegionTab::Security,
            Action::FocusSearch => idle,
            Action::CopyReadToWrite => idle && self.buffer.layout.is_some(),
            Action::SwapBuffers => {
                idle && self.hex_has_data(HexSide::Write) && self.hex_has_data(HexSide::Read)
            }
            Action::ClearRead => idle && self.hex_has_data(HexSide::Read),
            Action::LoadDemo => idle,
            Action::ClearAll => {
                idle && (self.hex_has_data(HexSide::Write) || self.hex_has_data(HexSide::Read))
            }
            Action::AutoConnect => !self.op.busy() && !self.connecting,
            Action::Connect => !self.op.busy() && !self.connecting && !self.connected,
            Action::Disconnect => !self.op.busy() && !self.connecting && self.connected,
            Action::RefreshDevices => {
                !self.op.busy()
                    && !self.connecting
                    && self.interface_index != TransportChoice::Mock.index()
            }
            Action::DeviceDetails => !self.op.busy(),
            Action::DetectChip | Action::DetectNor | Action::DetectNand | Action::ProbeI2c => {
                idle && self.connected
            }
            Action::Read => self.tool_enabled(Tool::Read),
            Action::Blank => self.tool_enabled(Tool::Blank),
            Action::Verify => self.tool_enabled(Tool::Verify),
            Action::AutoProgram | Action::ToggleAutoPanel => {
                idle && self.selected_chip_info().is_none_or(|chip| chip.supported)
            }
            Action::StartAuto => {
                idle && self.connected && self.selected_chip.is_some() && self.auto_steps.any()
            }
            Action::Program => self.tool_enabled(Tool::Program),
            Action::RepeatWrite => idle,
            Action::Erase => self.tool_enabled(Tool::Erase),
            Action::Stop => {
                self.op.busy() && self.op.kind != Some(OpKind::Firmware) && !self.op.stopping
            }
            Action::Sfdp => self.tool_enabled(Tool::Sfdp),
            Action::BadBlock => self.tool_enabled(Tool::BadBlock),
            Action::PatternCheck => {
                idle && self.connected
                    && self.selected_chip_info().is_some_and(|chip| chip.supported)
            }
            Action::PreviewPlan => {
                idle && self.connected
                    && self.read_only.is_none()
                    && self
                        .selected_chip_info()
                        .is_some_and(|chip| chip.supported && chip.writable)
            }
            Action::Benchmark => idle && self.connected && self.selected_chip.is_some(),
            Action::MassCopy => {
                idle && self.connected
                    && self
                        .selected_chip_info()
                        .is_some_and(|chip| chip.supported && chip.writable)
                    && self.is_xtw5_interface()
                    && self
                        .session
                        .as_ref()
                        .is_some_and(|s| s.channel_capable && s.is_xtw5())
            }
            Action::ToggleCopyDirection => idle && self.is_xtw5_interface(),
            Action::Advanced | Action::More => idle,
            Action::ToggleErasePreserveOutside | Action::ToggleForceSlowVerify => true,
            Action::FirmwareUpgrade => idle && self.is_xtw5_interface(),
            Action::OpenChipDetails => self.selected_chip.is_some(),
        }
    }

    // -- status ------------------------------------------------------------

    /// Legacy connection summary line shown in the footer when connected.
    pub fn connection_summary(&self, lang: Lang) -> Option<String> {
        let session = self.session.as_ref()?;
        if session.simulated {
            Some(match lang {
                Lang::Zh => format!("Mock 模拟器已连接，板型 {}", session.profile_id),
                Lang::En => format!("Mock simulator connected, profile {}", session.profile_id),
            })
        } else if session.detail.trim().is_empty() {
            Some(session.model.clone())
        } else {
            let detail = crate::messages::connection_detail_text(lang, &session.detail);
            Some(match lang {
                Lang::Zh => format!("{}，{detail}", session.model),
                Lang::En => format!("{}, {detail}", session.model),
            })
        }
    }

    pub fn status_text(&self, lang: Lang) -> String {
        let base = if self.op.busy() {
            if self.op.stopping {
                tr(lang, Key::StatusStopping).to_string()
            } else {
                format!(
                    "{} {}%",
                    tr(
                        lang,
                        self.op
                            .kind
                            .map(|k| k.busy_key())
                            .unwrap_or(Key::StatusReady)
                    ),
                    (self.op.progress() * 100.0).round() as u32
                )
            }
        } else if self.connecting {
            tr(lang, Key::StatusConnecting).to_string()
        } else if self.uncertain {
            tr(lang, Key::StatusUncertain).to_string()
        } else if !self.connected {
            tr(lang, Key::StatusOffline).to_string()
        } else {
            tr(lang, Key::StatusReady).to_string()
        };
        let mut parts = vec![base];
        if self.connected {
            let dev = self.device();
            parts.push(dev.model.clone());
            if self.is_read_only() {
                parts.push(tr(lang, Key::ReadOnly).to_string());
            }
        }
        if let Some(chip) = self.selected_chip_info() {
            parts.push(chip.display_name());
        }
        parts.join(" | ")
    }

    // -- chips & filtering -------------------------------------------------

    pub(crate) fn upsert_chip(&mut self, row: &ChipRow) -> usize {
        let info = ChipInfo::from_row(row);
        if let Some(index) = self
            .chips
            .iter()
            .position(|c| c.engine_id == info.engine_id)
        {
            self.chips[index] = info;
            index
        } else {
            self.chips.push(info);
            self.chips.len() - 1
        }
    }

    /// Live chip search: typing updates the query and schedules a short
    /// debounced search; Find/Enter still flushes immediately and locates the
    /// result. Family changes filter immediately and combine with the query.
    pub fn set_search_query(&mut self, query: String) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        if self.search_query == query {
            return false;
        }
        self.search_query = query;
        self.search_open_pending = false;
        self.pending_search_due = Some(omniprog_platform::monotonic_now() + SEARCH_DEBOUNCE);
        true
    }

    pub(crate) fn flush_pending_search(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        let Some(due) = self.pending_search_due else {
            return false;
        };
        if omniprog_platform::monotonic_now() < due {
            return false;
        }
        self.pending_search_due = None;
        self.send_search();
        true
    }

    pub fn set_family_index(&mut self, index: usize) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        let index = index.min(FamilyFilter::ALL.len() - 1);
        if self.family_index == index {
            return false;
        }
        self.family_index = index;
        self.search_open_pending = false;
        self.pending_search_due = None;
        self.send_search();
        true
    }

    pub(crate) fn send_search(&mut self) {
        let family = FamilyFilter::ALL
            .get(self.family_index)
            .copied()
            .unwrap_or(FamilyFilter::All)
            .to_core();
        self.send(omniprog_engine::Command::SearchChips {
            query: self.search_query.clone(),
            family,
            limit: CHIP_PAGE_LIMIT,
        });
    }

    fn replace_chip_list(&mut self, rows: &[ChipRow]) {
        // Keep references held elsewhere (selected chip, detection results,
        // per-channel selections) valid even when they fall outside the page.
        // Mirror legacy `ensure_chip_in_list`: insert referenced rows that are
        // not part of the search page at the front so the visible list, header
        // count and selection stay consistent.
        let old_chips = std::mem::take(&mut self.chips);
        let mut chips: Vec<ChipInfo> = rows.iter().map(ChipInfo::from_row).collect();
        let referenced: Vec<usize> = self
            .selected_chip
            .into_iter()
            .chain(self.detected_chip)
            .chain(self.channel_ui.iter().filter_map(|c| c.selected_chip))
            .chain(
                self.detection
                    .iter()
                    .flat_map(|d| d.candidate_indices.iter().copied()),
            )
            .collect();
        for old_idx in &referenced {
            let Some(old) = old_chips.get(*old_idx) else {
                continue;
            };
            if let Some(pos) = chips.iter().position(|c| c.engine_id == old.engine_id) {
                chips[pos] = old.clone();
            } else {
                chips.insert(0, old.clone());
            }
        }
        let remap = |old_idx: usize| -> Option<usize> {
            let old = old_chips.get(old_idx)?;
            chips.iter().position(|c| c.engine_id == old.engine_id)
        };
        let new_selected = self.selected_chip.and_then(remap);
        let new_detected = self.detected_chip.and_then(remap);
        let new_channel_selected: Vec<Option<usize>> = self
            .channel_ui
            .iter()
            .map(|c| c.selected_chip.and_then(remap))
            .collect();
        let new_channel_detected: Vec<Option<usize>> = self
            .channel_ui
            .iter()
            .map(|c| c.detected_chip.and_then(remap))
            .collect();
        let new_channel_detection_candidates: Vec<Option<Vec<usize>>> = self
            .channel_ui
            .iter()
            .map(|c| {
                c.detection.as_ref().map(|d| {
                    d.candidate_indices
                        .iter()
                        .filter_map(|&i| remap(i))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let new_detection_candidates = self.detection.as_ref().map(|d| {
            d.candidate_indices
                .iter()
                .filter_map(|&i| remap(i))
                .collect::<Vec<_>>()
        });
        self.chips = chips;
        self.selected_chip = new_selected;
        self.detected_chip = new_detected;
        for ((cache, sel), (detected, detection_indices)) in
            self.channel_ui.iter_mut().zip(new_channel_selected).zip(
                new_channel_detected
                    .into_iter()
                    .zip(new_channel_detection_candidates),
            )
        {
            cache.selected_chip = sel;
            cache.detected_chip = detected;
            if let (Some(view), Some(indices)) = (cache.detection.as_mut(), detection_indices) {
                view.candidate_indices = indices;
            }
        }
        if let (Some(det), Some(indices)) = (self.detection.as_mut(), new_detection_candidates) {
            det.candidate_indices = indices;
        }
        let page_ids: Vec<usize> = rows.iter().map(|row| row.id).collect();
        self.candidates = self
            .chips
            .iter()
            .enumerate()
            .filter_map(|(idx, chip)| page_ids.contains(&chip.engine_id).then_some(idx))
            .collect();
        self.candidates_rev = self.candidates_rev.wrapping_add(1);
    }

    pub(crate) fn apply_search_results(&mut self, items: &[ChipRow], total: usize) {
        let sole_id = (items.len() == 1).then(|| items[0].id);
        self.replace_chip_list(items);
        self.chips_total = total;
        self.chips_loaded = true;
        if std::mem::take(&mut self.search_open_pending) {
            if let Some(id) = sole_id {
                let already_selected = self
                    .selected_chip
                    .and_then(|idx| self.chips.get(idx))
                    .is_some_and(|chip| chip.engine_id == id);
                if !already_selected {
                    self.send(omniprog_engine::Command::SelectChip { id });
                }
            } else if items.len() > 1 {
                self.chip_list_focus_pending = true;
            }
        }
    }

    pub fn candidate_labels(&self) -> Vec<String> {
        self.candidates
            .iter()
            .filter_map(|&i| self.chips.get(i))
            .map(|c| c.list_label_lang(self.lang))
            .collect()
    }

    pub fn find_candidates(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        self.pending_search_due = None;
        self.search_open_pending = true;
        self.send_search();
        true
    }

    // -- range -------------------------------------------------------------

    pub fn parse_offset(&self) -> Result<u64, RangeError> {
        parse_number(&self.offset_text).ok_or(RangeError::BadOffset)
    }

    pub fn parse_second(&self) -> Result<u64, RangeError> {
        let value = parse_number(&self.length_text).ok_or(RangeError::BadLength)?;
        if self.range_mode == RangeMode::OffsetLength && value == 0 {
            return Err(RangeError::ZeroLength);
        }
        Ok(value)
    }

    /// Legacy parity: a hex selection updates the visible range inputs
    /// (except while viewing security registers). Start/End stays exclusive.
    pub fn sync_range_from_selection(&mut self) -> bool {
        if self.tab == RegionTab::Security {
            return false;
        }
        let ws = self.active_hex();
        let side = ws.active;
        let Some((start, end)) = ws.selected_range(side) else {
            return false;
        };
        let len = end.saturating_sub(start) as u64;
        if len == 0 {
            return false;
        }
        let end = start as u64 + len;
        let (offset, second) = match self.range_mode {
            RangeMode::OffsetLength => (format!("0x{start:X}"), format!("0x{len:X}")),
            RangeMode::StartEnd => (format!("0x{start:X}"), format!("0x{end:X}")),
        };
        let (alt_offset, alt_second) = match self.range_mode {
            RangeMode::OffsetLength => (format!("0x{start:X}"), format!("0x{end:X}")),
            RangeMode::StartEnd => (format!("0x{start:X}"), format!("0x{len:X}")),
        };
        if offset == self.offset_text
            && second == self.length_text
            && alt_offset == self.alt_offset_text
            && alt_second == self.alt_length_text
        {
            return false;
        }
        self.offset_text = offset;
        self.length_text = second;
        self.alt_offset_text = alt_offset;
        self.alt_length_text = alt_second;
        self.range_rev = self.range_rev.wrapping_add(1);
        true
    }

    pub fn effective_range(&self) -> Result<(u64, u64), RangeError> {
        let offset = self.parse_offset()?;
        let second = self.parse_second()?;
        let length = match self.range_mode {
            RangeMode::OffsetLength => second,
            RangeMode::StartEnd => {
                if second <= offset {
                    return Err(RangeError::EndBeforeStart);
                }
                second - offset
            }
        };
        if length == 0 {
            return Err(RangeError::ZeroLength);
        }
        offset.checked_add(length).ok_or(RangeError::Overflow)?;
        Ok((offset, length))
    }

    pub(crate) fn effective_byte_range(&self) -> Result<ByteRange, RangeError> {
        let (offset, length) = self.effective_range()?;
        Ok(ByteRange::new(offset, length))
    }

    /// Legacy `parsed_range`: parse errors keep their legacy detail and
    /// chip-size violations carry the translated core validation text.
    pub(crate) fn legacy_checked_range(&self) -> Result<ByteRange, RangeUiError> {
        let range =
            parse_range_inputs_legacy(self.range_mode, &self.offset_text, &self.length_text)
                .map_err(RangeUiError::Parse)?;
        if let Some(chip) = self.selected_chip_info() {
            validate_range_legacy(range, chip.size_bytes, RangeWhat::Range)
                .map_err(RangeUiError::Limit)?;
        }
        Ok(range)
    }

    pub(crate) fn legacy_range_or_local_error(&mut self) -> Option<ByteRange> {
        match self.legacy_checked_range() {
            Ok(range) => Some(range),
            Err(err) => {
                self.ui_local_error(UiError::range(err));
                None
            }
        }
    }

    pub fn parse_load_offset(&self) -> Result<u64, RangeTextError> {
        parse_num_legacy(&self.offset_text)
    }

    /// Range inputs validated against the selected chip size (legacy
    /// `parsed_range`).
    pub fn checked_ui_range(&self) -> Result<ByteRange, RangeError> {
        let range = self.effective_byte_range()?;
        if range.len == 0
            || range.end().is_none_or(|end| {
                self.selected_chip_info()
                    .is_some_and(|chip| end > chip.size_bytes)
            })
        {
            return Err(RangeError::Overflow);
        }
        Ok(range)
    }

    /// Set both range pairs from a known offset/length (legacy
    /// `set_range_fields`).
    pub(crate) fn set_range_values(&mut self, offset: u64, length: u64) {
        let end = offset.saturating_add(length);
        match self.range_mode {
            RangeMode::OffsetLength => {
                self.offset_text = format!("0x{offset:X}");
                self.length_text = format!("0x{length:X}");
                self.alt_offset_text = format!("0x{offset:X}");
                self.alt_length_text = format!("0x{end:X}");
            }
            RangeMode::StartEnd => {
                self.offset_text = format!("0x{offset:X}");
                self.length_text = format!("0x{end:X}");
                self.alt_offset_text = format!("0x{offset:X}");
                self.alt_length_text = format!("0x{length:X}");
            }
        }
    }

    fn sync_alt_range_from_active(&mut self) {
        let Ok(range) =
            parse_range_inputs_legacy(self.range_mode, &self.offset_text, &self.length_text)
        else {
            return;
        };
        let end = range
            .end()
            .unwrap_or(range.offset.saturating_add(range.len));
        match self.range_mode {
            RangeMode::OffsetLength => {
                self.alt_offset_text = format!("0x{:X}", range.offset);
                self.alt_length_text = format!("0x{end:X}");
            }
            RangeMode::StartEnd => {
                self.alt_offset_text = format!("0x{:X}", range.offset);
                self.alt_length_text = format!("0x{:X}", range.len);
            }
        }
    }

    pub fn set_offset_text(&mut self, text: String) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        if self.offset_text == text {
            return false;
        }
        self.offset_text = text;
        self.sync_alt_range_from_active();
        true
    }

    pub fn set_length_text(&mut self, text: String) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        if self.length_text == text {
            return false;
        }
        self.length_text = text;
        self.sync_alt_range_from_active();
        true
    }

    pub fn toggle_range_mode(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        self.sync_alt_range_from_active();
        let old_offset = std::mem::replace(&mut self.offset_text, self.alt_offset_text.clone());
        let old_length = std::mem::replace(&mut self.length_text, self.alt_length_text.clone());
        self.alt_offset_text = old_offset;
        self.alt_length_text = old_length;
        self.range_mode = match self.range_mode {
            RangeMode::OffsetLength => RangeMode::StartEnd,
            RangeMode::StartEnd => RangeMode::OffsetLength,
        };
        self.range_rev = self.range_rev.wrapping_add(1);
        true
    }

    pub fn fill_all_range(&mut self) -> bool {
        let Some(chip) = self.selected_chip_info() else {
            return false;
        };
        let size = chip.size_bytes;
        self.set_range_values(0, size);
        self.range_rev = self.range_rev.wrapping_add(1);
        true
    }

    pub fn jump_to_offset(&mut self) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        let start_text = match self.range_mode {
            RangeMode::OffsetLength | RangeMode::StartEnd => &self.offset_text,
        };
        let offset = match parse_num_legacy(start_text) {
            Ok(v) => v,
            Err(_) => {
                let kind = match self.range_mode {
                    RangeMode::OffsetLength => JumpUiError::OffsetInvalid,
                    RangeMode::StartEnd => JumpUiError::StartInvalid,
                };
                self.ui_local_error(UiError::jump(kind));
                return true;
            }
        };
        if !self.active_has_data() {
            return true;
        }
        let side = self.active_hex().active;
        let len = self.active_hex().view_len();
        if len == 0 {
            return true;
        }
        let target = (offset as usize).min(len - 1);
        self.active_hex_mut().jump_to_top(side, target);
        true
    }

    // -- dialogs, security registers and per-channel UI cache --------------

    /// Legacy toolbar direction label: `SPI1→SPI2 ⇄` / `SPI2→SPI1 ⇄`.
    pub fn copy_direction_label(&self) -> String {
        if self.xtw_copy_direction.min(1) == 1 {
            "SPI2→SPI1 ⇄".into()
        } else {
            "SPI1→SPI2 ⇄".into()
        }
    }

    pub(crate) fn ui_error(&mut self, key: Key) {
        self.error_notice = Some(ErrorNotice::Key(key));
        self.dismissed_notice = None;
        self.push_log(Severity::Warn, LogMsg::Ui { key });
        self.push_result(Severity::Warn, ResultMsg::Ui { key });
    }

    /// Legacy `local_error`: logs `"Title: detail"`, and mirrors it into the
    /// result/details pane so the user sees the same feedback there.
    pub(crate) fn ui_local_error(&mut self, err: UiError) {
        self.error_notice = Some(ErrorNotice::Ui(err.clone()));
        self.dismissed_notice = None;
        self.push_log(Severity::Warn, LogMsg::LocalError(err.clone()));
        self.push_result(Severity::Warn, ResultMsg::LocalError(err));
    }

    fn target_region_len(&self, target: FillTarget) -> Option<u64> {
        if let Some(index) = target.security {
            return self
                .security_regs
                .get(index)
                .and_then(|r| r.data.as_ref())
                .map(|data| data.len() as u64);
        }
        let layout = self.buffer.layout?;
        Some(match target.plane {
            omniprog_engine::BufferPlane::Main => layout.main_size,
            omniprog_engine::BufferPlane::Spare => layout.spare_size,
        })
    }

    fn hex_edit_target(&self) -> Option<HexEditTarget> {
        if self.op.busy() || self.connecting {
            return None;
        }
        if self.tab == RegionTab::Security {
            return self
                .security_current()
                .is_some_and(|r| r.data.is_some())
                .then_some(HexEditTarget::Security(self.security_index));
        }
        if self.active_hex().active != HexSide::Write {
            return None;
        }
        match self.tab {
            RegionTab::Main => Some(HexEditTarget::Main),
            RegionTab::Spare if self.spare_available() => Some(HexEditTarget::Spare),
            RegionTab::Spare => None,
            RegionTab::Security => None,
        }
    }

    /// Legacy `hex_require_editable`: reports the same per-target diagnostics.
    fn require_hex_editable(&mut self, action: HexEditAction) -> Option<HexEditTarget> {
        if let Some(target) = self.hex_edit_target() {
            return Some(target);
        }
        let detail = if self.op.busy() || self.connecting {
            BufferEditError::BusyBufferEdit
        } else if self.tab == RegionTab::Security {
            if self
                .security_current()
                .and_then(|r| r.data.as_ref())
                .is_some()
            {
                BufferEditError::SecurityNotEditable
            } else {
                BufferEditError::SecurityNotReadEditable
            }
        } else if self.active_hex().active != HexSide::Write {
            BufferEditError::ReadOnlyBuffer
        } else {
            BufferEditError::BufferNotEditable
        };
        self.ui_local_error(UiError::edit(action, detail));
        None
    }

    pub fn open_fill_dialog(&mut self) -> bool {
        // Legacy `hex_require_editable("填充")` diagnostics.
        let target = match self.require_hex_editable(HexEditAction::Fill) {
            Some(HexEditTarget::Security(index)) => FillTarget::security(index),
            Some(HexEditTarget::Main) => FillTarget::MAIN,
            Some(HexEditTarget::Spare) => FillTarget::SPARE,
            None => return true,
        };
        let region_len = match target.security {
            Some(index) => match self.security_regs.get(index).and_then(|r| r.data.as_ref()) {
                Some(data) => data.len() as u64,
                None => {
                    self.ui_local_error(UiError::fill(BufferEditError::SecurityNotRead));
                    return true;
                }
            },
            None => {
                let Some(layout) = self.buffer.layout else {
                    self.ui_local_error(UiError::fill(BufferEditError::BufferUnavailable));
                    return true;
                };
                match target.plane {
                    omniprog_engine::BufferPlane::Main => layout.main_size,
                    omniprog_engine::BufferPlane::Spare => layout.spare_size,
                }
            }
        };
        let range = if let Some(range) = self.selected_byte_range() {
            // Legacy takes an existing selection as-is; range bounds are
            // re-validated when the dialog is confirmed.
            range
        } else {
            let (first, second) = (&self.offset_text, &self.length_text);
            let parsed: Result<ByteRange, UiError> =
                match parse_range_inputs_legacy(self.range_mode, first, second) {
                    Ok(range) => {
                        if target.security.is_none() {
                            if let Some(chip) = self.selected_chip_info()
                                && let Err(err) =
                                    validate_range_legacy(range, chip.size_bytes, RangeWhat::Range)
                            {
                                Err(UiError::fill(BufferEditError::CurrentRangeLimit(err)))
                            } else {
                                Ok(range)
                            }
                        } else {
                            Ok(range)
                        }
                    }
                    Err(err) => Err(UiError::fill(BufferEditError::CurrentRangeInvalid(err))),
                };
            match parsed {
                Ok(range) => {
                    if let Err(err) = validate_range_legacy(range, region_len, RangeWhat::FillRange)
                    {
                        self.ui_local_error(UiError::fill(BufferEditError::RangeLimit(err)));
                        return true;
                    }
                    range
                }
                Err(err) => {
                    self.ui_local_error(err);
                    return true;
                }
            }
        };
        if range.len == 0 {
            self.ui_local_error(UiError::fill(BufferEditError::RangeEmpty));
            return true;
        }
        let end = range.end().unwrap_or(range.offset);
        self.overlay_scroll = 0;
        self.overlay = Overlay::Fill(FillDialogState {
            target,
            mode: self.range_mode,
            fill_mode: FillMode::Byte,
            offset_text: format!("0x{:X}", range.offset),
            length_text: format!("0x{:X}", range.len),
            start_text: format!("0x{:X}", range.offset),
            end_text: format!("0x{:X}", end),
            value_text: "FF".into(),
            word_text: "FFFF".into(),
        });
        true
    }

    fn selected_byte_range(&self) -> Option<ByteRange> {
        let ws = self.active_hex();
        let side = ws.active;
        let (start, end) = ws.selected_range(side)?;
        (end > start).then(|| ByteRange::new(start as u64, (end - start) as u64))
    }

    fn sync_fill_state(state: &mut FillDialogState, mode: RangeMode) {
        match mode {
            RangeMode::OffsetLength => {
                if let (Ok(offset), Ok(length)) = (
                    parse_num_legacy(&state.offset_text),
                    parse_num_legacy(&state.length_text),
                ) && let Some(end) = offset.checked_add(length)
                {
                    state.start_text = format!("0x{offset:X}");
                    state.end_text = format!("0x{end:X}");
                }
            }
            RangeMode::StartEnd => {
                if let (Ok(start), Ok(end)) = (
                    parse_num_legacy(&state.start_text),
                    parse_num_legacy(&state.end_text),
                ) && end >= start
                {
                    state.offset_text = format!("0x{start:X}");
                    state.length_text = format!("0x{:X}", end - start);
                }
            }
        }
    }

    pub fn fill_dialog_set_field(&mut self, field: FillField, text: String) -> bool {
        let Overlay::Fill(state) = &mut self.overlay else {
            return false;
        };
        match field {
            FillField::Offset => {
                state.offset_text = text;
                Self::sync_fill_state(state, RangeMode::OffsetLength);
            }
            FillField::Length => {
                state.length_text = text;
                Self::sync_fill_state(state, RangeMode::OffsetLength);
            }
            FillField::Start => {
                state.start_text = text;
                Self::sync_fill_state(state, RangeMode::StartEnd);
            }
            FillField::End => {
                state.end_text = text;
                Self::sync_fill_state(state, RangeMode::StartEnd);
            }
            FillField::Value => match state.fill_mode {
                FillMode::Byte => state.value_text = text,
                FillMode::Word => state.word_text = text,
                FillMode::Random => {}
            },
        }
        true
    }

    pub fn fill_dialog_toggle_fill_mode(&mut self) -> bool {
        let Overlay::Fill(state) = &mut self.overlay else {
            return false;
        };
        state.fill_mode = state.fill_mode.next();
        true
    }

    pub fn fill_dialog_toggle_mode(&mut self) -> bool {
        let Overlay::Fill(state) = &mut self.overlay else {
            return false;
        };
        let current = state.mode;
        Self::sync_fill_state(state, current);
        state.mode = match current {
            RangeMode::OffsetLength => RangeMode::StartEnd,
            RangeMode::StartEnd => RangeMode::OffsetLength,
        };
        true
    }

    pub fn fill_dialog_target(&self) -> Option<(FillTarget, ByteRange, FillPattern)> {
        let Overlay::Fill(state) = &self.overlay else {
            return None;
        };
        let (first, second) = match state.mode {
            RangeMode::OffsetLength => (&state.offset_text, &state.length_text),
            RangeMode::StartEnd => (&state.start_text, &state.end_text),
        };
        let range = parse_range_inputs_legacy(state.mode, first, second).ok()?;
        let limit = self.target_region_len(state.target)?;
        validate_range_legacy(range, limit, RangeWhat::FillRange).ok()?;
        let pattern = match state.fill_mode {
            FillMode::Byte => FillPattern::Byte(parse_fill_byte(&state.value_text).ok()?),
            FillMode::Word => FillPattern::Word(parse_fill_word(&state.word_text).ok()?),
            FillMode::Random => FillPattern::Random,
        };
        let range = effective_fill_range(range, pattern, limit)?;
        Some((state.target, range, pattern))
    }

    pub fn fill_dialog_apply(&mut self) -> bool {
        if !matches!(self.overlay, Overlay::Fill(_)) {
            return false;
        }
        let Some((target, range, pattern)) = self.fill_dialog_target() else {
            self.overlay = Overlay::None;
            self.ui_local_error(UiError::fill(BufferEditError::InvalidInput));
            return true;
        };
        let same_view = match target.security {
            Some(index) => self.tab == RegionTab::Security && self.security_index == index,
            None => matches!(
                (self.tab, target.plane),
                (RegionTab::Main, omniprog_engine::BufferPlane::Main)
                    | (RegionTab::Spare, omniprog_engine::BufferPlane::Spare)
            ),
        };
        self.overlay = Overlay::None;
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0);
        match target.security {
            Some(index) => {
                self.edit_security_fill_pattern(index, range, pattern, seed);
            }
            None => {
                self.send(omniprog_engine::Command::FillBuffer {
                    plane: target.plane,
                    range,
                    pattern,
                    seed,
                });
            }
        }
        if same_view {
            let start = range.offset as usize;
            let end = (range.offset + range.len).saturating_sub(1) as usize;
            let side = HexSide::Write;
            {
                let ws = self.active_hex_mut();
                if ws.jump_to(side, start) {
                    let len = ws.buffer(side).len();
                    let max = len.saturating_sub(1);
                    let start = start.min(max);
                    let end = end.min(max).max(start);
                    ws.clear_all_pending();
                    ws.set_shared_selection(start, end, crate::hex::Nibble::High);
                }
            }
            self.sync_range_from_selection();
        }
        true
    }

    pub fn open_pattern_dialog(&mut self) -> bool {
        // Legacy silently ignores the request unless idle, connected and with
        // a chip selected (the buttons are disabled in those states).
        if self.op.busy() || self.connecting || !self.connected || self.selected_chip.is_none() {
            return true;
        }
        let (first, second) = (&self.offset_text, &self.length_text);
        let range = match parse_range_inputs_legacy(self.range_mode, first, second) {
            Ok(range) => {
                if let Some(chip) = self.selected_chip_info()
                    && let Err(err) =
                        validate_range_legacy(range, chip.size_bytes, RangeWhat::Range)
                {
                    self.ui_local_error(UiError::pattern(PatternUiError::RangeLimit(err)));
                    return true;
                }
                range
            }
            Err(err) => {
                self.ui_local_error(UiError::pattern(PatternUiError::RangeInvalid(err)));
                return true;
            }
        };
        if range.len == 0 {
            self.ui_local_error(UiError::pattern(PatternUiError::RangeEmpty));
            return true;
        }
        self.overlay_scroll = 0;
        self.overlay = Overlay::Pattern(PatternDialogState {
            range,
            dword: false,
            value_text: "FF".into(),
        });
        true
    }

    pub fn pattern_dialog_set_dword(&mut self, dword: bool) -> bool {
        let Overlay::Pattern(state) = &mut self.overlay else {
            return false;
        };
        if state.dword == dword {
            return false;
        }
        state.dword = dword;
        true
    }

    pub fn pattern_dialog_set_value(&mut self, text: String) -> bool {
        let Overlay::Pattern(state) = &mut self.overlay else {
            return false;
        };
        if state.value_text == text {
            return false;
        }
        state.value_text = text;
        true
    }

    pub fn pattern_dialog_target(&self) -> Option<(ByteRange, MemoryPattern)> {
        let Overlay::Pattern(state) = &self.overlay else {
            return None;
        };
        if state.range.len == 0 {
            return None;
        }
        let pattern = parse_pattern_value(state.dword, &state.value_text).ok()?;
        if !pattern.accepts_len(state.range.len) {
            return None;
        }
        Some((state.range, pattern))
    }

    pub fn pattern_dialog_apply(&mut self) -> bool {
        if !matches!(self.overlay, Overlay::Pattern(_)) {
            return false;
        }
        let Some((range, pattern)) = self.pattern_dialog_target() else {
            self.overlay = Overlay::None;
            self.ui_local_error(UiError::pattern(PatternUiError::InvalidInput));
            return true;
        };
        self.overlay = Overlay::None;
        self.jump_target = None;
        let mut op = OperationState::idle();
        op.kind = Some(OpKind::PatternCheck);
        op.range = (range.offset, range.len);
        self.op = op;
        self.footer_text = FooterText::Busy(FooterBusy::Pattern);
        self.active_pattern = Some((range, pattern));
        self.send(omniprog_engine::Command::PatternCheck(
            omniprog_engine::PatternCheckRequest { range, pattern },
        ));
        true
    }

    pub fn can_fast_verify(&self) -> bool {
        self.selected_chip_info()
            .is_some_and(|chip| chip.family == ChipFamily::SpiNor)
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.fast_verify_supported())
    }

    /// Fast verification is used only when supported and not explicitly
    /// disabled by the force-full-verify option.
    pub fn fast_verify_enabled(&self) -> bool {
        !self.options.force_slow_verify && self.can_fast_verify()
    }

    fn make_plan_view(&self, action: ConfirmActionKind, range: ByteRange) -> PlanView {
        match action {
            ConfirmActionKind::Write => PlanView {
                action,
                range,
                preserve_outside: true,
                verify: self.options.verify_after_write,
                differential: self.options.differential_write,
                skip_blank: self.options.skip_blank,
                fast_verify: self.options.verify_after_write && self.fast_verify_enabled(),
                plan: None,
                diff: None,
            },
            ConfirmActionKind::Erase => PlanView {
                action,
                range,
                preserve_outside: self.options.erase_preserve_outside,
                verify: false,
                differential: false,
                skip_blank: false,
                fast_verify: false,
                plan: None,
                diff: None,
            },
        }
    }

    pub fn request_confirm(&mut self, action: ConfirmActionKind) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        let deny = match action {
            ConfirmActionKind::Write => self.program_deny(),
            ConfirmActionKind::Erase => self.erase_deny(),
        };
        if let Some(deny) = deny {
            self.log_deny(deny);
            return true;
        }
        let Some(range) = self.legacy_range_or_local_error() else {
            return true;
        };
        if action == ConfirmActionKind::Write {
            self.focus_write_view();
        }
        let view = self.make_plan_view(action, range);
        let request = view.request();
        self.pending_preview = Some(PreviewIntent {
            view,
            open_confirm: true,
        });
        self.send(omniprog_engine::Command::PreviewPlan { request });
        true
    }

    pub fn preview_plan(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if !self.connected {
            self.log_deny(WriteDeny::Offline);
            return true;
        }
        let Some(chip) = self.selected_chip_info() else {
            self.push_log(Severity::Warn, LogMsg::NeedChip);
            return true;
        };
        if self.read_only.is_some() {
            self.log_deny(WriteDeny::ReadOnlyDevice);
            return true;
        }
        if !chip.supported || !chip.writable {
            self.log_deny(WriteDeny::Unsupported);
            return true;
        }
        let Some(range) = self.legacy_range_or_local_error() else {
            return true;
        };
        let view = self.make_plan_view(ConfirmActionKind::Write, range);
        let request = view.request();
        self.pending_preview = Some(PreviewIntent {
            view,
            open_confirm: false,
        });
        self.send(omniprog_engine::Command::PreviewPlan { request });
        true
    }

    pub fn confirm_accept(&mut self) -> bool {
        let Overlay::Confirm(view) = self.overlay.clone() else {
            return false;
        };
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        let deny = match view.action {
            ConfirmActionKind::Write => self.program_deny(),
            ConfirmActionKind::Erase => self.erase_deny(),
        };
        if let Some(deny) = deny {
            self.overlay = Overlay::None;
            self.log_deny(deny);
            return true;
        }
        self.overlay = Overlay::None;
        self.confirm_details = false;
        self.jump_target = None;
        if view.action == ConfirmActionKind::Write {
            self.last_write = Some(LastWriteIntent {
                range: view.range,
                differential: view.differential,
                skip_blank: view.skip_blank,
                verify: view.verify,
            });
        }
        let kind = match view.action {
            ConfirmActionKind::Write => OpKind::Program,
            ConfirmActionKind::Erase => OpKind::Erase,
        };
        let mut op = OperationState::idle();
        op.kind = Some(kind);
        op.range = (view.range.offset, view.range.len);
        self.op = op;
        self.footer_text = FooterText::Busy(match kind {
            OpKind::Program => FooterBusy::Write {
                differential: view.differential,
                skip_blank: view.skip_blank,
            },
            _ => FooterBusy::Erase,
        });
        self.pending_confirm = Some(PendingConfirm {
            preview: view.clone(),
        });
        self.pending_prepare = true;
        self.pending_prepare_kind = Some(kind);
        let request = view.request();
        self.send(omniprog_engine::Command::Prepare { request });
        true
    }

    pub fn confirm_cancel(&mut self) -> bool {
        if !matches!(self.overlay, Overlay::Confirm(_)) {
            return false;
        }
        self.overlay = Overlay::None;
        self.confirm_details = false;
        self.pending_confirm = None;
        self.push_log(
            Severity::Info,
            LogMsg::Ui {
                key: Key::UiConfirmCancelled,
            },
        );
        true
    }

    pub fn read_boost_risk_accept(&mut self) -> bool {
        let Overlay::ReadBoostRisk(action) = self.overlay.clone() else {
            return false;
        };
        self.overlay = Overlay::None;
        match action {
            ReadBoostRiskAction::EnableReadBoost => {
                let read_supported = !self.connected
                    || self
                        .session
                        .as_ref()
                        .is_some_and(|s| s.read_boost_supported(self.channel_index));
                if self.is_xtw5_interface()
                    && !self.op.busy()
                    && self.xtw_channel_allows_boost()
                    && read_supported
                {
                    self.apply_read_boost_now(true);
                    self.push_log(
                        Severity::Info,
                        LogMsg::Ui {
                            key: Key::UiReadBoostAccepted,
                        },
                    );
                } else {
                    self.push_log(
                        Severity::Info,
                        LogMsg::Ui {
                            key: Key::UiReadBoostStale,
                        },
                    );
                }
            }
            ReadBoostRiskAction::SelectSpeed(option) => {
                if self.is_xtw5_interface()
                    && let Some(index) = self.base_speeds().iter().position(|s| *s == option)
                {
                    self.apply_speed_index(index);
                    self.push_log(
                        Severity::Info,
                        LogMsg::Ui {
                            key: Key::UiReadBoostAccepted,
                        },
                    );
                }
            }
        }
        true
    }

    pub fn read_boost_risk_cancel(&mut self) -> bool {
        let Overlay::ReadBoostRisk(action) = self.overlay.clone() else {
            return false;
        };
        self.overlay = Overlay::None;
        let key = match action {
            ReadBoostRiskAction::EnableReadBoost => Key::UiReadBoostCancelled,
            ReadBoostRiskAction::SelectSpeed(_) => Key::UiSpeedRiskCancelled,
        };
        self.push_log(Severity::Info, LogMsg::Ui { key });
        true
    }

    pub fn firmware_confirm_accept(&mut self) -> bool {
        let Overlay::FirmwareConfirm(path) = self.overlay.clone() else {
            return false;
        };
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if !self.is_xtw5_interface()
            || self
                .session
                .as_ref()
                .is_some_and(|session| session.simulated || !session.is_xtw5())
        {
            self.overlay = Overlay::None;
            self.ui_error(Key::UiFirmwareNeedsXtw5);
            return true;
        }
        self.overlay = Overlay::None;
        let mut op = OperationState::idle();
        op.kind = Some(OpKind::Firmware);
        op.phases = 3;
        op.phase_total = 3;
        op.phase_current = 1;
        self.op = op;
        self.footer_text = FooterText::Busy(FooterBusy::Firmware);
        let path_text = path.display().to_string();
        self.push_log(Severity::Info, LogMsg::FirmwareStarted { path: path_text });
        if self.connected && self.session.is_some() {
            self.send(omniprog_engine::Command::FlashFirmware { path });
        } else {
            let profile_id = self.profile_id_current().to_string();
            self.send(omniprog_engine::Command::FlashFirmwareBoot { path, profile_id });
        }
        true
    }

    pub fn firmware_confirm_cancel(&mut self) -> bool {
        if !matches!(self.overlay, Overlay::FirmwareConfirm(_)) {
            return false;
        }
        self.overlay = Overlay::None;
        self.push_log(
            Severity::Info,
            LogMsg::Ui {
                key: Key::UiFirmwareCancelled,
            },
        );
        true
    }

    pub fn fill_dialog_cancel(&mut self) -> bool {
        if !matches!(self.overlay, Overlay::Fill(_)) {
            return false;
        }
        self.overlay = Overlay::None;
        self.push_log(
            Severity::Info,
            LogMsg::Ui {
                key: Key::UiFillCancelled,
            },
        );
        true
    }

    pub fn pattern_dialog_cancel(&mut self) -> bool {
        if !matches!(self.overlay, Overlay::Pattern(_)) {
            return false;
        }
        self.overlay = Overlay::None;
        self.push_log(
            Severity::Info,
            LogMsg::Ui {
                key: Key::UiPatternCancelled,
            },
        );
        true
    }

    pub fn close_overlay(&mut self) -> bool {
        if !self.overlay.is_open() {
            return false;
        }
        self.overlay_scroll = 0;
        self.confirm_details = false;
        match &self.overlay {
            Overlay::Confirm(_) => self.confirm_cancel(),
            Overlay::ReadBoostRisk(_) => self.read_boost_risk_cancel(),
            Overlay::FirmwareConfirm(_) => self.firmware_confirm_cancel(),
            Overlay::Fill(_) => self.fill_dialog_cancel(),
            Overlay::Pattern(_) => self.pattern_dialog_cancel(),
            Overlay::None => false,
            _ => {
                self.overlay = Overlay::None;
                true
            }
        }
    }

    pub fn detection_candidate_labels(&self) -> Vec<String> {
        self.detection
            .as_ref()
            .map(|view| {
                view.candidate_indices
                    .iter()
                    .filter_map(|idx| self.chips.get(*idx))
                    .map(|chip| chip.list_label_lang(self.lang))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn select_detection_candidate(&mut self, index: usize) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        let Some(&chip_index) = self
            .detection
            .as_ref()
            .and_then(|view| view.candidate_indices.get(index))
        else {
            return false;
        };
        let id = self.chips[chip_index].engine_id;
        self.send(omniprog_engine::Command::SelectChip { id });
        true
    }

    pub fn cancel_pending_nibble(&mut self) {
        self.active_hex_mut().cancel_pending_nibble();
    }

    pub fn active_len(&self) -> usize {
        let ws = self.active_hex();
        ws.buffer(ws.active).len()
    }

    pub fn toggle_always_on_top(&mut self) -> bool {
        self.always_on_top = !self.always_on_top;
        true
    }

    pub fn toggle_auto_panel(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        self.auto_panel_open = !self.auto_panel_open;
        true
    }

    pub fn toggle_auto_step(&mut self, step: AutoStepChoice, enabled: bool) -> bool {
        if self.op.busy() || self.connecting {
            return true;
        }
        let target = match step {
            AutoStepChoice::IdCheck => &mut self.auto_steps.id_check,
            AutoStepChoice::Erase => &mut self.auto_steps.erase,
            AutoStepChoice::Blank => &mut self.auto_steps.blank,
            AutoStepChoice::Write => &mut self.auto_steps.write,
            AutoStepChoice::Verify => &mut self.auto_steps.verify,
        };
        if *target == enabled {
            return false;
        }
        *target = enabled;
        true
    }

    /// Repeat the last accepted write intent through the normal plan preview
    /// and confirmation flow. Never bypasses chip/range/voltage validation.
    pub fn repeat_write(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        let Some(last) = self.last_write.clone() else {
            self.push_log(
                Severity::Warn,
                LogMsg::Ui {
                    key: Key::UiNoRepeatWrite,
                },
            );
            return true;
        };
        self.options.differential_write = last.differential;
        self.options.skip_blank = last.skip_blank;
        self.options.verify_after_write = last.verify;
        self.set_range_values(last.range.offset, last.range.len);
        self.range_rev = self.range_rev.wrapping_add(1);
        self.request_confirm(ConfirmActionKind::Write)
    }

    pub fn start_auto(&mut self) -> bool {
        // Legacy `run_auto` returns silently when busy, offline, or no chip
        // is selected.
        if self.op.busy() || self.connecting {
            return true;
        }
        if !self.connected || self.selected_chip.is_none() {
            return true;
        }
        if (self.auto_steps.erase || self.auto_steps.write)
            && !self.selected_chip_info().is_some_and(|chip| chip.writable)
        {
            self.ui_local_error(UiError::auto(AutoUiError::Readonly));
            return true;
        }
        if !self.auto_steps.any() {
            self.ui_local_error(UiError::auto(AutoUiError::NeedStep));
            return true;
        }
        if self.auto_steps.write && self.buffer.layout.is_none() {
            self.ui_local_error(UiError::auto(AutoUiError::NoBuffer));
            return true;
        }
        let Some(range) = self.legacy_range_or_local_error() else {
            return true;
        };
        let steps = self.auto_steps;
        let Some(first) = next_auto_stage(&steps, None) else {
            return true;
        };
        if steps.write {
            self.last_write = Some(LastWriteIntent {
                range,
                differential: self.options.differential_write,
                skip_blank: self.options.skip_blank,
                verify: steps.verify,
            });
        }
        self.auto_flow = Some(AutoFlow {
            steps,
            stage: first,
            range,
            verify: steps.verify,
            differential: self.options.differential_write,
            skip_blank: self.options.skip_blank,
            waiting_prepare: false,
        });
        let simulated = self.session.as_ref().is_some_and(|s| s.simulated);
        let range_text = format!(
            "0x{:X} - 0x{:X}",
            range.offset,
            range.end().unwrap_or(range.offset)
        );
        self.push_log(
            Severity::Info,
            LogMsg::AutoStarted {
                steps,
                range: range_text,
                simulated,
            },
        );
        if steps.write {
            let differential = self.options.differential_write;
            let skip_blank = self.options.skip_blank;
            let warning = match (differential, skip_blank, steps.erase) {
                (true, true, _) => Some(Key::AutoWriteSkipDiff),
                (true, false, true) => Some(Key::AutoWriteDiffErase),
                (true, false, false) => Some(Key::AutoWriteDiff),
                (false, true, _) => Some(Key::AutoWriteSkip),
                _ => None,
            };
            if let Some(key) = warning {
                self.push_log(Severity::Info, LogMsg::Ui { key });
            }
        }
        self.dispatch_auto_stage();
        true
    }

    pub fn finish_auto_flow(&mut self, bytes: u64, simulated: bool) {
        self.auto_flow = None;
        self.pending_prepare = false;
        self.jump_target = None;
        self.push_log(Severity::Info, LogMsg::AutoDone { bytes, simulated });
    }

    pub fn abort_auto_flow(&mut self) {
        if self.auto_flow.take().is_some() {
            self.pending_prepare = false;
            self.op = OperationState::idle();
            self.push_log(
                Severity::Warn,
                LogMsg::Ui {
                    key: Key::UiAutoAborted,
                },
            );
        }
    }

    // -- security registers ------------------------------------------------

    pub(crate) fn init_security_registers(&mut self) {
        let specs: Vec<SecurityRegisterSpec> = self
            .selected_chip_info()
            .map(|chip| chip.security_registers.clone())
            .unwrap_or_default();
        self.security_regs = specs
            .iter()
            .enumerate()
            .map(|(index, spec)| SecurityRegView::from_spec(index, spec))
            .collect();
        self.security_index = 0;
        self.sync_security_hex();
    }

    pub fn sync_security_hex(&mut self) {
        let data = self.security_current().and_then(|r| r.data.clone());
        let modified = self.security_current().is_some_and(|r| r.modified);
        let number = self.security_current().map(|r| r.number).unwrap_or(0);
        let mut write = HexBuffer::empty(false);
        write.bytes = data.unwrap_or_default();
        write.file_name = Some(format!("security-register-{number}.bin"));
        write.dirty = modified;
        let read = HexBuffer {
            read_only: true,
            ..HexBuffer::empty(true)
        };
        self.security_hex.buffers = [write, read];
        self.security_hex.active = HexSide::Write;
        self.security_hex.dragging = false;
        self.security_hex.drag_side = None;
    }

    pub fn select_security_register(&mut self, index: usize) -> bool {
        if index >= self.security_regs.len() {
            return false;
        }
        // Legacy `select_hex_tab(Security(index))`: clearing works for every
        // tab, including re-clicking the active one, and resets the HEX scroll
        // to the top. Selecting an unloaded register starts a read when idle.
        for ws in [&mut self.hex, &mut self.spare_hex, &mut self.security_hex] {
            ws.selection = [None, None];
            ws.cursor = [None, None];
            ws.clear_all_pending();
            ws.scroll_rows = [0, 0];
            ws.end_drag();
        }
        self.tab = RegionTab::Security;
        self.security_index = index;
        self.sync_security_hex();
        if self.security_current().is_some_and(|r| r.data.is_none())
            && self.connected
            && !self.op.busy()
            && !self.connecting
            && self.selected_chip.is_some()
        {
            self.request_security_read();
        }
        true
    }

    pub fn request_security_read(&mut self) -> bool {
        // Legacy `request_security_register`: busy/offline/invalid selections
        // return silently (the action button is already disabled).
        if self.op.busy() || self.connecting || !self.connected || self.selected_chip.is_none() {
            return false;
        }
        let index = self.security_index;
        if index >= self.security_regs.len() {
            return false;
        }
        if let Some(reg) = self.security_regs.get_mut(index) {
            reg.loading = true;
        }
        let number = self.security_regs[index].number;
        let mut op = OperationState::idle();
        op.kind = Some(OpKind::SecurityRead);
        self.op = op;
        self.footer_text = FooterText::Busy(FooterBusy::Security {
            action: SecurityActionKind::Read,
            number,
        });
        self.send(omniprog_engine::Command::ReadSecurityRegister { index });
        true
    }

    pub fn request_security_write(&mut self) -> bool {
        if self.op.busy() || self.connecting || !self.connected {
            return false;
        }
        if self.tab != RegionTab::Security {
            return false;
        }
        let index = self.security_index;
        let Some(reg) = self.security_regs.get(index) else {
            return false;
        };
        let Some(data) = reg.data.clone() else {
            self.ui_local_error(UiError::security(SecurityUiError::NotRead));
            return true;
        };
        // Legacy writes the (possibly edited) cached register bytes.
        let data = {
            let bytes = &self.security_hex.buffer(HexSide::Write).bytes;
            if bytes.len() == data.len() {
                bytes.clone()
            } else {
                data
            }
        };
        let number = reg.number;
        let mut op = OperationState::idle();
        op.kind = Some(OpKind::SecurityWrite);
        self.op = op;
        self.footer_text = FooterText::Busy(FooterBusy::Security {
            action: SecurityActionKind::Write,
            number,
        });
        self.pending_prepare = true;
        self.pending_prepare_kind = Some(OpKind::SecurityWrite);
        self.send(omniprog_engine::Command::Prepare {
            request: omniprog_engine::MutationRequest::WriteSecurityRegister { index, data },
        });
        true
    }

    pub fn request_security_erase(&mut self) -> bool {
        if self.op.busy() || self.connecting || !self.connected {
            return false;
        }
        if self.tab != RegionTab::Security {
            return false;
        }
        let index = self.security_index;
        if index >= self.security_regs.len() {
            return false;
        }
        if !self.security_erase_supported() {
            self.ui_local_error(UiError::security(SecurityUiError::EraseUnsupported));
            return true;
        }
        let number = self.security_regs[index].number;
        let mut op = OperationState::idle();
        op.kind = Some(OpKind::SecurityErase);
        self.op = op;
        self.footer_text = FooterText::Busy(FooterBusy::Security {
            action: SecurityActionKind::Erase,
            number,
        });
        self.pending_prepare = true;
        self.pending_prepare_kind = Some(OpKind::SecurityErase);
        self.send(omniprog_engine::Command::Prepare {
            request: omniprog_engine::MutationRequest::EraseSecurityRegister { index },
        });
        true
    }

    pub(crate) fn apply_security_event(&mut self, view: omniprog_engine::SecurityRegisterView) {
        let index = view.index;
        if index >= self.security_regs.len() {
            self.security_regs.resize(
                index + 1,
                SecurityRegView {
                    index,
                    number: view.number,
                    address: view.address,
                    size: view.data.len(),
                    data: None,
                    elapsed_ms: 0,
                    modified: false,
                    loading: false,
                },
            );
        }
        if let Some(reg) = self.security_regs.get_mut(index) {
            reg.index = view.index;
            reg.number = view.number;
            reg.address = view.address;
            reg.size = view.data.len();
            reg.data = Some(view.data.to_vec());
            reg.elapsed_ms = view.elapsed_ms;
            reg.modified = false;
            reg.loading = false;
        }
        let same_view = self.tab == RegionTab::Security && self.security_index == index;
        if same_view {
            self.sync_security_hex();
        }
        // Legacy `apply_security_tab_event` clears the active HEX selection
        // and resets the visible window for every tab after a security event.
        for ws in [&mut self.hex, &mut self.spare_hex, &mut self.security_hex] {
            ws.selection = [None, None];
            ws.cursor = [None, None];
            ws.clear_all_pending();
            ws.scroll_rows = [0, 0];
            ws.end_drag();
        }
    }

    fn sync_security_from_hex(&mut self, modified: bool) {
        let index = self.security_index;
        let bytes = self.security_hex.buffer(HexSide::Write).bytes.clone();
        let dirty = self.security_hex.buffer(HexSide::Write).dirty;
        if let Some(reg) = self.security_regs.get_mut(index) {
            reg.data = Some(bytes);
            if modified || dirty {
                reg.modified = true;
            }
        }
    }

    pub fn edit_security_fill(&mut self, index: usize, range: ByteRange, value: u8) -> bool {
        self.edit_security_fill_pattern(index, range, FillPattern::Byte(value), 0)
    }

    pub fn edit_security_fill_pattern(
        &mut self,
        index: usize,
        range: ByteRange,
        pattern: FillPattern,
        seed: u64,
    ) -> bool {
        let Some(reg) = self.security_regs.get_mut(index) else {
            return false;
        };
        let Some(data) = reg.data.as_mut() else {
            return false;
        };
        let Ok(filled) = omniprog_core::image::fill_pattern_bytes(data, range, pattern, seed)
        else {
            return false;
        };
        if filled.len == 0 {
            return false;
        }
        reg.modified = true;
        if self.tab == RegionTab::Security && self.security_index == index {
            self.sync_security_hex();
        }
        true
    }

    pub(crate) fn save_channel_ui(&mut self) {
        let idx = self.ui_channel.min(1);
        let cache = ChannelUiCache {
            initialized: true,
            tab: self.tab,
            range_mode: self.range_mode,
            offset_text: self.offset_text.clone(),
            length_text: self.length_text.clone(),
            alt_offset_text: self.alt_offset_text.clone(),
            alt_length_text: self.alt_length_text.clone(),
            security: self.security_regs.clone(),
            security_index: self.security_index,
            hex_selection: self.hex.selection,
            hex_cursor: self.hex.cursor,
            hex_scroll: self.hex.scroll_rows,
            hex_active: self.hex.active,
            selected_chip: self.selected_chip,
            chip_source: self.chip_source,
            detected_chip: self.detected_chip,
            detection: self.detection.clone(),
            has_backup: self.has_backup,
            hex_pending: self.hex.pending,
            spare_pending: self.spare_hex.pending,
            security_pending: self.security_hex.pending,
            spare_selection: self.spare_hex.selection,
            spare_cursor: self.spare_hex.cursor,
            spare_scroll: self.spare_hex.scroll_rows,
            spare_active: self.spare_hex.active,
            security_selection: self.security_hex.selection,
            security_cursor: self.security_hex.cursor,
            security_scroll: self.security_hex.scroll_rows,
            buffer: self.buffer.clone(),
            buffers_ready: self.buffers_ready,
            hex_buffers: self.hex.buffers.clone(),
            spare_buffers: self.spare_hex.buffers.clone(),
        };
        self.channel_ui[idx] = cache;
    }

    pub(crate) fn load_channel_ui(&mut self, channel: usize) {
        let idx = channel.min(1);
        let cache = self.channel_ui[idx].clone();
        if cache.initialized {
            self.tab = cache.tab;
            self.range_mode = cache.range_mode;
            self.offset_text = cache.offset_text;
            self.length_text = cache.length_text;
            self.alt_offset_text = cache.alt_offset_text;
            self.alt_length_text = cache.alt_length_text;
            self.security_regs = cache.security;
            self.security_index = cache.security_index;
            self.hex.selection = cache.hex_selection;
            self.hex.cursor = cache.hex_cursor;
            self.hex.scroll_rows = cache.hex_scroll;
            self.hex.active = cache.hex_active;
            self.selected_chip = cache.selected_chip;
            self.chip_source = cache.chip_source;
            self.detected_chip = cache.detected_chip;
            self.detection = cache.detection;
            self.has_backup = cache.has_backup;
            self.hex.pending = cache.hex_pending;
            self.spare_hex.pending = cache.spare_pending;
            self.security_hex.pending = cache.security_pending;
            self.spare_hex.selection = cache.spare_selection;
            self.spare_hex.cursor = cache.spare_cursor;
            self.spare_hex.scroll_rows = cache.spare_scroll;
            self.spare_hex.active = cache.spare_active;
            self.security_hex.selection = cache.security_selection;
            self.security_hex.cursor = cache.security_cursor;
            self.security_hex.scroll_rows = cache.security_scroll;
            self.buffer = cache.buffer;
            self.buffers_ready = cache.buffers_ready;
            self.hex.buffers = cache.hex_buffers;
            self.spare_hex.buffers = cache.spare_buffers;
            self.sync_security_hex();
        } else {
            // First time on this channel: default to a clean Main view; the
            // engine's channel-tagged chip/buffer events will populate it.
            self.tab = RegionTab::Main;
            self.range_mode = RangeMode::OffsetLength;
            self.offset_text = "0x0".into();
            self.length_text = "0x100".into();
            self.alt_offset_text = "0x0".into();
            self.alt_length_text = "0x100".into();
            self.security_regs.clear();
            self.security_index = 0;
            self.hex.selection = [None, None];
            self.hex.cursor = [None, None];
            self.hex.scroll_rows = [0, 0];
            self.hex.active = HexSide::Write;
            self.spare_hex = HexWorkspace::empty();
            self.security_hex = HexWorkspace::empty();
            self.buffer = BufferView::default();
            self.buffers_ready = false;
            self.hex.buffers = [
                HexBuffer::empty(false),
                HexBuffer {
                    read_only: true,
                    ..HexBuffer::empty(true)
                },
            ];
            self.spare_hex.buffers = [
                HexBuffer::empty(false),
                HexBuffer {
                    read_only: true,
                    ..HexBuffer::empty(true)
                },
            ];
            self.selected_chip = None;
            self.chip_source = None;
            self.detected_chip = None;
            self.detection = None;
            self.has_backup = false;
            self.hex.clear_all_pending();
            self.spare_hex.clear_all_pending();
            self.security_hex.clear_all_pending();
            self.spare_hex.selection = [None, None];
            self.spare_hex.cursor = [None, None];
            self.spare_hex.scroll_rows = [0, 0];
            self.security_hex.selection = [None, None];
            self.security_hex.cursor = [None, None];
            self.security_hex.scroll_rows = [0, 0];
        }
        self.ui_channel = idx;
        self.range_rev = self.range_rev.wrapping_add(1);
        self.device_rev = self.device_rev.wrapping_add(1);
    }

    /// Legacy `Event::ChipCleared`: drop the selected chip, detection, buffers,
    /// security cache and selections, and reset the range inputs to 0x0/0x100.
    pub(crate) fn clear_chip_selection_context(&mut self) {
        self.selected_chip = None;
        self.chip_source = None;
        self.detected_chip = None;
        self.detection = None;
        self.has_backup = false;
        self.last_write = None;
        self.jump_target = None;
        self.buffer = BufferView::default();
        self.buffers_ready = false;
        self.security_regs.clear();
        self.security_index = 0;
        for ws in [&mut self.hex, &mut self.spare_hex, &mut self.security_hex] {
            ws.buffers[0] = HexBuffer::empty(false);
            ws.buffers[1] = HexBuffer {
                read_only: true,
                ..HexBuffer::empty(true)
            };
            ws.selection = [None, None];
            ws.cursor = [None, None];
            ws.scroll_rows = [0, 0];
            ws.clear_all_pending();
            ws.end_drag();
            ws.active = HexSide::Write;
        }
        self.sync_security_hex();
        self.tab = RegionTab::Main;
        self.range_mode = RangeMode::OffsetLength;
        self.offset_text = "0x0".into();
        self.length_text = "0x100".into();
        self.alt_offset_text = "0x0".into();
        self.alt_length_text = "0x100".into();
        self.range_rev = self.range_rev.wrapping_add(1);
        if matches!(self.overlay, Overlay::Fill(_)) {
            self.overlay = Overlay::None;
        }
    }

    pub(crate) fn ensure_ui_channel(&mut self, channel: u8) {
        let idx = usize::from(channel.min(1));
        if idx != self.ui_channel {
            self.save_channel_ui();
            self.load_channel_ui(idx);
        }
    }

    // -- editing / clipboard ----------------------------------------------

    /// Switch the single-column buffer view (legacy `select_buffer_view`):
    /// the visible tab falls back to main storage, the shared selection is
    /// cleared, and the HEX window resets to the top.
    pub fn select_buffer_view(&mut self, view: HexSide) -> bool {
        if self.tab == RegionTab::Security
            || (self.tab == RegionTab::Spare && !self.spare_tab_available(view))
        {
            self.tab = RegionTab::Main;
        }
        let ws = self.active_hex_mut();
        ws.clear_selection(ws.active);
        ws.scroll_rows = [0, 0];
        ws.clamp_scroll(HexSide::Write);
        ws.clamp_scroll(HexSide::Read);
        ws.set_active(view);
        ws.end_drag();
        true
    }

    /// Focus the main write buffer (legacy `focus_buffer_view(Write)`).
    pub fn focus_write_view(&mut self) -> bool {
        self.focus_buffer_view(HexSide::Write)
    }

    /// Follow a read into the chip-readout buffer (legacy focuses the Read
    /// buffer when read starts, preserving it in single-view layouts).
    pub fn focus_read_view(&mut self) -> bool {
        self.focus_buffer_view(HexSide::Read)
    }

    fn focus_buffer_view(&mut self, view: HexSide) -> bool {
        if self.tab == RegionTab::Security
            || (self.tab == RegionTab::Spare && !self.spare_tab_available(view))
        {
            self.tab = RegionTab::Main;
            let ws = &mut self.hex;
            ws.clear_selection(ws.active);
            ws.scroll_rows = [0, 0];
            ws.clamp_scroll(HexSide::Write);
            ws.clamp_scroll(HexSide::Read);
        }
        let ws = self.active_hex_mut();
        ws.clear_all_pending();
        ws.set_active(view);
        ws.end_drag();
        true
    }

    pub fn hex_has_data(&self, side: HexSide) -> bool {
        match side {
            HexSide::Write => {
                !self.buffer.written_ranges.is_empty()
                    || !matches!(self.buffer.write_source, WriteBufferSource::Blank)
            }
            HexSide::Read => {
                !self.buffer.read_segments.is_empty()
                    || matches!(self.buffer.read_source, ReadBufferSource::ChipRead { .. })
            }
        }
    }

    pub fn select_all_active(&mut self) -> bool {
        if !self.active_has_data() {
            return false;
        }
        let changed = {
            let ws = self.active_hex_mut();
            let side = ws.active;
            ws.select_all(side)
        };
        if changed {
            self.sync_range_from_selection();
        }
        changed
    }

    pub fn copy_selection(&mut self) -> Option<ClipboardCopy> {
        let tab = self.tab;
        let ws = self.active_hex_mut();
        let side = ws.active;
        let raw_selection = ws.selection[side.index()];
        if raw_selection.is_none() {
            self.ui_local_error(UiError::edit(
                HexEditAction::Copy,
                BufferEditError::CopyNoSelection,
            ));
            return None;
        }
        let len = ws.buffer(side).len();
        if len == 0 {
            self.ui_local_error(UiError::edit(
                HexEditAction::Copy,
                BufferEditError::CopyNoData,
            ));
            return None;
        }
        let selection = raw_selection?;
        let start = selection.start().min(len);
        let end = selection.end_exclusive().min(len);
        if start >= end {
            self.ui_local_error(UiError::edit(
                HexEditAction::Copy,
                BufferEditError::CopyEmptySelection,
            ));
            return None;
        }
        let bytes = ws.buffer(side).bytes[start..end].to_vec();
        ws.clipboard = bytes.clone();
        let text = crate::hex::encode_hex(&bytes);
        let _ = tab;
        Some(ClipboardCopy {
            start,
            end,
            bytes,
            text,
        })
    }

    /// Emit the legacy clipboard-success log once the OS clipboard write has
    /// succeeded.
    pub fn confirm_copied(&mut self, copy: &ClipboardCopy) {
        self.push_log(
            Severity::Info,
            LogMsg::Copied {
                start: copy.start as u64,
                end: copy.end as u64,
                bytes: copy.bytes.len() as u64,
            },
        );
    }

    /// Plain-text diagnostics for non-HEX panels: operation log, results and
    /// selected chip details including provenance lines.
    pub fn copy_log_text(&self) -> Option<String> {
        if self.logs.is_empty() {
            return None;
        }
        let lang = self.lang;
        let mut out = String::new();
        for entry in &self.logs {
            let level = match entry.level {
                Severity::Info => "INFO",
                Severity::Ok => "OK",
                Severity::Warn => "WARN",
                Severity::Error => "ERROR",
            };
            out.push_str(&format!(
                "[{}] {} {}\n",
                entry.time,
                level,
                entry.text(lang)
            ));
        }
        Some(out)
    }

    pub fn copy_results_text(&self) -> Option<String> {
        if self.results.is_empty() {
            return None;
        }
        let lang = self.lang;
        let entries: Vec<String> = self
            .results
            .iter()
            .map(|entry| entry.lines(lang).join("\n"))
            .filter(|text| !text.is_empty())
            .collect();
        if entries.is_empty() {
            None
        } else {
            Some(entries.join("\n\n"))
        }
    }

    pub fn copy_chip_info_text(&self) -> Option<String> {
        let chip = self.selected_chip_info()?;
        let lang = self.lang;
        let zh = lang == Lang::Zh;
        let mut out = String::new();
        for (label, value) in chip.detail_rows(lang) {
            out.push_str(&format!("{label}: {value}\n"));
        }
        if !chip.source_details.is_empty() {
            out.push_str(if zh {
                "\n来源详情:\n"
            } else {
                "\nSource details:\n"
            });
            for detail in &chip.source_details {
                out.push_str(detail);
                out.push('\n');
            }
        }
        Some(out)
    }

    /// Confirm a successful non-HEX text clipboard write with a log entry.
    pub fn confirm_text_copied(&mut self, log_key: Key) {
        self.push_log(Severity::Info, LogMsg::Ui { key: log_key });
    }

    pub fn log_nothing_to_copy(&mut self) {
        self.push_log(
            Severity::Info,
            LogMsg::Ui {
                key: Key::UiNothingToCopy,
            },
        );
    }

    pub fn paste(&mut self, system_text: Option<&str>) -> PasteOutcome {
        self.paste_mode(system_text, false)
    }

    pub fn insert_paste(&mut self, system_text: Option<&str>) -> PasteOutcome {
        self.paste_mode(system_text, true)
    }

    pub fn paste_mode(&mut self, system_text: Option<&str>, insert: bool) -> PasteOutcome {
        let action = if insert {
            HexEditAction::InsertPaste
        } else {
            HexEditAction::Paste
        };
        let Some(target) = self.require_hex_editable(action) else {
            return PasteOutcome::Invalid;
        };
        let Some(bytes) = system_text.and_then(crate::hex::parse_clipboard_bytes) else {
            self.ui_local_error(UiError::edit(
                HexEditAction::Paste,
                BufferEditError::ClipboardEmpty,
            ));
            return PasteOutcome::Invalid;
        };
        let len = self.active_hex().buffer(HexSide::Write).len();
        if len == 0 {
            return PasteOutcome::Empty;
        }
        let offset = if let Some(selection) = self.active_hex().selection(HexSide::Write) {
            selection.start().min(len - 1)
        } else {
            parse_num_legacy(&self.offset_text)
                .map(|value| (value as usize).min(len - 1))
                .unwrap_or(0)
        };
        let take = bytes.len().min(len.saturating_sub(offset));
        if take == 0 {
            self.ui_local_error(UiError::edit(
                HexEditAction::Paste,
                BufferEditError::EndOfBuffer,
            ));
            return PasteOutcome::Invalid;
        }
        match target {
            HexEditTarget::Security(index) => {
                self.security_hex.active = HexSide::Write;
                let outcome = self.security_hex.paste_bytes_at(&bytes, offset, insert);
                let written = match &outcome {
                    PasteOutcome::Pasted { written, .. } => *written,
                    _ => 0,
                };
                if written == 0 {
                    self.ui_local_error(UiError::edit(
                        HexEditAction::Paste,
                        BufferEditError::SecurityNoWritableSpace,
                    ));
                    return PasteOutcome::Invalid;
                }
                self.sync_security_from_hex(true);
                if let Some(reg) = self.security_regs.get_mut(index) {
                    reg.modified = true;
                }
                // Security selections never rewrite the main range fields.
                outcome
            }
            HexEditTarget::Main | HexEditTarget::Spare => {
                let plane = if target == HexEditTarget::Spare {
                    omniprog_engine::BufferPlane::Spare
                } else {
                    omniprog_engine::BufferPlane::Main
                };
                let ws = if target == HexEditTarget::Spare {
                    &mut self.spare_hex
                } else {
                    &mut self.hex
                };
                let outcome = ws.paste_bytes_at(&bytes, offset, insert);
                if matches!(&outcome, PasteOutcome::Pasted { written, .. } if *written > 0) {
                    self.send(omniprog_engine::Command::PasteBuffer {
                        plane,
                        offset: offset as u64,
                        data: bytes,
                        insert,
                    });
                    self.sync_range_from_selection();
                }
                outcome
            }
        }
    }

    pub fn copy_clipboard_error(&mut self, detail: String) {
        self.ui_local_error(UiError::edit(
            HexEditAction::Copy,
            BufferEditError::ClipboardWriteFailed(detail),
        ));
    }

    pub fn paste_clipboard_too_large(&mut self, insert: bool) -> bool {
        let action = if insert {
            HexEditAction::InsertPaste
        } else {
            HexEditAction::Paste
        };
        if self.require_hex_editable(action).is_none() {
            return true;
        }
        self.ui_local_error(UiError::edit(
            HexEditAction::Paste,
            BufferEditError::ClipboardTooLarge,
        ));
        true
    }

    /// Report a native clipboard read failure after the legacy edit-target
    /// validation, keeping the legacy `"粘贴失败: <error>"` title/message pair.
    pub fn paste_clipboard_error(&mut self, insert: bool, detail: String) -> bool {
        let action = if insert {
            HexEditAction::InsertPaste
        } else {
            HexEditAction::Paste
        };
        if self.require_hex_editable(action).is_none() {
            return true;
        }
        self.ui_local_error(UiError::edit(
            HexEditAction::Paste,
            BufferEditError::ClipboardError(detail),
        ));
        true
    }

    pub fn fill_selection_ff(&mut self) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if self.tab == RegionTab::Security {
            let index = self.security_index;
            let Some(reg) = self.security_regs.get(index) else {
                return true;
            };
            let Some(data) = reg.data.as_ref() else {
                self.ui_error(Key::SecNotRead);
                return true;
            };
            let len = data.len() as u64;
            let (start, count) = self
                .security_hex
                .selected_range(HexSide::Write)
                .map(|(s, e)| (s as u64, (e - s) as u64))
                .unwrap_or((0, len));
            let changed = self.edit_security_fill(index, ByteRange::new(start, count), 0xFF);
            if changed {
                self.sync_range_from_selection();
            }
            return true;
        }
        let plane = match self.tab {
            RegionTab::Spare => omniprog_engine::BufferPlane::Spare,
            _ => omniprog_engine::BufferPlane::Main,
        };
        let has_data = if self.tab == RegionTab::Spare {
            !self.spare_hex.buffer(HexSide::Write).bytes.is_empty()
        } else {
            self.hex_has_data(HexSide::Write)
        };
        let ws = if self.tab == RegionTab::Spare {
            &mut self.spare_hex
        } else {
            &mut self.hex
        };
        if ws.active != HexSide::Write || !has_data {
            self.push_log(Severity::Warn, LogMsg::BufferEmpty { write: true });
            return true;
        }
        match ws.fill(0xFF) {
            FillOutcome::Filled { bytes, addr, .. } if bytes > 0 => {
                self.send(omniprog_engine::Command::FillBuffer {
                    plane,
                    range: ByteRange::new(addr as u64, bytes as u64),
                    pattern: FillPattern::Byte(0xFF),
                    seed: 0,
                });
                self.sync_range_from_selection();
            }
            _ => {}
        }
        true
    }

    /// Type a hex digit through the model (used by keyboard input and tests).
    /// Returns true when the view needs repainting (value, cursor or feedback
    /// changed). Empty views ignore the keystroke before edit validation, as
    /// in the legacy `hex_handle_char`.
    pub fn type_hex_digit(&mut self, digit: u8) -> bool {
        let side = self.active_hex().active;
        let len = self.active_hex().buffer(side).len();
        if len == 0 {
            return false;
        }
        let Some(target) = self.require_hex_editable(HexEditAction::Edit) else {
            return true;
        };
        let start = self
            .active_hex()
            .selection(side)
            .map(|s| s.start())
            .unwrap_or(0)
            .min(len - 1);
        match target {
            HexEditTarget::Security(index) => {
                self.security_hex.active = HexSide::Write;
                let outcome = self.security_hex.edit_hex_digit_at(start, digit);
                match outcome {
                    EditOutcome::Changed { .. } | EditOutcome::Unchanged { .. } => {
                        // Legacy `edit_security_byte` marks the register
                        // modified once the second nibble is entered.
                        self.sync_security_from_hex(true);
                        if let Some(reg) = self.security_regs.get_mut(index) {
                            reg.modified = true;
                        }
                        true
                    }
                    EditOutcome::Staged { .. } => true,
                    EditOutcome::ReadOnly | EditOutcome::Empty => false,
                }
            }
            HexEditTarget::Main | HexEditTarget::Spare => {
                let plane = if target == HexEditTarget::Spare {
                    omniprog_engine::BufferPlane::Spare
                } else {
                    omniprog_engine::BufferPlane::Main
                };
                let ws = if target == HexEditTarget::Spare {
                    &mut self.spare_hex
                } else {
                    &mut self.hex
                };
                let outcome = ws.edit_hex_digit_at(start, digit);
                let result = match outcome {
                    EditOutcome::Changed {
                        addr,
                        value,
                        became_dirty,
                    } => {
                        if became_dirty {
                            self.push_log(Severity::Info, LogMsg::BufferEdited);
                        }
                        self.send(omniprog_engine::Command::EditBuffer {
                            plane,
                            offset: addr as u64,
                            data: vec![value],
                        });
                        true
                    }
                    EditOutcome::Staged { .. } => true,
                    EditOutcome::Unchanged { .. } => true,
                    EditOutcome::ReadOnly | EditOutcome::Empty => false,
                };
                if result {
                    self.sync_range_from_selection();
                }
                result
            }
        }
    }

    pub fn record_file_error(&mut self, detail: String) {
        self.error_notice = Some(ErrorNotice::File(detail.clone()));
        self.dismissed_notice = None;
        self.push_log(Severity::Error, LogMsg::FileError { detail });
    }

    // -- misc --------------------------------------------------------------

    pub fn toggle_lang(&mut self) -> bool {
        self.lang = self.lang.toggled();
        self.ui_rev = self.ui_rev.wrapping_add(1);
        true
    }

    pub fn toggle_sync_scroll(&mut self) -> bool {
        let sync = !self.hex.sync_scroll;
        for ws in [&mut self.hex, &mut self.spare_hex, &mut self.security_hex] {
            ws.sync_scroll = sync;
            if sync {
                let active_scroll = ws.scroll_rows[ws.active.index()];
                ws.scroll_rows = [active_scroll, active_scroll];
                for side in [HexSide::Write, HexSide::Read] {
                    ws.clamp_scroll(side);
                }
            }
        }
        true
    }

    pub fn selection_info(&self) -> Option<SelectionInfo> {
        let ws = self.active_hex();
        let side = ws.active;
        let len = ws.view_len();
        if len == 0 {
            return None;
        }
        let selection = ws.selection(side)?;
        let start = selection.start().min(len);
        let end = selection.end_exclusive().min(len);
        if start >= end {
            return None;
        }
        let data = &ws.buffer(side).bytes;
        let bytes = if start < data.len() {
            &data[start..end.min(data.len())]
        } else {
            &[][..]
        };
        let crc = omniprog_core::crc32(bytes);
        let mut raw = [0u8; 8];
        let raw_count = bytes.len().min(8);
        raw[..raw_count].copy_from_slice(&bytes[..raw_count]);
        Some(SelectionInfo {
            start,
            end_inclusive: end - 1,
            len: end - start,
            crc32: crc,
            raw_count,
            raw,
            pending_high: ws.pending_nibble().map(|(_, high)| high),
        })
    }

    pub fn tab_allowed(&self, tab: RegionTab) -> bool {
        match tab {
            RegionTab::Main => true,
            RegionTab::Spare => self.spare_available(),
            RegionTab::Security => !self.security_regs.is_empty(),
        }
    }

    pub fn select_tab(&mut self, tab: RegionTab) -> bool {
        if !self.tab_allowed(tab) {
            return false;
        }
        // Legacy `select_hex_tab` remains available while an operation runs
        // (only the automatic security read is skipped while busy).
        // It clears the selection and resets the HEX
        // window to the top on every tab click, including the active tab.
        for ws in [&mut self.hex, &mut self.spare_hex, &mut self.security_hex] {
            ws.selection = [None, None];
            ws.cursor = [None, None];
            ws.clear_all_pending();
            ws.scroll_rows = [0, 0];
            ws.end_drag();
        }
        self.tab = tab;
        if tab == RegionTab::Security {
            let index = self.security_index;
            self.sync_security_hex();
            if self
                .security_regs
                .get(index)
                .is_some_and(|r| r.data.is_none() && !r.loading)
                && self.connected
                && !self.op.busy()
                && !self.connecting
                && self.selected_chip.is_some()
            {
                self.request_security_read();
            }
        }
        true
    }

    pub fn apply_ui_action(&mut self, ui: UiAction) -> bool {
        match ui {
            UiAction::SelectTab(tab) => self.select_tab(tab),
            UiAction::ToggleRangeMode => {
                if self.op.busy() || self.connecting {
                    self.push_log(Severity::Warn, LogMsg::BusyRefused);
                    return true;
                }
                self.toggle_range_mode()
            }
            UiAction::FillAll => {
                if self.op.busy() || self.connecting {
                    self.push_log(Severity::Warn, LogMsg::BusyRefused);
                    return true;
                }
                self.fill_all_range()
            }
            UiAction::Jump => self.jump_to_offset(),
            UiAction::ToggleView => {
                if self.tab == RegionTab::Security || !self.view_toggle_enabled() {
                    return false;
                }
                let next = self.active_hex().active.other();
                self.select_buffer_view(next)
            }
            UiAction::CopyReadToWrite => self.copy_read_to_write(),
            UiAction::JumpFirstMismatch => {
                let both = self.hex_has_data(HexSide::Write) && self.hex_has_data(HexSide::Read);
                let candidate = self
                    .jump_target
                    .or_else(|| both.then(|| self.hex.first_diff()).flatten());
                let Some(idx) = candidate else {
                    return false;
                };
                self.tab = RegionTab::Main;
                if self.hex_has_data(HexSide::Read) && self.hex.buffer(HexSide::Read).len() > idx {
                    self.hex.jump_to(HexSide::Read, idx);
                } else {
                    self.hex.jump_to(HexSide::Write, idx);
                }
                true
            }
            UiAction::SelectSecurityRegister(index) => self.select_security_register(index),
            UiAction::SecurityRefresh | UiAction::SecurityRead => self.request_security_read(),
            UiAction::SecurityWrite => self.request_security_write(),
            UiAction::SecurityErase => self.request_security_erase(),
        }
    }

    fn run_stub(&mut self, name: Key, deny: Option<WriteDeny>) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if let Some(deny) = deny {
            self.log_deny(deny);
            return true;
        }
        self.push_log(Severity::Warn, LogMsg::ActionStub { name });
        self.push_result(Severity::Info, ResultMsg::Stub { name });
        true
    }

    /// Apply an action that does not need a native dialog. File actions and
    /// clipboard system I/O are handled by the UI layer before/after this.
    pub fn apply_action(&mut self, action: Action) -> bool {
        match action {
            Action::OpenFile
            | Action::SaveBuffer
            | Action::SaveSelection
            | Action::ExportBackup
            | Action::SaveBackupDir
            | Action::SaveReadBuffer
            | Action::Exit => false,
            Action::CloseBuffer => self.close_write_buffer(),
            Action::Copy => {
                if let Some(copy) = self.copy_selection() {
                    self.confirm_copied(&copy);
                }
                true
            }
            Action::CopyLog | Action::CopyResults | Action::CopyChipInfo => true,
            Action::Paste => {
                self.paste(None);
                true
            }
            Action::InsertPaste => {
                self.insert_paste(None);
                true
            }
            Action::FillFF => self.fill_selection_ff(),
            Action::FillDialog => self.open_fill_dialog(),
            Action::SelectAll => self.select_all_active(),
            Action::JumpTo => self.jump_to_offset(),
            Action::DefineBlock => false,
            Action::FocusSearch => false,
            Action::CopyReadToWrite => self.copy_read_to_write(),
            Action::SwapBuffers => self.swap_buffers(),
            Action::ClearRead => self.clear_read_buffer(),
            Action::LoadDemo => self.load_demo_data(),
            Action::ClearAll => self.clear_all_buffers(),
            Action::AutoConnect => self.auto_probe(),
            Action::Connect => self.connect(),
            Action::Disconnect => self.disconnect(),
            Action::RefreshDevices => self.refresh_devices(),
            Action::DeviceDetails => self.device_details(),
            Action::DetectChip => self.detect_chip(),
            Action::DetectNor => self.detect_family(omniprog_core::model::ChipFamily::SpiNor),
            Action::DetectNand => self.detect_family(omniprog_core::model::ChipFamily::SpiNand),
            Action::ProbeI2c => self.probe_i2c(),
            Action::Read => {
                self.begin_operation(OpKind::Read);
                true
            }
            Action::Blank => {
                self.begin_operation(OpKind::Blank);
                true
            }
            Action::Verify => {
                self.begin_operation(OpKind::Verify);
                true
            }
            Action::AutoProgram | Action::ToggleAutoPanel => self.toggle_auto_panel(),
            Action::StartAuto => self.start_auto(),
            Action::Program => self.request_confirm(ConfirmActionKind::Write),
            Action::RepeatWrite => self.repeat_write(),
            Action::Erase => self.request_confirm(ConfirmActionKind::Erase),
            Action::Stop => self.request_stop(),
            Action::Sfdp => self.sfdp_info(),
            Action::BadBlock => self.scan_bad_blocks(),
            Action::PatternCheck => self.open_pattern_dialog(),
            Action::PreviewPlan => self.preview_plan(),
            Action::Benchmark => self.benchmark(),
            Action::MassCopy => self.request_production_copy(),
            Action::ToggleCopyDirection => self.toggle_copy_direction(),
            Action::Advanced => {
                if self.op.busy() {
                    self.push_log(Severity::Warn, LogMsg::BusyRefused);
                    true
                } else {
                    self.overlay = Overlay::Advanced;
                    true
                }
            }
            Action::ToggleErasePreserveOutside => {
                self.options.erase_preserve_outside = !self.options.erase_preserve_outside;
                self.ui_rev = self.ui_rev.wrapping_add(1);
                true
            }
            Action::ToggleForceSlowVerify => {
                self.options.force_slow_verify = !self.options.force_slow_verify;
                self.ui_rev = self.ui_rev.wrapping_add(1);
                true
            }
            Action::More => {
                if self.op.busy() {
                    self.push_log(Severity::Warn, LogMsg::BusyRefused);
                    true
                } else {
                    self.overlay = Overlay::More;
                    true
                }
            }
            Action::FirmwareUpgrade => false,
            Action::ToggleLang => self.toggle_lang(),
            Action::ToggleSingleView => {
                self.force_single = !self.force_single;
                true
            }
            Action::ToggleSyncScroll => self.toggle_sync_scroll(),
            Action::ToggleAlwaysOnTop => self.toggle_always_on_top(),
            Action::OpenChipDetails => {
                if self.selected_chip.is_some() {
                    self.overlay_scroll = 0;
                    self.overlay = Overlay::ChipDetails;
                    true
                } else {
                    false
                }
            }
            Action::CloseOverlay => self.close_overlay(),
        }
    }

    pub(crate) fn send(&mut self, command: omniprog_engine::Command) -> bool {
        self.engine.send(command)
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

pub(crate) fn fmt_clock(secs: u32) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60
    )
}

pub(crate) fn next_auto_stage(steps: &AutoSteps, after: Option<AutoStage>) -> Option<AutoStage> {
    let order = [
        (AutoStage::IdCheck, steps.id_check),
        (AutoStage::Erase, steps.erase),
        (AutoStage::Blank, steps.blank),
        (AutoStage::Write, steps.write),
        (AutoStage::Verify, steps.verify),
    ];
    let start = match after {
        None => 0,
        Some(stage) => order
            .iter()
            .position(|(candidate, _)| *candidate == stage)
            .map(|idx| idx + 1)
            .unwrap_or(order.len()),
    };
    order[start..]
        .iter()
        .find(|(_, enabled)| *enabled)
        .map(|(stage, _)| *stage)
}

fn parse_num_legacy(text: &str) -> Result<u64, RangeTextError> {
    let s = text.trim().replace('_', "");
    if s.is_empty() {
        return Err(RangeTextError::EmptyValue);
    }
    let lower = s.to_ascii_lowercase();
    let (number, multiplier) = if let Some(n) = lower
        .strip_suffix("kib")
        .or_else(|| lower.strip_suffix('k'))
    {
        (n, 1024u64)
    } else if let Some(n) = lower
        .strip_suffix("mib")
        .or_else(|| lower.strip_suffix('m'))
    {
        (n, 1024 * 1024)
    } else if let Some(n) = lower.strip_suffix('g') {
        (n, 1024 * 1024 * 1024)
    } else {
        (lower.as_str(), 1)
    };
    let value = if let Some(hex) = number.strip_prefix("0x") {
        u64::from_str_radix(hex, 16)
    } else {
        number.parse::<u64>()
    }
    .map_err(|_| RangeTextError::InvalidNumber(text.to_string()))?;
    value
        .checked_mul(multiplier)
        .ok_or_else(|| RangeTextError::OverflowNumber(text.to_string()))
}

fn parse_range_inputs_legacy(
    mode: RangeMode,
    first: &str,
    second: &str,
) -> Result<ByteRange, RangeTextError> {
    match mode {
        RangeMode::OffsetLength => {
            let offset = parse_num_legacy(first)?;
            let len = parse_num_legacy(second)?;
            if len == 0 {
                return Err(RangeTextError::ZeroLength);
            }
            let range = ByteRange::new(offset, len);
            range.end().ok_or(RangeTextError::OffsetLengthOverflow)?;
            Ok(range)
        }
        RangeMode::StartEnd => {
            let start = parse_num_legacy(first)?;
            let end = parse_num_legacy(second)?;
            if end <= start {
                return Err(RangeTextError::EndBeforeStart);
            }
            Ok(ByteRange::new(start, end - start))
        }
    }
}

fn validate_range_legacy(
    range: ByteRange,
    limit: u64,
    what: RangeWhat,
) -> Result<(), RangeLimitError> {
    let end = range.end().ok_or(RangeLimitError::Overflow { what })?;
    if end > limit {
        return Err(RangeLimitError::Exceeds {
            what,
            offset: range.offset,
            end,
            limit,
        });
    }
    Ok(())
}

fn parse_range_inputs(mode: RangeMode, first: &str, second: &str) -> Result<ByteRange, RangeError> {
    let a = parse_number(first);
    let b = parse_number(second);
    match mode {
        RangeMode::OffsetLength => {
            let offset = a.ok_or(RangeError::BadOffset)?;
            let len = b.ok_or(RangeError::BadLength)?;
            if len == 0 {
                return Err(RangeError::ZeroLength);
            }
            let range = ByteRange::new(offset, len);
            range.end().ok_or(RangeError::Overflow)?;
            Ok(range)
        }
        RangeMode::StartEnd => {
            let start = a.ok_or(RangeError::BadOffset)?;
            let end = b.ok_or(RangeError::BadLength)?;
            if end <= start {
                return Err(RangeError::EndBeforeStart);
            }
            Ok(ByteRange::new(start, end - start))
        }
    }
}

pub(crate) fn parse_fill_byte(text: &str) -> Result<u8, ()> {
    let trimmed = text.trim();
    let value = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if value.is_empty() || value.len() > 2 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(());
    }
    u8::from_str_radix(value, 16).map_err(|_| ())
}

pub(crate) fn parse_fill_word(text: &str) -> Result<u16, ()> {
    let trimmed = text.trim();
    let value = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if value.is_empty() || value.len() > 4 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(());
    }
    u16::from_str_radix(value, 16).map_err(|_| ())
}

/// Validate a fill against the target plane and return the exact byte span
/// modified (word fill aligns the start down to an even offset and fills
/// `len / 2` words, matching the core buffer behavior).
pub(crate) fn effective_fill_range(
    range: ByteRange,
    pattern: FillPattern,
    limit: u64,
) -> Option<ByteRange> {
    range.validate(limit, "fill").ok()?;
    if range.len == 0 {
        return Some(range);
    }
    match pattern {
        FillPattern::Byte(_) | FillPattern::Random => Some(range),
        FillPattern::Word(_) => {
            let start_aligned = range.offset & !1;
            let words = range.len / 2;
            if words == 0 {
                return None;
            }
            let len = words * 2;
            let end = start_aligned.checked_add(len)?;
            (end <= limit).then(|| ByteRange::new(start_aligned, len))
        }
    }
}

pub(crate) fn parse_pattern_value(dword: bool, text: &str) -> Result<MemoryPattern, ()> {
    let trimmed = text.trim();
    let value = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if value.is_empty() || !value.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(());
    }
    if dword {
        if value.len() > 8 {
            return Err(());
        }
        u32::from_str_radix(value, 16)
            .map(MemoryPattern::Dword)
            .map_err(|_| ())
    } else {
        if value.len() > 2 {
            return Err(());
        }
        u8::from_str_radix(value, 16)
            .map(MemoryPattern::Byte)
            .map_err(|_| ())
    }
}

fn parse_number(text: &str) -> Option<u64> {
    let s = text.trim().replace('_', "");
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let (number, multiplier) = if let Some(n) = lower
        .strip_suffix("kib")
        .or_else(|| lower.strip_suffix('k'))
    {
        (n, 1024u64)
    } else if let Some(n) = lower
        .strip_suffix("mib")
        .or_else(|| lower.strip_suffix('m'))
    {
        (n, 1024 * 1024)
    } else if let Some(n) = lower.strip_suffix('g') {
        (n, 1024 * 1024 * 1024)
    } else {
        (lower.as_str(), 1)
    };
    let value = if let Some(hex) = number.strip_prefix("0x") {
        if hex.is_empty() {
            return None;
        }
        u64::from_str_radix(hex, 16).ok()?
    } else {
        number.parse::<u64>().ok()?
    };
    value.checked_mul(multiplier)
}

fn chip_matches(chip: &ChipInfo, query: &str, lang: Lang) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    let size = i18n::fmt_bytes(chip.size_bytes);
    let jedec = match chip.jedec {
        Some([a, b, c]) => {
            format!("{a:02x}{b:02x}{c:02x} {a:02X} {b:02X} {c:02X} {a:02X}{b:02X}{c:02X}")
        }
        None => String::new(),
    };
    let family_zh = i18n::tr(Lang::Zh, chip.family.key());
    let family_en = i18n::tr(Lang::En, chip.family.key());
    let hay = format!(
        "{} {} {family_zh} {family_en} {} {size} {jedec} {}",
        chip.manufacturer,
        chip.model,
        chip.voltage,
        chip.display_name()
    )
    .to_ascii_lowercase();
    let _ = lang;
    hay.contains(&q)
}

/// Map an engine detection outcome onto the UI result kind.
pub(crate) fn detection_kind(outcome: DetectionOutcome) -> DetectionOutcomeKind {
    match outcome {
        DetectionOutcome::UniqueMatch => DetectionOutcomeKind::Unique,
        DetectionOutcome::MultipleCandidates => DetectionOutcomeKind::Multiple,
        DetectionOutcome::NoMatch => DetectionOutcomeKind::NoMatch,
        DetectionOutcome::NoChip => DetectionOutcomeKind::NoChip,
    }
}

// Keep direct imports used across engine_sync/model.
#[allow(unused_imports)]
use omniprog_engine::{
    BufferSide as EngineBufferSide, BufferSnapshot as EngineBufferSnapshot,
    BufferUpdate as EngineBufferUpdate,
};
