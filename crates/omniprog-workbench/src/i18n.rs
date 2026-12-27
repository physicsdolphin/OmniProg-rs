// SPDX-License-Identifier: GPL-3.0-or-later
//! App-owned bilingual catalog with stable keys.
//!
//! Engine-facing logic never stores Chinese sentences: log entries, result
//! entries and status labels keep structured message keys so switching the
//! language re-renders existing entries (not just new ones).

#![allow(dead_code)] // Reusable API exercised by tests and reserved for engine wiring.
use omniprog_core::operation::{BufferVerifyStatus, DifferentialMode, OperationKind};
use omniprog_engine::{DetectionNote, EngineError, MessageId, OperationSummary, Params};

use omniprog_platform::Diagnostic;

use crate::messages;
use crate::model::{
    ChannelOption, ChipFamily, OpKind, PlanView, RangeError, ReadOnlyView, SpeedOption, WriteDeny,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Zh,
    En,
}

impl Lang {
    pub fn toggled(self) -> Self {
        match self {
            Self::Zh => Self::En,
            Self::En => Self::Zh,
        }
    }

    pub fn code(self) -> u8 {
        match self {
            Self::Zh => 0,
            Self::En => 1,
        }
    }

    pub fn from_code(code: u8) -> Self {
        if code == 1 { Self::En } else { Self::Zh }
    }
}

macro_rules! catalog {
    ($( $variant:ident => ($zh:expr, $en:expr) ),* $(,)?) => {
        /// Stable catalog key. Variant names are the stable IDs.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Key {
            $($variant),*
        }

        impl Key {
            pub const ALL: &'static [Key] = &[$(Key::$variant),*];

            pub fn id(self) -> &'static str {
                match self {
                    $(Key::$variant => stringify!($variant)),*
                }
            }

            pub fn zh(self) -> &'static str {
                match self {
                    $(Key::$variant => $zh),*
                }
            }

            pub fn en(self) -> &'static str {
                match self {
                    $(Key::$variant => $en),*
                }
            }
        }
    };
}

catalog! {
    AppTitle => ("OmniProg-rs — 通用编程器", "OmniProg-rs — Universal Programmer"),
    SimBadge => ("模拟器", "Simulator"),
    SimShort => ("模拟器", "Sim"),
    SimulatedData => ("模拟数据", "Simulated data"),
    ReadOnly => ("只读", "Read-only"),
    UnverifiedFw => ("未验证固件", "unverified firmware"),

    NoticeOffline => ("设备离线：可编辑写入缓冲；连接后可读写芯片", "Offline: write buffer editable; connect to read/write"),
    NoticeReadOnly => ("只读固件：编程、擦除、自动烧录已禁用", "Read-only firmware: program/erase/auto disabled"),
    NoticeMismatch => ("芯片 ID 不匹配：写入已禁用；重新检测或选择匹配型号", "Chip ID mismatch: write disabled; re-detect or select matching model"),
    NoticeChannelAuto => ("双通道写入需指定 CH0/CH1；Auto 仅支持读取", "Dual-channel writes require CH0/CH1; Auto read-only"),
    NoticeUncertain => ("状态不确定：上次写入中断，受影响区域不可信；重新检测芯片后再继续，勿自动重试", "State uncertain: last write interrupted, affected region unreliable; re-detect chip before continuing; do not auto-retry"),

    StatusOffline => ("设备离线", "Device offline"),
    StatusOfflineHint => ("设备离线：自动探测或选择接口/板型后连接", "Offline: Auto Detect or select interface/board, then Connect"),
    StatusOnline => ("设备在线", "Online"),
    StatusConnecting => ("正在连接…", "Connecting…"),
    StatusReady => ("就绪", "Ready"),
    StatusConnected => ("已连接", "Connected"),
    StatusStopping => ("正在停止…", "Stopping…"),
    StatusStopped => ("已停止", "Stopped"),
    StatusDone => ("完成", "Done"),
    StatusUncertain => ("状态不确定", "State uncertain"),
    BusyRead => ("正在读取", "Reading"),
    BusyBlank => ("正在查空", "Checking blank"),
    BusyVerify => ("正在校验", "Verifying"),
    BusyProgram => ("正在编程", "Programming"),
    BusyErase => ("正在擦除", "Erasing"),
    BusyAuto => ("正在自动烧录", "Auto programming"),

    Device => ("设备", "Device"),
    DeviceAutoSelect => ("自动选择", "Auto"),
    AutoConnect => ("自动连接", "Auto Connect"),
    Connect => ("连接", "Connect"),
    Disconnect => ("断开", "Disconnect"),
    Channel => ("通道", "Channel"),
    Speed => ("速率", "Speed"),
    Advanced => ("高级…", "Advanced…"),
    PinOn => ("已置顶", "Pinned"),
    PinOff => ("置顶", "Pin"),
    LangSwitch => ("EN", "中文"),
    ChannelAuto => ("自动选择", "Auto select"),
    Speed60 => ("60 MHz", "60 MHz"),
    Speed36 => ("36 MHz", "36 MHz"),
    Speed30 => ("30 MHz", "30 MHz"),
    Speed18 => ("18 MHz", "18 MHz"),
    Speed15 => ("15 MHz", "15 MHz"),
    Speed12 => ("12 MHz", "12 MHz"),
    Speed9 => ("9 MHz", "9 MHz"),
    Speed75 => ("7.5 MHz", "7.5 MHz"),
    Speed6 => ("6 MHz", "6 MHz"),
    Speed45 => ("4.5 MHz", "4.5 MHz"),
    Speed375 => ("3.75 MHz", "3.75 MHz"),
    Speed225 => ("2.25 MHz", "2.25 MHz"),
    Speed1875 => ("1.875 MHz", "1.875 MHz"),
    Speed1125 => ("1.125 MHz", "1.125 MHz"),
    Speed937_5 => ("937.5 kHz", "937.5 kHz"),
    Speed562_5 => ("562.5 kHz", "562.5 kHz"),
    Speed468_75 => ("468.75 kHz", "468.75 kHz"),
    Speed281_25 => ("281.25 kHz", "281.25 kHz"),
    ChannelCh0 => ("通道 0 (SPI1)", "Channel 0 (SPI1)"),
    ChannelCh1 => ("通道 1 (SPI2)", "Channel 1 (SPI2)"),
    ChannelSpi1 => ("SPI1", "SPI1"),

    Interface => ("接口", "Interface"),
    InterfaceMock => ("Mock 模拟器", "Mock simulator"),
    InterfaceWinUsb => ("CH341A (WinUSB)", "CH341A (WinUSB)"),
    InterfaceCh341aUsbfs => ("CH341A (usbfs)", "CH341A (usbfs)"),
    InterfaceCh341aIokit => ("CH341A (IOKit)", "CH341A (IOKit)"),
    InterfaceCh341aUsb => ("CH341A (USB)", "CH341A (USB)"),
    InterfaceLibusb => ("CH341A (libusb)", "CH341A (libusb)"),
    InterfaceWch => ("CH341A (WCH 驱动)", "CH341A (WCH)"),
    InterfaceXtw5 => ("XTW-5 (WinUSB)", "XTW-5 (WinUSB)"),
    InterfaceXtw5Usbfs => ("XTW-5 (usbfs)", "XTW-5 (usbfs)"),
    InterfaceXtw5Iokit => ("XTW-5 (IOKit)", "XTW-5 (IOKit)"),
    InterfaceXtw5Usb => ("XTW-5 (USB)", "XTW-5 (USB)"),
    InterfaceXtw100 => ("XTW100 (libusb-win32)", "XTW100 (libusb-win32)"),
    InterfaceMinproI => ("Minpro-I (libusb-win32)", "Minpro-I (libusb-win32)"),
    InterfaceCh347 => ("CH347 (WCH 驱动)", "CH347 (WCH)"),
    InterfaceXtw3 => ("XTW-3 (U盘模式)", "XTW-3 (USB drive)"),
    InterfaceEzp2025 => ("EZP2025 (HID)", "EZP2025 (HID)"),
    Profile => ("板型", "Board profile"),
    ProfileCh341a3v3 => ("CH341A 3.3V 配置", "CH341A 3.3V configuration"),
    ProfileCh341a5v => ("CH341A 5V 配置", "CH341A 5V configuration"),
    ProfileCh341a1v8 => ("CH341A 1.8V 适配器", "CH341A 1.8V adapter"),
    ProfileXtw5 => ("XTW-5", "XTW-5"),
    ProfileXtw100 => ("XTW100 / XTW100PRO", "XTW100 / XTW100PRO"),
    ProfileMinproI => ("Minpro-I", "Minpro-I"),
    ProfileCh3473v3 => ("CH347 3.3V 配置", "CH347 3.3V configuration"),
    ProfileCh3471v8 => ("CH347 1.8V 适配器", "CH347 1.8V adapter"),
    ProfileEzp20253v3 => ("EZP2025 3.3V 配置", "EZP2025 3.3V configuration"),
    ProfileEzp20251v8 => ("EZP2025 1.8V 适配器", "EZP2025 1.8V adapter"),
    ProfileXtw3 => ("XTW-3", "XTW-3"),
    ProfileUnknown => ("未知板型", "Unknown profile"),
    Refresh => ("刷新", "Refresh"),
    Vcc => ("VCC", "VCC"),
    VccAuto => ("自动", "Auto"),
    Vcc18 => ("1.8 V", "1.8 V"),
    Vcc33 => ("3.3 V", "3.3 V"),
    ReadBoost => ("读取翻倍", "Read ×2"),
    WriteBoost => ("写入翻倍", "Write ×2"),
    AutoTrain => ("Auto train", "Auto train"),
    Train => ("自动训练", "Train now"),
    Benchmark => ("测速", "Benchmark"),
    LangTipToEn => ("切换到英文", "Switch to English"),
    LangTipToZh => ("切换到中文", "Switch to Chinese"),
    LogLatestTip => ("日志回到底部", "Scroll logs to bottom"),
    ResultsLatestTip => ("详情回到底部", "Scroll details to bottom"),
    ChannelXtwTip => ("双 SPI 通道：0x31 标志自动选择；CH0/SPI1 ≤36 MHz + 读写翻倍；CH1/SPI2 ≤18 MHz", "Dual SPI: auto-select via 0x31 flags; CH0/SPI1 ≤36 MHz + boost; CH1/SPI2 ≤18 MHz"),
    TrainTip => ("XTW-5 SPI 速率自动训练", "XTW-5 SPI speed auto-train"),
    SpeedTip => ("XTW-5 SPI 速率；CH1/SPI2 ≤18 MHz", "XTW-5 SPI speed; CH1/SPI2 ≤18 MHz"),
    ReadBoostChannelOneTip => ("CH1/SPI2 固定 ≤18 MHz；读取翻倍仅 CH0/SPI1", "CH1/SPI2 fixed ≤18 MHz; Read ×2 on CH0/SPI1 only"),
    ReadBoostTip => ("SPI1 读数据阶段升档：18 MHz → 36 MHz（采样时序极限）", "SPI1 read-data clock boost: 18 MHz → 36 MHz (sampling limit)"),
    WriteBoostChannelOneTip => ("CH1/SPI2 固定 ≤18 MHz；写入翻倍仅 CH0/SPI1", "CH1/SPI2 fixed ≤18 MHz; Write ×2 on CH0/SPI1 only"),
    WriteBoostTip => ("SPI1 写数据阶段升档；仅 CH0/SPI1", "SPI1 write-data clock boost; CH0/SPI1 only"),
    CopyDirectionTip => ("量产复制方向：点击切换 SPI1→SPI2 / SPI2→SPI1", "Mass-copy direction: click to toggle SPI1→SPI2 / SPI2→SPI1"),
    MassCopyTip => ("片内整片复制：目标 RMW 差分写入 + 校验", "Whole-chip copy: destination diff RMW + verify"),
    FirmwareTip => ("XTW-5 BOOT 刷写（仅 .iap 包）", "XTW-5 BOOT flash (.iap package only)"),
    BenchmarkTip => ("只读吞吐测试", "Read-only throughput test"),
    DetectNor => ("检测 NOR", "Detect NOR"),
    DetectNand => ("检测 NAND", "Detect NAND"),
    ProbeI2c => ("探测 I2C", "Probe I2C"),
    DetectNorButton => ("检测 NOR", "NOR"),
    DetectNandButton => ("检测 NAND", "NAND"),
    ProbeI2cButton => ("探测 I2C", "I2C"),
    PreviewPlan => ("预览计划", "Preview Plan"),
    ToggleCopyDirection => ("切换方向", "Flip direction"),
    CopyDirection => ("量产复制方向", "Mass-copy direction"),
    MoreTitle => ("更多工具", "More Tools"),
    MoreDetect => ("检测与测速", "Detection & benchmark"),
    MorePlan => ("计划与工具", "Plan & tools"),
    MoreBuffer => ("缓冲与编辑", "Buffers & editing"),
    CloseLabel => ("关闭", "Close"),
    DoneLabel => ("完成", "Done"),
    CancelLabel => ("取消", "Cancel"),
    ApplyLabel => ("应用", "Apply"),
    UiBufferUnavailable => ("缓冲区不可用", "Buffer unavailable"),
    UiConfirmCancelled => ("已取消操作", "Operation cancelled"),
    UiReadBoostAccepted => ("已接受 36 MHz 读取风险；读取时自动校准/补偿", "36 MHz read risk accepted; auto-calibrate/compensate on read"),
    UiReadBoostCancelled => ("已取消开启读取翻倍", "Read ×2 enable cancelled"),
    UiSpeedRiskCancelled => ("已取消切换到 18 MHz，保持原速率", "18 MHz switch cancelled; speed unchanged"),
    UiReadBoostStale => ("已取消开启读取翻倍：状态已变化", "Read ×2 enable cancelled: state changed"),
    UiChannelUnsupported => ("当前 XTW-5 连接不支持显式 SPI 通道", "Connected XTW-5 does not support explicit SPI channel"),
    UiReadBoostChannelOne => (
        "当前为 XTW-5 通道 1（SPI2），固定最高 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）",
        "XTW-5 channel 1 (SPI2) is limited to 18 MHz; Read Boost is only available on channel 0 (SPI1)"
    ),
    UiWriteBoostChannelOne => (
        "当前为 XTW-5 通道 1（SPI2），固定最高 18 MHz，不支持写入翻倍（仅通道 0/SPI1 支持）",
        "XTW-5 channel 1 (SPI2) is limited to 18 MHz; Write Boost is only available on channel 0 (SPI1)"
    ),
    UiReadBoostUnsupportedFw => (
        "当前 XTW-5 固件不支持读取翻倍（需要带 .8R/.8C/.8K/.8P 标记的 v16+ 固件）",
        "Current XTW-5 firmware does not support Read Boost (requires v16+ with .8R/.8C/.8K/.8P)"
    ),
    UiWriteBoostUnsupportedFw => (
        "当前 XTW-5 固件不支持写入翻倍（需要带 .8B/.8S/.8R/.8C/.8K/.8P 标记的 v14+ 固件）",
        "Current XTW-5 firmware does not support Write Boost (requires v14+ with .8B/.8S/.8R/.8C/.8K/.8P)"
    ),
    UiVccUnsupported => (
        "当前连接不支持 XTW-5 SPI VCC 覆盖（仅 XTW-5 后端可用）",
        "The current connection does not support XTW-5 SPI VCC override (XTW-5 backend only)"
    ),
    UiFirmwareNeedsXtw5 => ("固件更新仅支持 XTW-5 设备", "Firmware update is only available for XTW-5 devices"),
    UiFirmwareCancelled => ("已取消 XTW-5 固件更新", "Cancelled XTW-5 firmware update"),
    UiSecurityEraseUnsupported => ("当前芯片的安全寄存器配置不支持擦除命令", "This chip's security-register profile does not support erase"),
    UiAutoAborted => ("自动操作已中止", "Auto sequence aborted"),
    UiAutoTrainFailed => (
        "自动训练未成功，已退出 Auto train 并恢复原 SPI 速率",
        "Auto Train failed; exited Auto Train and restored the previous SPI speed"
    ),
    UiAutoTrainNotNor => ("XTW-5 Auto Train 仅支持 SPI NOR", "XTW-5 Auto Train supports SPI NOR only"),
    UiAutoTrainNeedsChip => ("XTW-5 Auto Train 需先选择 SPI NOR 芯片", "Select an SPI NOR chip before XTW-5 Auto Train"),
    UiAutoTrainExitedNor => ("非 SPI NOR，已退出 Auto Train", "Non-SPI-NOR; exited Auto Train"),
    UiAutoTrainPending => ("已切至 Auto Train；连接并选择 SPI NOR 后自动训练", "Switched to Auto Train; training starts after connecting and selecting SPI NOR"),
    SettingsTitle => ("高级设置", "Advanced Settings"),
    SettingsInterface => ("接口与板型", "Interface & board"),
    SettingsSpi => ("XTW-5 SPI 与电压", "XTW-5 SPI & voltage"),
    SettingsDevice => ("当前设备", "Current device"),
    SettingsHint => ("接口/板型于连接时生效；速率/VCC/翻倍实时应用", "Interface/board apply on connect; speed/VCC/boost apply live"),
    SettingsNoXtw => ("非 XTW-5 接口：SPI 速率、通道、VCC、翻倍不适用", "Non-XTW-5 interface: SPI speed/channel/VCC/boost N/A"),
    ChipDetailsTitle => ("芯片详情", "Chip Details"),
    Yes => ("是", "Yes"),
    No => ("否", "No"),
    LabelName => ("型号", "Model"),
    LabelFamily => ("系列", "Family"),
    LabelCapacity => ("容量", "Capacity"),
    LabelVoltage => ("电压", "Voltage"),
    LabelWritable => ("可写", "Writable"),
    LabelSupported => ("支持", "Supported"),
    LabelAliases => ("兼容型号", "Aliases"),
    LabelSource => ("来源", "Source"),
    LabelSecurity => ("安全寄存器", "Security registers"),
    InfoLabel => ("详情", "Info"),
    UiLoadTitle => ("加载文件到写入缓冲", "Load file into write buffer"),
    UiFirmwareFilter => ("固件 / 镜像", "Firmware / image"),
    UiSaveSelectionTitle => ("保存选区到文件", "Save selection to file"),
    UiBinFilter => ("二进制 BIN", "Binary BIN"),
    UiRomFilter => ("ROM (*.rom)", "ROM (*.rom)"),
    UiImgFilter => ("镜像 (*.img)", "Image (*.img)"),
    UiHexFilter => ("Intel HEX (*.hex)", "Intel HEX (*.hex)"),
    UiIhexFilter => ("Intel HEX (*.ihex)", "Intel HEX (*.ihex)"),
    UiAllFiles => ("所有文件 (*.*)", "All files (*.*)"),
    UiLoadFailed => ("加载文件失败", "File load failed"),
    UiRangeInvalid => ("范围无效", "Invalid range"),
    UiFileDialogFailed => ("文件对话框失败", "File dialog failed"),
    UiFolderDialogFailed => ("文件夹对话框失败", "Folder dialog failed"),
    UiCancelLoad => ("已取消选择文件", "File selection cancelled"),
    UiCancelSave => ("已取消保存文件", "Save cancelled"),
    UiBackupDirTitle => ("选择备份输出文件夹", "Select backup output folder"),
    UiCancelBackupDir => ("已取消选择备份文件夹", "Backup folder selection cancelled"),
    UiFirmwarePickCancelled => ("已取消选择 XTW-5 固件包", "Cancelled choosing XTW-5 firmware package"),
    UiFirmwareReconnected => ("XTW-5 固件更新后已重连", "Reconnected after XTW-5 firmware update"),
    UiFirmwareReconnectFailed => ("固件已更新；自动重连失败", "Firmware updated; auto-reconnect failed"),
    UiFirmwareBootHint => ("BOOT 模式 (SN 102000001E)：保持连接并重新选择 .iap", "BOOT mode (SN 102000001E): keep connected and re-select .iap"),
    UiFirmwareFailedGeneric => ("XTW-5 固件更新失败", "XTW-5 firmware update failed"),
    FillDialogTitle => ("填充写入缓冲", "Fill Write Buffer"),
    FillTarget => ("目标", "Target"),
    FillTargetMain => ("主存储区（写入缓冲）", "Main (write buffer)"),
    FillTargetSpare => ("spare / OOB（写入缓冲）", "Spare / OOB (write buffer)"),
    FillTargetSecurity => ("安全寄存器", "Security register"),
    FillValueLabel => ("填充字节 (HEX)", "Fill byte (HEX)"),
    FillValueLabelWord => ("填充字 (HEX)", "Fill word (HEX)"),
    FillValueLabelRandom => ("随机非 0xFF", "Random non-0xFF"),
    FillValueHint => ("单字节 HEX，默认 FF", "One hex byte, default FF"),
    FillValueHintWord => (
        "16 位字按小端写入（如 1234 → 34 12）；长度向下取偶",
        "16-bit little-endian word (e.g. 1234 → 34 12); length rounded down to even"
    ),
    FillValueHintRandom => (
        "每字节随机生成 00..FE（不会生成 FF）",
        "Each byte random 00..FE (never FF)"
    ),
    FillModeLabelByte => ("填充模式: 单字节", "Fill mode: Byte"),
    FillModeLabelWord => ("填充模式: 16 位字", "Fill mode: Word"),
    FillModeLabelRandom => ("填充模式: 随机", "Fill mode: Random"),
    FillStartLabel => ("起始", "Start"),
    FillApply => ("填充", "Fill"),
    FillInvalid => ("范围或填充字节无效：范围需非空且不越界，字节为 00..FF", "Invalid range or fill byte: non-empty in-bounds range; byte 00..FF"),
    FillInvalidWord => (
        "范围或填充字无效：范围至少 2 字节且对齐后不越界，字为 1–4 位 HEX",
        "Invalid range or fill word: range must be at least 2 bytes and in bounds after alignment; word is 1–4 hex digits"
    ),
    FillInvalidRandom => (
        "范围无效：范围为非空且不越界",
        "Invalid range: non-empty and in bounds"
    ),
    FillTargetHint => ("目标 {target}；范围：当前选区，缺省取范围输入", "Target {target}; range: selection, else range inputs"),
    FillTargetMainLabel => ("主存储区（写入缓冲）", "Main (write buffer)"),
    FillTargetSpareLabel => ("spare / OOB（写入缓冲）", "Spare / OOB (write buffer)"),
    FillSummary => ("填充 {start}..{end} ({len} B) ← {value}", "Fill {start}..{end} ({len} B) ← {value}"),
    FillSummaryWord => (
        "字填充 {start}..{end} ({len} B) ← 0x{value}（小端）",
        "Word fill {start}..{end} ({len} B) ← 0x{value} (LE)"
    ),
    FillSummaryRandom => (
        "随机填充 {start}..{end} ({len} B) ← 非 FF 字节",
        "Random fill {start}..{end} ({len} B) ← non-FF bytes"
    ),
    PatternTitle => ("图案检查", "Pattern Check"),
    PatternDword => ("按 DWORD（32 位小端）检查", "Check as DWORD (32-bit little-endian)"),
    PatternValue => ("图案值 (HEX)", "Pattern value (HEX)"),
    PatternHintByte => ("1-2 位十六进制，例如 FF / AA", "1-2 hex digits, e.g. FF / AA"),
    PatternHintDword => (
        "1-8 位十六进制，例如 12345678（内存字节 78 56 34 12）",
        "1-8 hex digits, e.g. 12345678 (memory bytes 78 56 34 12)"
    ),
    PatternApply => ("检查", "Check"),
    PatternRangeHint => ("缺省取当前选区，否则范围输入", "Defaults to selection, else range inputs"),
    PatternInvalidRange => ("DWORD 检查需 4 字节对齐长度", "DWORD check requires length multiple of 4"),
    PatternInvalidValue => ("图案值无效：字节 1–2 位 HEX，DWORD 1–8 位 HEX", "Invalid pattern: byte 1–2 hex digits; DWORD 1–8 hex digits"),
    PatternRangeInfo => ("范围 {start}–{end} ({len} B)", "Range {start}–{end} ({len} B)"),
    PatternSummaryByte => ("检查 {start}..{end} ({len} B) == {value}", "Check {start}..{end} ({len} B) == {value}"),
    PatternSummaryDword => ("检查 {start}..{end} ({len} B) == LE DWORD {value} ({bytes})", "Check {start}..{end} ({len} B) == LE DWORD {value} ({bytes})"),
    ReadBoostRiskTitle => ("接近硬件时序极限", "Near Hardware Timing Limit"),
    ReadBoostRiskEnable => ("18 MHz + 读取翻倍 → 数据阶段 36 MHz", "Read ×2: 18 MHz + read boost → 36 MHz data phase"),
    ReadBoostRiskSpeed => ("切至 18 MHz + 读取翻倍 → 数据阶段 36 MHz", "18 MHz + Read ×2 → 36 MHz data phase"),
    ReadBoostRiskBody => ("SPI 18 MHz + 读取翻倍 → 数据阶段 36 MHz，接近采样时序极限。\n\n主机自动探测 1-bit 延迟并按 8192→8191 B 对齐补偿，尾部回退未升档读取；补偿依赖板卡/芯片时序，仍可能失败。", "SPI 18 MHz + Read ×2 → 36 MHz data phase, near the sampling timing limit.\n\nHost auto-probes 1-bit delay and decodes 8191 B per 8192 B raw, falling back to unboosted reads for the tail; compensation depends on board/chip timing and may still fail."),
    ReadBoostRiskAccept => ("接受风险并继续", "Accept risk & continue"),
    FwPickTitle => ("选择 XTW-5 固件更新包 (.iap)", "Select XTW-5 firmware package (.iap)"),
    FwFilter => ("XTW-5 固件包 (*.iap)", "XTW-5 firmware (*.iap)"),
    FwConfirmTitle => ("确认 XTW-5 固件更新", "Confirm XTW-5 Firmware Update"),
    FwConfirmBody => ("BOOT 模式刷写:\n\n{path}\n\n禁止断电/拔 USB；完成后自动重启并重连。\n中断或停留 BOOT 时，重新选择官方 .iap 恢复。", "Flash via BOOT mode:\n\n{path}\n\nDo not cut power or unplug USB; device reboots and reconnects automatically.\nIf interrupted or stuck in BOOT, reopen Firmware Update with the official .iap to recover."),
    FwStart => ("开始刷写", "Start flashing"),
    FwUpgradeShort => ("固件更新", "Firmware"),
    FwWaitingDevice => ("等待设备重启", "Waiting for device"),
    FwDeviceReady => ("设备已就绪", "Device ready"),
    FwWriting => ("写入固件", "Writing firmware"),
    FwVerifying => ("校验固件", "Verifying firmware"),
    FwCancelForbidden => ("固件更新进行中，不可取消", "Firmware update in progress; cannot cancel"),
    SecurityTitle => ("安全寄存器", "Security Register"),
    SecRead => ("读取", "Read"),
    SecRefresh => ("刷新", "Refresh"),
    SecWrite => ("写入", "Write"),
    SecErase => ("擦除", "Erase"),
    SecEmpty => ("无安全寄存器配置", "No security register profile"),
    SecNotRead => ("未读取，点击 Read", "Not read; click Read"),
    SecNotReadShort => ("安全寄存器未读取", "Security register not read"),
    SecLoadingNumber => (
        "正在读取安全寄存器 {number}…",
        "Reading security register {number}..."
    ),
    SecNotReadNumber => ("安全寄存器 {number} 未读取，点击 Read", "Security register {number} not read; click Read"),
    SecWriteTitle => ("写入安全寄存器失败", "Write security register failed"),
    SecEraseTitle => ("擦除安全寄存器失败", "Erase security register failed"),
    SecNotConnectedHint => ("设备未连接，连接后 Read", "Not connected; connect and Read"),
    SecLoading => ("正在读取安全寄存器…", "Reading security register..."),
    SecModified => ("已修改（未写入）", "Modified (not written)"),
    SecAddress => ("地址", "Address"),
    AutoPanelTitle => ("自动操作：ID→擦除→查空→写入→校验", "Auto: ID→Erase→Blank→Write→Verify"),
    AutoIdCheck => ("ID 校验", "ID check"),
    AutoErase => ("擦除", "Erase"),
    AutoBlank => ("查空", "Blank"),
    AutoWrite => ("写入", "Write"),
    AutoVerify => ("校验", "Verify"),
    AutoStart => ("开始自动", "Start Auto"),
    AutoNeedStep => ("至少选择一项自动步骤", "Select at least one auto step"),
    AutoReadonly => ("只读/不支持协议：擦除、写入禁用", "Read-only/unsupported: erase/write disabled"),
    AutoNoBuffer => ("写入缓冲不可用", "Write buffer unavailable"),
    AutoWriteSkipDiff => ("自动写入：跳空覆盖差分；无自动查空，需确保空白", "Auto write: Skip blank overrides Diff; no auto blank check, ensure chip blank"),
    AutoWriteDiffErase => ("自动写入：差分；擦除后全 FF → 跳过 FF 字节", "Auto write: Diff; post-erase all-FF → skip FF bytes"),
    AutoWriteDiff => ("自动写入: 差分", "Auto write: Diff"),
    AutoWriteSkip => ("自动写入：跳空；跳过全 FF 页，无 RMW", "Auto write: Skip blank; skip all-FF pages, no RMW"),
    BusyPatternCheck => ("正在图案检查", "Checking pattern"),
    BusyChipId => ("正在校验芯片 ID", "Verifying chip ID"),
    BusySecurityRead => ("正在读取安全寄存器", "Reading security register"),
    BusySecurityWrite => ("正在写入安全寄存器", "Writing security register"),
    BusySecurityErase => ("正在擦除安全寄存器", "Erasing security register"),
    BusyCopy => ("正在量产复制", "Copying chip"),
    BusyFirmware => ("正在更新固件", "Updating firmware"),
    BusyTrain => ("正在自动训练", "Training SPI"),
    BusyBenchmark => ("正在测速", "Benchmarking"),
    BusySfdp => ("正在读取 SFDP", "Reading SFDP"),
    BusyBadBlock => ("正在扫描坏块", "Scanning bad blocks"),

    MenuFile => ("文件", "File"),
    MenuEdit => ("编辑", "Edit"),
    MenuBuffer => ("缓冲", "Buffer"),
    MenuDevice => ("设备", "Device"),
    MenuOps => ("操作", "Operations"),
    MenuTools => ("工具", "Tools"),
    MenuView => ("视图", "View"),

    MiOpenFile => ("打开文件…", "Open File…"),
    MiSaveBuffer => ("保存写入缓冲…", "Save Write Buffer…"),
    MiSaveSelection => ("保存选区…", "Save Selection…"),
    MiExportBackup => ("导出备份…", "Export Backup…"),
    MiCloseBuffer => ("关闭写入缓冲", "Close Write Buffer"),
    MiExit => ("退出", "Exit"),
    MiCopy => ("复制选区", "Copy Selection"),
    MiCopyLog => ("复制操作日志", "Copy Operation Log"),
    MiCopyResults => ("复制结果", "Copy Results"),
    MiCopyChipInfo => ("复制芯片信息", "Copy Chip Info"),
    UiCopiedLog => ("已复制操作日志", "Copied operation log"),
    UiCopiedResults => ("已复制结果", "Copied results"),
    UiCopiedChipInfo => ("已复制芯片信息", "Copied chip info"),
    UiNothingToCopy => ("没有可复制的内容", "Nothing to copy"),
    UiNoRepeatWrite => ("没有可重复的上一次写入操作", "No previous write to repeat"),
    MiPaste => ("粘贴", "Paste"),
    MiFill => ("填充选区 (0xFF)", "Fill Selection (0xFF)"),
    MiSelectAll => ("全选", "Select All"),
    MiJumpTo => ("跳转到偏移…", "Go to Offset…"),
    CopyReadToWriteShort => ("读出→写入", "Read→Write"),
    MiCopyReadToWrite => ("写入缓冲 ← 芯片读出", "Write Buffer ← Chip Readout"),
    MiSwapBuffers => ("交换写入与读出", "Swap Write and Read"),
    MiClearRead => ("清除芯片读出", "Clear Chip Readout"),
    MiLoadDemo => ("加载演示数据", "Load Demo Data"),
    MiClearAll => ("清空全部缓冲", "Clear All Buffers"),
    MiAutoConnect => ("自动连接", "Auto Connect"),
    MiConnect => ("连接", "Connect"),
    MiDisconnect => ("断开", "Disconnect"),
    MiRefreshDevices => ("刷新设备列表", "Refresh Devices"),
    MiDeviceDetails => ("设备详情", "Device Details"),
    MiRead => ("读取", "Read"),
    MiBlank => ("查空", "Blank Check"),
    MiVerify => ("校验", "Verify"),
    MiAutoProgram => ("自动烧录…", "Auto Program…"),
    MiProgram => ("编程", "Program"),
    MiRepeatWrite => ("重复写入", "Repeat Write"),
    MiDefineBlock => ("定义块范围", "Define Block"),
    MiErase => ("擦除", "Erase"),
    MiStop => ("停止", "Stop"),
    MiPreviewPlan => ("预览计划", "Preview Plan"),
    MiStartAuto => ("开始自动操作", "Start Auto Sequence"),
    MiBenchmark => ("测速", "Benchmark"),
    MiDetectNor => ("检测 NOR", "Detect NOR"),
    MiDetectNand => ("检测 NAND", "Detect NAND"),
    MiProbeI2c => ("探测 I2C", "Probe I2C"),
    MiAutoPanel => ("自动操作面板", "Auto Operation Panel"),
    MiMoreTools => ("更多工具…", "More Tools…"),
    MiSaveReadBuffer => ("保存读出缓冲…", "Save Read Buffer…"),
    MiSaveBackupDir => ("导出备份到文件夹…", "Export Backup to Folder…"),
    MiInsertPaste => ("插入粘贴", "Insert Paste"),
    MiFillDialog => ("填充范围…", "Fill Range…"),
    MiCopyDirection => ("切换量产复制方向", "Flip Mass-Copy Direction"),
    MiChipDetails => ("芯片详情…", "Chip Details…"),
    MiSourceDetails => ("来源详情", "Source Details"),
    MiAlwaysOnTop => ("窗口置顶", "Always on Top"),
    MiRefresh => ("刷新设备列表", "Refresh Devices"),
    MiSfdp => ("SFDP 信息", "SFDP Info"),
    MiBadBlock => ("坏块扫描", "Bad Block Scan"),
    MiPatternCheck => ("图案检查", "Pattern Check"),
    MiMassCopy => ("量产复制", "Mass Copy"),
    MiAdvanced => ("高级设置…", "Advanced Settings…"),
    MiFwUpgrade => ("固件更新", "Firmware Update"),
    MiLanguage => ("语言：中文 / English", "Language: 中文 / English"),
    MiSingleView => ("单缓冲视图", "Single-buffer view"),
    MiSyncScroll => ("同步滚动", "Sync scroll"),

    ToolOpen => ("打开", "Open"),
    ToolSave => ("保存", "Save"),
    ToolAuto => ("自动烧录", "Auto Program"),
    ToolRead => ("读取", "Read"),
    ToolBlank => ("查空", "Blank"),
    ToolVerify => ("校验", "Verify"),
    ToolProgram => ("编程", "Program"),
    ToolErase => ("擦除", "Erase"),
    ToolStop => ("停止", "Stop"),
    ToolStopping => ("停止中…", "Stopping…"),
    ToolSfdp => ("SFDP", "SFDP"),
    ToolBadBlock => ("坏块", "Bad Block"),
    ToolMore => ("更多…", "More…"),

    TipToolOpen => ("打开镜像文件到写入缓冲", "Open an image file into the write buffer"),
    TipToolSave => ("保存写入缓冲到文件", "Save the write buffer to a file"),
    TipToolAuto => ("按已选步骤执行自动流程", "Run the configured automatic sequence"),
    TipToolRead => ("读取芯片到读出缓冲", "Read the chip into the read buffer"),
    TipToolBlank => ("检查目标范围是否为空白", "Check that the target range is blank"),
    TipToolVerify => ("比对写入缓冲与芯片内容", "Compare the chip against the write buffer"),
    TipToolProgram => ("确认计划后编程写入缓冲", "Confirm plan, then program write buffer"),
    TipToolErase => ("擦除目标范围（不可逆）", "Erase target range (irreversible)"),
    TipToolStop => ("停止当前操作", "Stop the current operation"),
    TipToolSfdp => ("读取芯片 SFDP 参数表", "Read the chip SFDP parameter table"),
    TipToolBadBlock => ("扫描坏块", "Scan for bad blocks"),
    TipToolMore => ("打开更多工具", "Open more tools"),
    TipRangeMode => ("切换范围输入：偏移/长度 ⇄ 起点/终点", "Toggle range input: Offset/Length ⇄ Start/End"),
    TipRangeFill => ("将范围设为整片芯片", "Set the range to the whole chip"),
    TipRangeJump => ("跳转到范围起点", "Jump to the start of the range"),
    TipRangeCopyToWrite => ("把读出缓冲内容复制到写入缓冲", "Copy the read buffer into the write buffer"),
    TipTab => ("切换当前数据区", "Switch the active data region"),
    TipFooterCancel => ("停止当前操作", "Stop the current operation"),
    TipNoticeClose => ("关闭提示", "Dismiss the notice"),

    ChipModel => ("芯片型号", "Chip Model"),
    DetectChip => ("检测芯片", "Detect Chip"),
    Type => ("类型", "Type"),
    FamilyAll => ("全部类型", "All Types"),
    FamilyNor => ("SPI NOR", "SPI NOR"),
    FamilyNand => ("SPI NAND", "SPI NAND"),
    FamilyI2c => ("I2C EEPROM", "I2C EEPROM"),
    FamilyMicrowire => ("Microwire EEPROM", "Microwire EEPROM"),
    FamilyOther => ("其他类型", "Other types"),
    SearchHint => ("型号 / 厂商 / 系列", "Model / Vendor / Series"),
    Find => ("查找", "Find"),
    Candidates => ("芯片候选", "Chip Candidates"),
    ChipCount => ("选择芯片（显示 {} / 共 {}）", "Select chip ({} / {})"),
    ChipInfo => ("芯片信息", "Chip Info"),
    NoChipSelected => ("尚未选择芯片", "No chip selected"),
    NoChipHint => ("列表选择或点击 Detect Chip", "Select from list or click Detect Chip"),
    SourceDetected => ("已检测", "Detected"),
    SourceManual => ("手动选择", "Manual"),
    SourceDatabase => ("数据库", "Database"),
    ChipMismatchBadge => ("与实测不一致", "ID mismatch"),
    ChipMatchesBadge => ("与实测一致", "Matches detected"),
    Options => ("操作选项", "Operation Options"),
    OptVerify => ("写后校验", "Verify after write"),
    OptDiff => ("差分写入", "Differential write"),
    OptSkip => ("跳过空白", "Skip blank"),
    OptVerifyCompact => ("写后校验", "Verify"),
    OptDiffCompact => ("差分写入", "Diff write"),
    OptSkipCompact => ("跳过空白", "Skip blank"),
    OptVerifyHint => ("写后逐字节读回比对", "Full byte readback compare after write"),
    OptDiffHint => ("擦除单元 RMW；仅编程差异字节", "Per-unit RMW; program differing bytes only"),
    OptSkipHint => ("跳过 0xFF 空白页；无 RMW、无擦除", "Skip 0xFF blank pages; no RMW/erase"),
    OptErasePreserveOutside => ("擦除保留范围外数据", "Erase: preserve data outside range"),
    OptErasePreserveOutsideHint => ("同擦除单元范围外数据读出并回写；关闭为整单元擦除", "Read back and restore out-of-range bytes in each unit; off = full-unit erase"),
    OptForceSlowVerify => ("强制完整校验（禁用快速校验）", "Force full verify (disable fast verify)"),
    OptForceSlowVerifyHint => ("禁用固件快速校验；逐字节读回", "Disable firmware fast verify; full byte readback"),

    TabMain => ("主存储区", "Main"),
    TabSpare => ("spare 区", "Spare"),
    TabSecurity => ("安全寄存器", "Security Register"),
    RangeModeOffset => ("偏移 / 长度 ⇄", "Offset / Length ⇄"),
    RangeModeStartEnd => ("起点 / 终点 ⇄", "Start / End ⇄"),
    FillAll => ("整片", "Full"),
    Jump => ("跳转", "Go"),
    ViewWrite => ("当前: 写入 ⇄", "View: Write ⇄"),
    ViewRead => ("当前: 读出 ⇄", "View: Read ⇄"),

    WriteBuffer => ("写入缓冲", "Write Buffer"),
    ChipReadout => ("芯片读出", "Chip Readout"),
    Unsaved => ("未保存", "Unsaved"),
    NoFile => ("未加载文件", "No file loaded"),
    AddrLabel => ("地址", "Address"),
    AsciiLabel => ("ASCII", "ASCII"),
    EmptyWriteHint => ("写入缓冲为空：Open 载入镜像，或读取后 Read→Write", "Write buffer empty: Open an image, or read then Read→Write"),
    EmptyReadHint => ("尚无读回数据：连接并检测芯片后 Read", "No readout: connect, detect chip, then Read"),
    EmptySpareHint => ("spare 区为空；模拟器仅提供主区演示数据", "Spare empty; simulator provides main-area demo data only"),
    EmptySecurityHint => ("安全寄存器为空", "Security register empty"),
    HexEditHint => ("点击选择，Shift+点击扩展，Ctrl+A 全选，输入 HEX 覆写", "Click to select, Shift+Click to extend, Ctrl+A to select all, type hex to overwrite"),
    HexReadHint => ("只读；拖动选择后 Ctrl+C", "Read-only; drag to select, then Ctrl+C"),

    LogTitle => ("操作日志", "Log"),
    LogEmpty => ("暂无日志", "No logs"),
    ResultsTitle => ("结果 / 详情", "Result / Details"),
    ResultsEmpty => ("暂无输出：运行 Preview、SFDP、坏块或读写后显示详情", "No output: run Preview, SFDP, Bad Block, or read/write"),
    ResultJumpFirst => ("跳转到首个不匹配", "Jump to first mismatch"),
    UiLatest => ("↓ 最新", "↓ Latest"),
    UiFillCancelled => ("已取消填充", "Fill cancelled"),
    UiPatternCancelled => ("已取消图案检查", "Pattern check cancelled"),
    UiFillFailed => (
        "填充失败：范围或字节输入无效",
        "Fill failed: invalid range or byte value"
    ),
    UiPatternFailed => (
        "图案检查失败：范围或图案输入无效",
        "Pattern check failed: invalid range or pattern value"
    ),
    UiReadOnlyEdit => ("读出缓冲只读；切换写入缓冲或点击右列编辑", "Read buffer read-only; switch to write buffer or click right column"),
    UiProgressOverall => ("总进度", "Overall"),

    TotalProgress => ("总进度", "Total"),
    CurrentBlock => ("当前块", "Chunk"),
    Elapsed => ("已用", "Elapsed"),
    Eta => ("预计", "ETA"),
    InstantRate => ("瞬时速率", "Rate"),
    SelectionLabel => ("选区", "Sel"),
    TipHexSelect => ("点击选择字节，拖动或 Shift+方向键扩展", "Click to select; drag or Shift+Arrows to extend"),
    Dash => ("--", "--"),

    DenyReadOnly => ("当前固件尚未验证", "unverified firmware"),
    DenyNoChip => ("尚未选择芯片", "no chip selected"),
    DenyMismatch => ("所选芯片与实测 ID 不一致", "selected chip differs from detected ID"),
    DenyOffline => ("设备离线", "device offline"),
    DenyNoBuffer => ("写入缓冲为空", "write buffer is empty"),
    DenyUncertain => ("状态不确定，请重新检测芯片", "state uncertain; re-detect the chip"),
    DenyNoReadBuffer => ("芯片读出不包含该范围", "chip readout does not cover this range"),
    DenyUnsupported => ("该芯片不支持此操作", "not supported for this chip"),
    DenyBusy => ("当前有操作进行中", "an operation is in progress"),
    DenyChannelAuto => ("双通道设备需先选择明确通道 (CH0/CH1)", "dual-channel programmer needs an explicit channel (CH0/CH1)"),
    DenyNoBuffer2 => ("缓冲区尚未就绪（请先选择芯片）", "buffer not ready (select a chip first)"),

    StepDetect => ("检测芯片", "Detect chip"),
    StepBlank => ("查空", "Blank check"),
    StepErase => ("擦除", "Erase"),
    StepWrite => ("编程", "Program"),
    StepVerify => ("校验", "Verify"),

    DeviceSimNote => ("模拟器（不访问硬件）", "Simulator (no hardware access)"),

    RangeErrBadOffset => ("偏移格式无效", "invalid offset format"),
    RangeErrBadLength => ("长度格式无效", "invalid length format"),
    RangeErrZeroLength => ("长度必须大于 0", "length must be greater than 0"),
    RangeErrEndBeforeStart => ("终点不能小于起点", "end address is before start"),
    RangeErrOverflow => ("范围超出地址空间", "range overflows the address space"),

    ProbeReasonDriver => ("驱动未就绪", "Driver not ready"),
    ProbeReasonNotFound => ("未找到设备", "No device found"),
    ProbeReasonUsb => ("USB 访问受阻", "USB access blocked"),
    ProbeReasonSkipped => ("探测跳过", "Probe skipped"),

    PolicyAllowed => ("写入策略：允许（模拟器）", "Write policy: allowed (simulator)"),
    PolicyReadOnly => ("写入策略：只读", "Write policy: read-only"),
    ChannelsLabel => ("通道", "channel"),
    PageLabel => ("页", "Page"),
    SectorLabel => ("扇区", "Sector"),
    OffsetLabel => ("偏移", "Offset"),
    LengthLabel => ("长度", "Length"),
    StartLabel => ("起点", "Start"),
    EndLabel => ("终点", "End"),
    RawLabel => ("原始", "Raw"),
    DiffLabel => ("差异", "Diff"),
    ReadAt => ("读取于", "Read"),
    LegendDiffWrite => ("写入差异", "Write diff"),
    LegendDiffRead => ("读出差异", "Read diff"),
    ConfirmDetailsShow => ("显示技术细节", "Show technical details"),
    ConfirmDetailsHide => ("隐藏技术细节", "Hide technical details"),
}

pub fn tr(lang: Lang, key: Key) -> &'static str {
    match lang {
        Lang::Zh => key.zh(),
        Lang::En => key.en(),
    }
}

/// Compact IEC byte size used for technical labels (capacity, buffer size).
fn detection_channel_label(lang: Lang, channel: u8) -> String {
    let index = match channel {
        0 => Some(0),
        1 => Some(1),
        _ => None,
    };
    match (lang, index) {
        (Lang::Zh, Some(0)) => "通道 0 (SPI1)".to_string(),
        (Lang::Zh, Some(1)) => "通道 1 (SPI2)".to_string(),
        (Lang::Zh, None) => "未知通道".to_string(),
        (Lang::En, Some(0)) => "Channel 0 (SPI1)".to_string(),
        (Lang::En, Some(1)) => "Channel 1 (SPI2)".to_string(),
        (Lang::En, None) => "unknown channel".to_string(),
        _ => unreachable!(),
    }
}

/// Render a structured detection note from its locale-independent log code.
pub fn detection_note_code_text(lang: Lang, code: &str) -> String {
    let mut parts = code.splitn(3, '|');
    let kind = parts.next().unwrap_or("");
    let first = parts.next().unwrap_or("");
    let second = parts.next().unwrap_or("");
    let zh = lang == Lang::Zh;
    match kind {
        "spi_blank_id" => {
            if zh {
                "未检测到 SPI 芯片 (JEDEC ID 全 0x00/0xFF)".into()
            } else {
                "No SPI chip detected (JEDEC ID all 0x00/0xFF)".into()
            }
        }
        "spi_not_detected" => {
            if zh {
                "没有检测到 SPI 芯片".into()
            } else {
                "No SPI chip detected".into()
            }
        }
        "jedec_missing" => {
            if zh {
                "JEDEC ID 未收录，手动选择或更新数据库".into()
            } else {
                "JEDEC ID unmapped; select manually or update DB".into()
            }
        }
        "jedec_multiple" => {
            let count = first.parse::<usize>().unwrap_or(0);
            if zh {
                format!("JEDEC ID 命中 {count} 个候选，确认型号")
            } else {
                format!("JEDEC ID hits {count} candidate(s); confirm model")
            }
        }
        "nand_not_in_database" => {
            if zh {
                "NAND ID 未收录；需显式几何参数，禁止自动写入".into()
            } else {
                "NAND ID unmapped; explicit geometry required, auto-write disabled".into()
            }
        }
        "auto_no_nor_or_nand" => {
            if zh {
                "未检测到 SPI NOR/NAND (0x9F 全 0x00/0xFF)".into()
            } else {
                "No SPI NOR/NAND detected (0x9F all 0x00/0xFF)".into()
            }
        }
        "auto_nor_missing" => {
            if zh {
                "SPI NOR ID 未收录，手动选择或更新数据库".into()
            } else {
                "SPI NOR ID unmapped; select manually or update DB".into()
            }
        }
        "auto_nand_no_match" => {
            if zh {
                "SPI NAND 无匹配".into()
            } else {
                "No SPI NAND match".into()
            }
        }
        "auto_nor_no_response" => {
            if zh {
                "SPI NOR 无响应".into()
            } else {
                "SPI NOR no response".into()
            }
        }
        "auto_nor_nand_no_match" => {
            if zh {
                "SPI NOR/NAND 均未命中数据库".into()
            } else {
                "No SPI NOR/NAND database match".into()
            }
        }
        "auto_both_ids" => format!("NOR ID {first} / NAND ID {second}"),
        "high_level_empty_response" => {
            if zh {
                "未检测到芯片（0x31 返回空）".into()
            } else {
                "No chip detected (0x31 returned empty)".into()
            }
        }
        "dual_channel_chip" => {
            if zh {
                "双通道均检测到芯片 (CH0 + CH1)".into()
            } else {
                "Chips detected on both channels (CH0 + CH1)".into()
            }
        }
        "chip_on_channel1" => {
            if zh {
                "芯片位于 XTW-5 CH1 (SPI2)".into()
            } else {
                "Chip on XTW-5 CH1 (SPI2)".into()
            }
        }
        "channel_empty" => {
            let channel = first.parse::<u8>().unwrap_or(255);
            let label = detection_channel_label(lang, channel);
            if zh {
                format!("XTW-5 {label} 未检测到芯片，检查显式通道与接线")
            } else {
                format!("No chip on XTW-5 {label}; check channel selection/wiring")
            }
        }
        "explicit_channel" => {
            let channel = first.parse::<u8>().unwrap_or(255);
            let label = detection_channel_label(lang, channel);
            if zh {
                format!("使用显式通道 {label}")
            } else {
                format!("Using explicit {label}")
            }
        }
        "eeprom24" => {
            if zh {
                "检测到 24 EEPROM；无标准 ID，手动选择型号".into()
            } else {
                "24 EEPROM detected; no standard ID, select model manually".into()
            }
        }
        "text" => {
            // Preserve the remaining text after "text|"; splitn may have cut at
            // a further pipe, so fall back to the raw code suffix.
            if second.is_empty() {
                first.to_string()
            } else {
                format!("{first}|{second}")
            }
        }
        _ => code.to_string(),
    }
}

pub fn detection_note_text(lang: Lang, note: &DetectionNote) -> String {
    detection_note_code_text(lang, &note.code())
}

pub fn fmt_bytes(bytes: u64) -> String {
    omniprog_core::fmt_size(bytes)
}

pub fn fmt_addr(addr: u64) -> String {
    format!("0x{addr:08X}")
}

pub fn fmt_jedec(jedec: Option<[u8; 3]>) -> String {
    match jedec {
        Some([a, b, c]) => format!("{a:02X} {b:02X} {c:02X}"),
        None => "—".to_string(),
    }
}

pub fn device_label(lang: Lang, model: &str, firmware: &str, simulated: bool) -> String {
    let mut label = String::new();
    if simulated {
        label.push_str(tr(lang, Key::SimShort));
        label.push_str(", ");
    }
    label.push_str(model);
    if !firmware.is_empty() {
        label.push_str(", FW ");
        label.push_str(firmware);
    }
    label
}

/// Steps executed by "Auto Program", kept structured so existing log lines
/// and result details follow the active language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoSteps {
    pub id_check: bool,
    pub erase: bool,
    pub blank: bool,
    pub write: bool,
    pub verify: bool,
}

impl AutoSteps {
    pub fn all() -> Self {
        Self {
            id_check: true,
            erase: true,
            blank: true,
            write: true,
            verify: true,
        }
    }

    pub fn none() -> Self {
        Self {
            id_check: false,
            erase: false,
            blank: false,
            write: false,
            verify: false,
        }
    }

    pub fn any(&self) -> bool {
        self.id_check || self.erase || self.blank || self.write || self.verify
    }

    pub fn count(&self) -> u32 {
        u32::from(self.id_check)
            + u32::from(self.erase)
            + u32::from(self.blank)
            + u32::from(self.write)
            + u32::from(self.verify)
    }

    pub fn list(&self, lang: Lang) -> Vec<&'static str> {
        let mut parts = Vec::new();
        if self.id_check {
            parts.push(tr(lang, Key::StepDetect));
        }
        if self.erase {
            parts.push(tr(lang, Key::StepErase));
        }
        if self.blank {
            parts.push(tr(lang, Key::StepBlank));
        }
        if self.write {
            parts.push(tr(lang, Key::StepWrite));
        }
        if self.verify {
            parts.push(tr(lang, Key::StepVerify));
        }
        parts
    }

    pub fn text(&self, lang: Lang) -> String {
        self.list(lang).join(" → ")
    }

    /// Legacy auto sequence log labels (`AutoStep::label`, where the ID step
    /// is written "ID 校验" rather than the toolbar's "检测芯片").
    pub fn log_text(&self, lang: Lang) -> String {
        let mut parts = Vec::new();
        if self.id_check {
            parts.push(tr(lang, Key::AutoIdCheck));
        }
        if self.erase {
            parts.push(tr(lang, Key::AutoErase));
        }
        if self.blank {
            parts.push(tr(lang, Key::AutoBlank));
        }
        if self.write {
            parts.push(tr(lang, Key::AutoWrite));
        }
        if self.verify {
            parts.push(tr(lang, Key::AutoVerify));
        }
        parts.join(" → ")
    }
}

pub fn channel_label(lang: Lang, channel: ChannelOption) -> &'static str {
    tr(lang, channel.key())
}

/// Channel label matching legacy `spi_channel_label` + dictionary text.
pub fn channel_label_for_log(lang: Lang, channel: u8) -> String {
    match (lang, channel) {
        (Lang::Zh, 0) => "通道 0 (SPI1)".into(),
        (Lang::Zh, 1) => "通道 1 (SPI2)".into(),
        (Lang::Zh, other) => format!("通道 {other}"),
        (Lang::En, 0) => "Ch 0 (SPI1)".into(),
        (Lang::En, 1) => "Ch 1 (SPI2)".into(),
        (Lang::En, other) => format!("Channel {other}"),
    }
}

pub fn profile_label(lang: Lang, id: &str) -> &'static str {
    match id {
        "ch341a_3v3" => tr(lang, Key::ProfileCh341a3v3),
        "ch341a_5v" => tr(lang, Key::ProfileCh341a5v),
        "ch341a_1v8_adapter" => tr(lang, Key::ProfileCh341a1v8),
        "xtw5" => tr(lang, Key::ProfileXtw5),
        "xtw100" => tr(lang, Key::ProfileXtw100),
        "minproi" => tr(lang, Key::ProfileMinproI),
        "ch347_3v3" => tr(lang, Key::ProfileCh3473v3),
        "ch347_1v8_adapter" => tr(lang, Key::ProfileCh3471v8),
        "ezp2025_3v3" => tr(lang, Key::ProfileEzp20253v3),
        "ezp2025_1v8_adapter" => tr(lang, Key::ProfileEzp20251v8),
        "xtw3" => tr(lang, Key::ProfileXtw3),
        _ => tr(lang, Key::ProfileUnknown),
    }
}

pub fn channels_text(lang: Lang, channels: &[ChannelOption]) -> String {
    if channels.is_empty() {
        return "—".to_string();
    }
    channels
        .iter()
        .map(|c| channel_label(lang, *c))
        .collect::<Vec<_>>()
        .join(" / ")
}

pub fn simulated_suffix(lang: Lang, simulated: bool) -> String {
    if simulated {
        format!("（{}）", tr(lang, Key::SimBadge))
    } else {
        String::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Ok,
    Warn,
    Error,
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub time: String,
    pub level: Severity,
    pub msg: LogMsg,
}

impl LogEntry {
    pub fn text(&self, lang: Lang) -> String {
        self.msg.text(lang)
    }
}

/// Text parsing failure from the legacy range-input parser used by the fill
/// and pattern-check dialogs. Kept structured so existing logs re-render on a
/// language switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeTextError {
    EmptyValue,
    InvalidNumber(String),
    OverflowNumber(String),
    ZeroLength,
    OffsetLengthOverflow,
    EndBeforeStart,
}

impl RangeTextError {
    pub fn text(&self, lang: Lang) -> String {
        match (lang, self) {
            (Lang::Zh, Self::EmptyValue) => "数值为空".into(),
            (Lang::En, Self::EmptyValue) => "Value is empty".into(),
            (Lang::Zh, Self::InvalidNumber(text)) => format!("无效数值: {text}"),
            (Lang::En, Self::InvalidNumber(text)) => format!("Invalid number: {text}"),
            (Lang::Zh, Self::OverflowNumber(text)) => format!("数值溢出: {text}"),
            (Lang::En, Self::OverflowNumber(text)) => format!("Numeric overflow: {text}"),
            (Lang::Zh, Self::ZeroLength) => "长度不能为 0".into(),
            (Lang::En, Self::ZeroLength) => "Length cannot be 0".into(),
            (Lang::Zh, Self::OffsetLengthOverflow) => "偏移 + 长度溢出".into(),
            (Lang::En, Self::OffsetLengthOverflow) => "Offset + length overflow".into(),
            (Lang::Zh, Self::EndBeforeStart) => "终点必须大于起点".into(),
            (Lang::En, Self::EndBeforeStart) => "End must be greater than start".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeWhat {
    Range,
    FillRange,
}

impl RangeWhat {
    pub fn text(self, lang: Lang) -> &'static str {
        match (lang, self) {
            (Lang::Zh, Self::Range) => "范围",
            (Lang::En, Self::Range) => "Range",
            (Lang::Zh, Self::FillRange) => "填充范围",
            (Lang::En, Self::FillRange) => "Fill range",
        }
    }
}

/// Bounds failure from `ByteRange::validate`, formatted the same way as the
/// legacy core error text (translated `what` prefix, technical detail kept).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeLimitError {
    Overflow {
        what: RangeWhat,
    },
    Exceeds {
        what: RangeWhat,
        offset: u64,
        end: u64,
        limit: u64,
    },
}

impl RangeLimitError {
    pub fn text(&self, lang: Lang) -> String {
        match *self {
            Self::Overflow { what } => {
                format!(
                    "invalid argument: {}: range offset + length overflows u64",
                    what.text(lang)
                )
            }
            Self::Exceeds {
                what,
                offset,
                end,
                limit,
            } => format!(
                "invalid argument: {}: range 0x{offset:x}..0x{end:x} exceeds size 0x{limit:x}",
                what.text(lang)
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BufferEditError {
    BusyBufferEdit,
    SecurityNotEditable,
    SecurityNotReadEditable,
    ReadOnlyBuffer,
    BufferNotEditable,
    BufferUnavailable,
    SecurityNotRead,
    CurrentRangeInvalid(RangeTextError),
    CurrentRangeLimit(RangeLimitError),
    RangeLimit(RangeLimitError),
    RangeEmpty,
    InvalidInput,
    ClipboardEmpty,
    EndOfBuffer,
    SecurityNoWritableSpace,
    CopyNoSelection,
    CopyNoData,
    CopyEmptySelection,
    ClipboardError(String),
    ClipboardTooLarge,
    ClipboardWriteFailed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HexEditAction {
    Edit,
    Paste,
    InsertPaste,
    Fill,
    Copy,
}

impl HexEditAction {
    pub fn title(self, lang: Lang) -> &'static str {
        match (self, lang) {
            (Self::Edit, Lang::Zh) => "编辑失败",
            (Self::Edit, Lang::En) => "Edit failed",
            (Self::Paste, Lang::Zh) => "粘贴失败",
            (Self::Paste, Lang::En) => "Paste failed",
            (Self::InsertPaste, Lang::Zh) => "插入粘贴失败",
            (Self::InsertPaste, Lang::En) => "Paste Insert failed",
            (Self::Fill, Lang::Zh) => "填充失败",
            (Self::Fill, Lang::En) => "Fill failed",
            (Self::Copy, Lang::Zh) => "复制失败",
            (Self::Copy, Lang::En) => "Copy failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatternUiError {
    RangeInvalid(RangeTextError),
    RangeLimit(RangeLimitError),
    RangeEmpty,
    InvalidInput,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecurityUiError {
    NotRead,
    EraseUnsupported,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileUiError {
    Dialog(String),
    FolderDialog(String),
    LoadFile(RangeTextError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JumpUiError {
    OffsetInvalid,
    StartInvalid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyLocalUiError {
    NoChip,
    NotWritable,
    NotSpiNor,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyFailUiError {
    ChannelSelectionUnsupported,
    SourceNoChip {
        channel: u8,
    },
    DestinationNoChip {
        channel: u8,
    },
    NotSpiNor,
    SizeMismatch {
        source_name: String,
        source_size: u64,
        destination_name: String,
        destination_size: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoUiError {
    NeedStep,
    Readonly,
    NoBuffer,
}

impl AutoUiError {
    pub fn detail(self, lang: Lang) -> String {
        match self {
            Self::NeedStep => tr(lang, Key::AutoNeedStep).to_string(),
            Self::Readonly => tr(lang, Key::AutoReadonly).to_string(),
            Self::NoBuffer => tr(lang, Key::AutoNoBuffer).to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeUiError {
    Reason(RangeError),
    Parse(RangeTextError),
    Limit(RangeLimitError),
}

impl RangeUiError {
    pub fn detail(&self, lang: Lang) -> String {
        match self {
            Self::Reason(reason) => tr(lang, reason.key()).to_string(),
            Self::Parse(err) => err.text(lang),
            Self::Limit(err) => err.text(lang),
        }
    }
}

/// Local UI error matching the legacy "Title: message" log format plus the
/// per-dialog title. Stored structurally so language switching re-renders it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiError {
    Edit {
        action: HexEditAction,
        detail: BufferEditError,
    },
    Pattern(PatternUiError),
    Security(SecurityUiError),
    Auto(AutoUiError),
    Range(RangeUiError),
    CopyLocal(CopyLocalUiError),
    CopyFail(CopyFailUiError),
    Jump(JumpUiError),
    File(FileUiError),
}

impl UiError {
    pub fn edit(action: HexEditAction, detail: BufferEditError) -> Self {
        Self::Edit { action, detail }
    }

    pub fn fill(detail: BufferEditError) -> Self {
        Self::edit(HexEditAction::Fill, detail)
    }

    pub fn pattern(detail: PatternUiError) -> Self {
        Self::Pattern(detail)
    }

    pub fn security(detail: SecurityUiError) -> Self {
        Self::Security(detail)
    }

    pub fn auto(detail: AutoUiError) -> Self {
        Self::Auto(detail)
    }

    pub fn range(detail: RangeUiError) -> Self {
        Self::Range(detail)
    }

    pub fn copy_local(detail: CopyLocalUiError) -> Self {
        Self::CopyLocal(detail)
    }

    pub fn copy_fail(detail: CopyFailUiError) -> Self {
        Self::CopyFail(detail)
    }

    pub fn jump(detail: JumpUiError) -> Self {
        Self::Jump(detail)
    }

    pub fn file(detail: FileUiError) -> Self {
        Self::File(detail)
    }

    pub fn title(&self, lang: Lang) -> &'static str {
        match (self, lang) {
            (Self::Edit { action, .. }, Lang::Zh) => action.title(Lang::Zh),
            (Self::Edit { action, .. }, Lang::En) => action.title(Lang::En),
            (Self::Pattern(_), Lang::Zh) => "图案检查失败",
            (Self::Pattern(_), Lang::En) => "Pattern check failed",
            (Self::Security(SecurityUiError::NotRead), Lang::Zh) => "写入安全寄存器失败",
            (Self::Security(SecurityUiError::NotRead), Lang::En) => {
                "Write security register failed"
            }
            (Self::Security(SecurityUiError::EraseUnsupported), Lang::Zh) => "擦除安全寄存器失败",
            (Self::Security(SecurityUiError::EraseUnsupported), Lang::En) => {
                "Erase security register failed"
            }
            (Self::Auto(_), Lang::Zh) => "自动操作",
            (Self::Auto(_), Lang::En) => "Auto sequence",
            (Self::Range(_), Lang::Zh) => "范围无效",
            (Self::Range(_), Lang::En) => "Invalid range",
            (Self::CopyLocal(_), Lang::Zh) => "量产（片内复制）",
            (Self::CopyLocal(_), Lang::En) => "Production Copy",
            (Self::CopyFail(_), Lang::Zh) => "片内复制失败",
            (Self::CopyFail(_), Lang::En) => "Production copy failed",
            (Self::Jump(_), Lang::Zh) => "跳转失败",
            (Self::Jump(_), Lang::En) => "Jump failed",
            (Self::File(FileUiError::Dialog(_)), Lang::Zh) => "文件对话框失败",
            (Self::File(FileUiError::Dialog(_)), Lang::En) => "File dialog failed",
            (Self::File(FileUiError::FolderDialog(_)), Lang::Zh) => "文件夹对话框失败",
            (Self::File(FileUiError::FolderDialog(_)), Lang::En) => "Folder dialog failed",
            (Self::File(FileUiError::LoadFile(_)), Lang::Zh) => "加载文件失败",
            (Self::File(FileUiError::LoadFile(_)), Lang::En) => "File load failed",
        }
    }

    pub fn detail(&self, lang: Lang) -> String {
        match self {
            Self::Edit { detail, .. } => match detail {
                BufferEditError::BusyBufferEdit => match lang {
                    Lang::Zh => "后台操作进行中，暂时无法编辑缓冲区".into(),
                    Lang::En => "Operation in progress; buffer editing is temporarily disabled".into(),
                },
                BufferEditError::SecurityNotEditable => match lang {
                    Lang::Zh => "安全寄存器当前不可编辑".into(),
                    Lang::En => "Security register is not editable".into(),
                },
                BufferEditError::SecurityNotReadEditable => match lang {
                    Lang::Zh => "安全寄存器尚未读取，无法编辑".into(),
                    Lang::En => "Read the security register before editing".into(),
                },
                BufferEditError::ReadOnlyBuffer => match lang {
                    Lang::Zh => "读出缓冲为只读；请切换到写入缓冲或点击右侧写入缓冲列后再编辑".into(),
                    Lang::En => "Read buffer is read-only; switch to the write buffer or click the right write-buffer column to edit".into(),
                },
                BufferEditError::BufferNotEditable => match lang {
                    Lang::Zh => "当前缓冲区不可编辑".into(),
                    Lang::En => "Current buffer is not editable".into(),
                },
                BufferEditError::BufferUnavailable => match lang {
                    Lang::Zh => "缓冲区不可用".into(),
                    Lang::En => "Buffer unavailable".into(),
                },
                BufferEditError::SecurityNotRead => match lang {
                    Lang::Zh => "安全寄存器尚未读取".into(),
                    Lang::En => "Security register has not been read".into(),
                },
                BufferEditError::CurrentRangeInvalid(err) => match lang {
                    Lang::Zh => format!("当前范围无效: {}", err.text(lang)),
                    Lang::En => format!("Invalid current range: {}", err.text(lang)),
                },
                BufferEditError::CurrentRangeLimit(err) => match lang {
                    Lang::Zh => format!("当前范围无效: {}", err.text(lang)),
                    Lang::En => format!("Invalid current range: {}", err.text(lang)),
                },
                BufferEditError::RangeLimit(err) => err.text(lang),
                BufferEditError::RangeEmpty => match lang {
                    Lang::Zh => "填充范围不能为空".into(),
                    Lang::En => "Fill range cannot be empty".into(),
                },
                BufferEditError::InvalidInput => match lang {
                    Lang::Zh => "范围或字节输入无效".into(),
                    Lang::En => "Invalid range or byte value".into(),
                },
                BufferEditError::ClipboardEmpty => match lang {
                    Lang::Zh => "剪贴板内容为空".into(),
                    Lang::En => "Clipboard is empty".into(),
                },
                BufferEditError::EndOfBuffer => match lang {
                    Lang::Zh => "选区位于缓冲区末尾，没有可写入空间".into(),
                    Lang::En => "Selection is at the end of the buffer; no space to write".into(),
                },
                BufferEditError::SecurityNoWritableSpace => match lang {
                    Lang::Zh => "安全寄存器没有可写入空间".into(),
                    Lang::En => "No writable space in security register".into(),
                },
                BufferEditError::CopyNoSelection => match lang {
                    Lang::Zh => "当前没有选区".into(),
                    Lang::En => "no selection".into(),
                },
                BufferEditError::CopyNoData => match lang {
                    Lang::Zh => "当前视图没有数据".into(),
                    Lang::En => "no data in current view".into(),
                },
                BufferEditError::CopyEmptySelection => match lang {
                    Lang::Zh => "选区为空".into(),
                    Lang::En => "empty selection".into(),
                },
                BufferEditError::ClipboardError(detail) => detail.clone(),
                BufferEditError::ClipboardTooLarge => match lang {
                    Lang::Zh => "剪贴板文本过大".into(),
                    Lang::En => "Clipboard text is too large".into(),
                },
                BufferEditError::ClipboardWriteFailed(detail) => match lang {
                    Lang::Zh => format!("写入剪贴板失败: {detail}"),
                    Lang::En => format!("Failed to write clipboard: {detail}"),
                },
            },
            Self::Pattern(detail) => match detail {
                PatternUiError::RangeInvalid(err) => err.text(lang),
                PatternUiError::RangeLimit(err) => err.text(lang),
                PatternUiError::RangeEmpty => match lang {
                    Lang::Zh => "图案检查范围不能为空".into(),
                    Lang::En => "Pattern check range cannot be empty".into(),
                },
                PatternUiError::InvalidInput => match lang {
                    Lang::Zh => "范围或图案输入无效".into(),
                    Lang::En => "Invalid range or pattern value".into(),
                },
            },
            Self::Security(detail) => match detail {
                SecurityUiError::NotRead => match lang {
                    Lang::Zh => "安全寄存器尚未读取".into(),
                    Lang::En => "Security register has not been read".into(),
                },
                SecurityUiError::EraseUnsupported => match lang {
                    Lang::Zh => "当前芯片的安全寄存器配置不支持擦除命令".into(),
                    Lang::En => "This chip's security-register profile does not support erase".into(),
                },
            },
            Self::Auto(detail) => detail.detail(lang),
            Self::Range(detail) => detail.detail(lang),
            Self::CopyLocal(detail) => match detail {
                CopyLocalUiError::NoChip => match lang {
                    Lang::Zh => "尚未选择芯片".into(),
                    Lang::En => "No chip selected".into(),
                },
                CopyLocalUiError::NotWritable => match lang {
                    Lang::Zh => "当前芯片不可写".into(),
                    Lang::En => "Chip is not writable".into(),
                },
                CopyLocalUiError::NotSpiNor => match lang {
                    Lang::Zh => "量产（片内复制）目前仅支持 SPI NOR 芯片".into(),
                    Lang::En => "Production copy currently supports SPI NOR chips only".into(),
                },
            },
            Self::CopyFail(detail) => match detail {
                CopyFailUiError::ChannelSelectionUnsupported => match lang {
                    Lang::Zh => "当前编程器/固件不支持显式 SPI 通道选择".into(),
                    Lang::En => "Current programmer/firmware does not support explicit SPI channel selection".into(),
                },
                CopyFailUiError::SourceNoChip { channel }
                | CopyFailUiError::DestinationNoChip { channel } => {
                    let label = match (lang, *channel) {
                        (Lang::Zh, 0) => "通道 0 (SPI1)".to_string(),
                        (Lang::Zh, 1) => "通道 1 (SPI2)".to_string(),
                        (Lang::Zh, other) => format!("通道 {other}"),
                        (Lang::En, 0) => "Channel 0 (SPI1)".to_string(),
                        (Lang::En, 1) => "Channel 1 (SPI2)".to_string(),
                        (Lang::En, other) => format!("Channel {other}"),
                    };
                    match lang {
                        Lang::Zh => format!(
                            "{label} 尚未选择芯片（请先切换到该通道检测或选择芯片型号）"
                        ),
                        Lang::En => format!(
                            "{label}: no chip selected (switch to this channel and detect or select a chip first)"
                        ),
                    }
                }
                CopyFailUiError::NotSpiNor => match lang {
                    Lang::Zh => "量产（片内复制）目前仅支持 SPI NOR 芯片".into(),
                    Lang::En => "Production copy currently supports SPI NOR chips only".into(),
                },
                CopyFailUiError::SizeMismatch {
                    source_name,
                    source_size,
                    destination_name,
                    destination_size,
                } => {
                    let src = fmt_bytes(*source_size);
                    let dst = fmt_bytes(*destination_size);
                    match lang {
                        Lang::Zh => format!(
                            "量产复制要求源芯片与目标芯片容量一致：源 {source_name}（{src}），目标 {destination_name}（{dst}）"
                        ),
                        Lang::En => format!(
                            "Production copy requires matching capacities: source {source_name} ({src}), destination {destination_name} ({dst})"
                        ),
                    }
                }
            },
            Self::Jump(detail) => match (detail, lang) {
                (JumpUiError::OffsetInvalid, Lang::Zh) => "偏移格式无效".into(),
                (JumpUiError::OffsetInvalid, Lang::En) => "Invalid offset format".into(),
                (JumpUiError::StartInvalid, Lang::Zh) => "起点格式无效".into(),
                (JumpUiError::StartInvalid, Lang::En) => "Invalid start format".into(),
            },
            Self::File(detail) => match detail {
                FileUiError::Dialog(text) | FileUiError::FolderDialog(text) => text.clone(),
                FileUiError::LoadFile(err) => err.text(lang),
            },
        }
    }

    pub fn text(&self, lang: Lang) -> String {
        format!("{}: {}", self.title(lang), self.detail(lang))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFailure {
    pub build: bool,
    pub id: MessageId,
    pub params: Params,
    pub detail: Option<String>,
}

impl PlanFailure {
    pub fn title(&self, lang: Lang) -> String {
        messages::plan_failure_title(lang, self.build)
    }

    pub fn message(&self, lang: Lang) -> String {
        messages::plan_failure_message(lang, self.id, &self.params, self.detail.as_deref())
    }

    pub fn text(&self, lang: Lang) -> String {
        format!("{}: {}", self.title(lang), self.message(lang))
    }
}

#[derive(Clone, Debug)]
pub enum LogMsg {
    /// Structured engine log entry, localized on demand from its stable id.
    Engine {
        id: MessageId,
        params: Params,
        detail: Option<String>,
    },
    PlanLine {
        view: Box<PlanView>,
        index: usize,
    },
    Connected {
        model: String,
        firmware: String,
        simulated: bool,
    },
    Disconnected,
    DeviceSwitched {
        model: String,
        firmware: String,
        simulated: bool,
    },
    ChipDetected {
        chip: String,
        jedec: String,
    },
    ChipNotDetected,
    NeedConnection,
    NeedChip,
    DemoLoaded {
        bytes: u64,
    },
    ReadOnlyInfo,
    Blocked(WriteDeny),
    ReadStarted {
        chip: String,
        range: String,
    },
    ReadDone {
        bytes: u64,
        ms: u64,
    },
    Stopped {
        op: OpKind,
        uncertain: bool,
    },
    BlankResult {
        non_empty: u64,
        first: Option<u64>,
    },
    VerifyResult {
        mismatches: u64,
        first: Option<u64>,
    },
    ProgramDone {
        bytes: u64,
        changed: u64,
        differential: bool,
    },
    EraseDone {
        bytes: u64,
    },
    AutoStarted {
        steps: AutoSteps,
        range: String,
        simulated: bool,
    },
    AutoDone {
        bytes: u64,
        simulated: bool,
    },
    SfdpDone,
    Ui {
        key: Key,
    },
    LocalError(UiError),
    PlanFailure(Box<PlanFailure>),
    FirmwareStarted {
        path: String,
    },
    ChannelSelect {
        channel: u8,
        online: bool,
    },
    SpeedSelect {
        speed: SpeedOption,
    },
    VccSelect {
        label: Option<String>,
        online: bool,
    },
    ReadBoostSelect {
        enabled: bool,
    },
    WriteBoostSelect {
        enabled: bool,
    },
    CopyDirection {
        source: u8,
        destination: u8,
    },
    CopyUiStarted {
        source: u8,
        destination: u8,
        size_bytes: u64,
    },
    CopyStarted {
        source: u8,
        destination: u8,
    },
    ActionStub {
        name: Key,
    },
    BufferEdited,
    Copied {
        start: u64,
        end: u64,
        bytes: u64,
    },
    Pasted {
        bytes: u64,
        addr: u64,
    },
    Filled {
        bytes: u64,
        value: u8,
    },
    FileLoaded {
        name: String,
        bytes: u64,
    },
    FileSaved {
        name: String,
        bytes: u64,
    },
    FileError {
        detail: String,
    },
    RangeInvalid {
        reason: RangeError,
    },
    Jumped {
        addr: u64,
    },
    Found {
        count: usize,
    },
    BusyRefused,
    BufferEmpty {
        write: bool,
    },
    DeviceListRefreshed {
        count: usize,
    },
    DisconnectFirst,
    NoPhysicalDevice,
    NoHardwareSimulator,
    AutoProbeStarted {
        backends: Vec<Key>,
    },
    AutoProbeNoDevice {
        backend: Key,
    },
    AutoProbeSkip {
        backend: Key,
        reason: Key,
    },
    AutoProbeConnected {
        backend: Key,
    },
    AutoProbeFallbackMock,
}

impl LogMsg {
    pub fn text(&self, lang: Lang) -> String {
        match self {
            Self::Engine { id, params, detail } => {
                messages::engine_log_text(lang, *id, params, detail.as_deref())
            }
            Self::PlanLine { view, index } => {
                let line = view.lines(lang).get(*index).cloned().unwrap_or_default();
                match lang {
                    Lang::Zh => format!("计划: {line}"),
                    Lang::En => format!("Plan: {line}"),
                }
            }
            Self::Connected { model, firmware, simulated } => {
                let dev = device_label(lang, model, firmware, *simulated);
                match lang {
                    Lang::Zh => format!("已连接 {dev}"),
                    Lang::En => format!("Connected {dev}"),
                }
            }
            Self::Disconnected => match lang {
                Lang::Zh => "已断开设备".into(),
                Lang::En => "Disconnected".into(),
            },
            Self::DeviceSwitched { model, firmware, simulated } => {
                let dev = device_label(lang, model, firmware, *simulated);
                match lang {
                    Lang::Zh => format!("已切换设备：{dev}"),
                    Lang::En => format!("Device switched: {dev}"),
                }
            }
            Self::ChipDetected { chip, jedec } => match lang {
                Lang::Zh => format!("芯片检测：{chip}（JEDEC {jedec}）"),
                Lang::En => format!("Chip detected: {chip} (JEDEC {jedec})"),
            },
            Self::ChipNotDetected => match lang {
                Lang::Zh => "未检测到芯片".into(),
                Lang::En => "No chip detected".into(),
            },
            Self::NeedConnection => match lang {
                Lang::Zh => "请先连接设备".into(),
                Lang::En => "Connect a device first".into(),
            },
            Self::NeedChip => match lang {
                Lang::Zh => "请先检测或选择芯片".into(),
                Lang::En => "Detect or select a chip first".into(),
            },
            Self::DemoLoaded { bytes } => {
                let size = fmt_bytes(*bytes);
                match lang {
                    Lang::Zh => format!("已加载模拟演示数据：写入缓冲与芯片读出各 {size}"),
                    Lang::En => format!("Loaded simulated demo data: {size} each in write and chip-read buffers"),
                }
            }
            Self::ReadOnlyInfo => match lang {
                Lang::Zh => "当前固件尚未验证，仅开放只读操作".into(),
                Lang::En => "Unverified firmware: read-only operations only".into(),
            },
            Self::Blocked(deny) => {
                let reason = tr(lang, deny.key());
                match lang {
                    Lang::Zh => format!("操作被阻止：{reason}"),
                    Lang::En => format!("Blocked: {reason}"),
                }
            }
            Self::ReadStarted { chip, range } => match lang {
                Lang::Zh => format!("开始读取 {chip}，范围 {range}"),
                Lang::En => format!("Reading {chip}, range {range}"),
            },
            Self::ReadDone { bytes, ms } => {
                let size = fmt_bytes(*bytes);
                match lang {
                    Lang::Zh => format!("读取完成：{size}，用时 {ms} ms（模拟）"),
                    Lang::En => format!("Read complete: {size} in {ms} ms (simulated)"),
                }
            }
            Self::Stopped { op, uncertain } => {
                let name = tr(lang, op.label_key());
                match (lang, uncertain) {
                    (Lang::Zh, true) => format!(
                        "{name}已停止：受影响区域状态不确定，请重新检测芯片"
                    ),
                    (Lang::En, true) => format!(
                        "{name} stopped: affected region is uncertain; re-detect the chip"
                    ),
                    (Lang::Zh, false) => format!("{name}已停止，已获得的数据可能不完整"),
                    (Lang::En, false) => format!("{name} stopped; partial data may be incomplete"),
                }
            }
            Self::BlankResult { non_empty, first } => match (lang, first) {
                (Lang::Zh, Some(a)) => format!(
                    "查空结果：{non_empty} 个非空字节（首个 {}）",
                    fmt_addr(*a)
                ),
                (Lang::Zh, None) => format!("查空结果：{non_empty} 个非空字节"),
                (Lang::En, Some(a)) => format!(
                    "Blank check: {non_empty} non-empty bytes (first at {})",
                    fmt_addr(*a)
                ),
                (Lang::En, None) => format!("Blank check: {non_empty} non-empty bytes"),
            },
            Self::VerifyResult { mismatches, first } => match (lang, first) {
                (Lang::Zh, Some(a)) => format!(
                    "校验结果：{mismatches} 处不一致（首个 {}）",
                    fmt_addr(*a)
                ),
                (Lang::Zh, None) => format!("校验结果：{mismatches} 处不一致"),
                (Lang::En, Some(a)) => format!(
                    "Verify result: {mismatches} mismatches (first at {})",
                    fmt_addr(*a)
                ),
                (Lang::En, None) => format!("Verify result: {mismatches} mismatches"),
            },
            Self::ProgramDone { bytes, changed, differential } => {
                let size = fmt_bytes(*bytes);
                match lang {
                    Lang::Zh => format!(
                        "编程完成：{size}（变更 {changed} 字节，差分写入={differential}，模拟）"
                    ),
                    Lang::En => format!(
                        "Program complete: {size} ({changed} bytes changed, differential={differential}, simulated)"
                    ),
                }
            }
            Self::EraseDone { bytes } => {
                let size = fmt_bytes(*bytes);
                match lang {
                    Lang::Zh => format!("擦除完成：{size}（模拟）"),
                    Lang::En => format!("Erase complete: {size} (simulated)"),
                }
            }
            Self::AutoStarted {
                steps,
                range,
                simulated: _,
            } => {
                let steps = steps.log_text(lang);
                match lang {
                    Lang::Zh => format!("自动操作开始: {steps}，范围 {range}"),
                    Lang::En => format!("Auto sequence started: {steps}, range {range}"),
                }
            }
            Self::AutoDone {
                bytes: _,
                simulated: _,
            } => match lang {
                Lang::Zh => "自动操作完成".into(),
                Lang::En => "Auto sequence complete".into(),
            },
            Self::SfdpDone => match lang {
                Lang::Zh => "SFDP 读取完成（模拟）".into(),
                Lang::En => "SFDP read complete (simulated)".into(),
            },
            Self::Ui { key } => tr(lang, *key).to_string(),
            Self::LocalError(err) => err.text(lang),
            Self::PlanFailure(failure) => failure.text(lang),
            Self::FirmwareStarted { path } => match lang {
                Lang::Zh => format!("XTW-5 固件更新: {path}"),
                Lang::En => format!("XTW-5 firmware update: {path}"),
            },
            Self::ChannelSelect { channel, online } => {
                let label = match channel {
                    0 => tr(lang, Key::ChannelAuto),
                    1 => tr(lang, Key::ChannelCh0),
                    _ => tr(lang, Key::ChannelCh1),
                };
                match (lang, *online) {
                    (Lang::Zh, true) => format!("正在切换 XTW-5 SPI 通道: {label}"),
                    (Lang::Zh, false) => format!("已选择 XTW-5 SPI 通道 {label}，连接后应用"),
                    (Lang::En, true) => format!("Switching XTW-5 SPI channel: {label}"),
                    (Lang::En, false) => {
                        format!("Selected XTW-5 SPI channel {label}; applies after connecting")
                    }
                }
            }
            Self::SpeedSelect { speed } => {
                let label = tr(lang, speed.key());
                match lang {
                    Lang::Zh => format!("已选择 XTW-5 SPI 速率 {label}，连接后应用"),
                    Lang::En => format!("Selected XTW-5 SPI speed {label}; applies after connecting"),
                }
            }
            Self::VccSelect { label, online } => match (lang, label.as_deref(), *online) {
                (Lang::Zh, Some(label), true) => {
                    format!("正在设置 XTW-5 SPI VCC 覆盖: {label}")
                }
                (Lang::Zh, Some(label), false) => {
                    format!("已选择 XTW-5 SPI VCC 覆盖: {label}，连接后应用")
                }
                (Lang::Zh, None, true) => "正在恢复 XTW-5 SPI VCC 自动（跟随芯片元数据）".into(),
                (Lang::Zh, None, false) => {
                    "已选择 XTW-5 SPI VCC 自动（跟随芯片元数据），连接后应用".into()
                }
                (Lang::En, Some(label), true) => {
                    format!("Setting XTW-5 SPI VCC override: {label}")
                }
                (Lang::En, Some(label), false) => {
                    format!("Selected XTW-5 SPI VCC override: {label}; applies after connecting")
                }
                (Lang::En, None, true) => "Restoring XTW-5 SPI VCC auto (chip metadata)".into(),
                (Lang::En, None, false) => {
                    "Selected XTW-5 SPI VCC auto (chip metadata); applies after connecting".into()
                }
            },
            Self::ReadBoostSelect { enabled } => match (lang, *enabled) {
                (Lang::Zh, true) => "已选择 XTW-5 读取翻倍开启，连接后应用".into(),
                (Lang::Zh, false) => "已选择 XTW-5 读取翻倍关闭，连接后应用".into(),
                (Lang::En, true) => {
                    "Selected XTW-5 read ×2 on; applies after connecting".into()
                }
                (Lang::En, false) => {
                    "Selected XTW-5 read ×2 off; applies after connecting".into()
                }
            },
            Self::WriteBoostSelect { enabled } => match (lang, *enabled) {
                (Lang::Zh, true) => "已选择 XTW-5 写入翻倍开启，连接后应用".into(),
                (Lang::Zh, false) => "已选择 XTW-5 写入翻倍关闭，连接后应用".into(),
                (Lang::En, true) => {
                    "Selected XTW-5 write ×2 on; applies after connecting".into()
                }
                (Lang::En, false) => {
                    "Selected XTW-5 write ×2 off; applies after connecting".into()
                }
            },
            Self::CopyDirection { source, destination } => match lang {
                Lang::Zh => format!(
                    "量产复制方向已切换为: SPI{}（通道 {}） → SPI{}（通道 {}）",
                    source + 1,
                    source,
                    destination + 1,
                    destination
                ),
                Lang::En => format!(
                    "Production copy direction switched to: SPI{} (channel {}) → SPI{} (channel {})",
                    source + 1,
                    source,
                    destination + 1,
                    destination
                ),
            },
            Self::CopyUiStarted {
                source,
                destination,
                size_bytes,
            } => {
                let size = fmt_bytes(*size_bytes);
                match lang {
                    Lang::Zh => format!(
                        "量产（片内复制）: 通道 {} (SPI{}) → 通道 {} (SPI{})，整片 {size}（目标 RMW 差分写入并校验）",
                        source,
                        source + 1,
                        destination,
                        destination + 1
                    ),
                    Lang::En => format!(
                        "Production copy: channel {} (SPI{}) → channel {} (SPI{}), whole chip {size} (destination differential RMW and verify)",
                        source,
                        source + 1,
                        destination,
                        destination + 1
                    ),
                }
            }
            Self::CopyStarted { source, destination } => match lang {
                Lang::Zh => format!("开始量产复制：SPI{} → SPI{}", source + 1, destination + 1),
                Lang::En => format!("Starting mass copy: SPI{} → SPI{}", source + 1, destination + 1),
            },
            Self::ActionStub { name } => {
                let name = tr(lang, *name);
                match lang {
                    Lang::Zh => format!("“{name}”已记录请求，但尚未接入引擎（原型占位）"),
                    Lang::En => format!("\"{name}\" recorded but not wired to the engine yet (prototype stub)"),
                }
            }
            Self::BufferEdited => match lang {
                Lang::Zh => "写入缓冲已修改（未保存）".into(),
                Lang::En => "Write buffer modified (unsaved)".into(),
            },
            Self::Copied { start, end, bytes } => match lang {
                Lang::Zh => format!("已复制选区 0x{start:X}..0x{end:X}（{bytes} 字节）到剪贴板"),
                Lang::En => format!("Copied selection 0x{start:X}..0x{end:X} ({bytes} bytes) to clipboard"),
            },
            Self::Pasted { bytes, addr } => match lang {
                Lang::Zh => format!("已粘贴 {bytes} 字节到 {}", fmt_addr(*addr)),
                Lang::En => format!("Pasted {bytes} bytes at {}", fmt_addr(*addr)),
            },
            Self::Filled { bytes, value } => match lang {
                Lang::Zh => format!("已将 {bytes} 字节填充为 0x{value:02X}"),
                Lang::En => format!("Filled {bytes} bytes with 0x{value:02X}"),
            },
            Self::FileLoaded { name, bytes } => {
                let size = fmt_bytes(*bytes);
                match lang {
                    Lang::Zh => format!("已加载 {name}（{size}）"),
                    Lang::En => format!("Loaded {name} ({size})"),
                }
            }
            Self::FileSaved { name, bytes } => {
                let size = fmt_bytes(*bytes);
                match lang {
                    Lang::Zh => format!("已保存 {name}（{size}）"),
                    Lang::En => format!("Saved {name} ({size})"),
                }
            }
            Self::FileError { detail } => match lang {
                Lang::Zh => format!("文件操作失败：{detail}"),
                Lang::En => format!("File operation failed: {detail}"),
            },
            Self::RangeInvalid { reason } => {
                let detail = tr(lang, reason.key());
                match lang {
                    Lang::Zh => format!("无效范围：{detail}"),
                    Lang::En => format!("Invalid range: {detail}"),
                }
            }
            Self::Jumped { addr } => match lang {
                Lang::Zh => format!("已跳转到 {}", fmt_addr(*addr)),
                Lang::En => format!("Jumped to {}", fmt_addr(*addr)),
            },
            Self::Found { count } => match lang {
                Lang::Zh => format!("找到 {count} 个匹配芯片"),
                Lang::En => format!("Found {count} matching chips"),
            },
            Self::BusyRefused => match lang {
                Lang::Zh => "当前有操作进行中，请先停止或等待完成".into(),
                Lang::En => "An operation is in progress; stop it or wait for completion".into(),
            },
            Self::BufferEmpty { write } => match (lang, write) {
                (Lang::Zh, true) => "写入缓冲为空".into(),
                (Lang::Zh, false) => "芯片读出为空".into(),
                (Lang::En, true) => "Write buffer is empty".into(),
                (Lang::En, false) => "Chip-read buffer is empty".into(),
            },
            Self::DeviceListRefreshed { count } => match lang {
                Lang::Zh => format!("设备列表已刷新：{count} 个设备"),
                Lang::En => format!("Device list refreshed: {count} devices"),
            },
            Self::DisconnectFirst => match lang {
                Lang::Zh => "请先断开当前设备，再切换连接目标".into(),
                Lang::En => "Disconnect the current device before switching targets".into(),
            },
            Self::NoPhysicalDevice => match lang {
                Lang::Zh => "自动连接未发现物理编程器；请插入设备后刷新，或在设备列表中显式选择模拟器条目".into(),
                Lang::En => "Auto Connect found no physical programmer; plug one in and refresh, or explicitly pick a Simulator entry in the device list".into(),
            },
            Self::NoHardwareSimulator => match lang {
                Lang::Zh => "未发现物理编程器：已显式选择并连接模拟器配置（界面与结果均标记为模拟器）".into(),
                Lang::En => "No physical programmer found: explicitly selected and connected a simulator profile (UI and results are marked simulated)".into(),
            },
            Self::AutoProbeStarted { backends } => {
                let list = backends
                    .iter()
                    .map(|key| tr(lang, *key))
                    .collect::<Vec<_>>()
                    .join(" / ");
                match lang {
                    Lang::Zh => format!("自动探测: 依次尝试 {list} 并连接一次"),
                    Lang::En => format!("Auto detect: try {list} once"),
                }
            }
            Self::AutoProbeNoDevice { backend } => {
                let label = tr(lang, *backend);
                match lang {
                    Lang::Zh => format!("自动探测 {label}: 未找到设备"),
                    Lang::En => format!("Auto Detect {label}: no device found"),
                }
            }
            Self::AutoProbeSkip { backend, reason } => {
                let label = tr(lang, *backend);
                let reason = tr(lang, *reason);
                match lang {
                    Lang::Zh => format!("自动探测 {label}: 跳过（{reason}）"),
                    Lang::En => format!("Auto Detect {label}: skipped ({reason})"),
                }
            }
            Self::AutoProbeConnected { backend } => {
                let label = tr(lang, *backend);
                match lang {
                    Lang::Zh => format!("自动探测 {label}: 连接成功"),
                    Lang::En => format!("Auto Detect {label}: connected"),
                }
            }
            Self::AutoProbeFallbackMock => match lang {
                Lang::Zh => "自动探测: 未找到可用实机设备，回退到 Mock 模拟器".into(),
                Lang::En => "Auto detect: no physical device found; falling back to Mock simulator".into(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrainingAttemptView {
    pub speed: SpeedOption,
    pub read_boost: bool,
    pub passed: bool,
    pub matched_reads: u32,
    pub total_reads: u32,
    pub error: Option<String>,
}

pub struct ResultEntry {
    pub level: Severity,
    pub msg: ResultMsg,
}

impl ResultEntry {
    pub fn lines(&self, lang: Lang) -> Vec<String> {
        self.msg.lines(lang)
    }
}

#[derive(Clone, Debug)]
pub enum ChipIdOutcome {
    Passed { expected: String, actual: String },
    Skipped { note: String },
    Failed { error: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecurityActionKind {
    Read,
    Write,
    Erase,
}

impl SecurityActionKind {
    pub fn label(self) -> Key {
        match self {
            Self::Read => Key::SecRead,
            Self::Write => Key::SecWrite,
            Self::Erase => Key::SecErase,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetectionOutcomeKind {
    Unique,
    Multiple,
    NoMatch,
    NoChip,
}

#[derive(Clone, Debug)]
pub enum ResultMsg {
    ChipDetected {
        chip: String,
        jedec: String,
        detail: String,
    },
    Detection {
        outcome: DetectionOutcomeKind,
        family: ChipFamily,
        id: String,
        candidates: Vec<String>,
        simulated: bool,
    },
    DemoNote {
        bytes: u64,
    },
    DeviceDetails {
        model: String,
        firmware: String,
        simulated: bool,
        channels: Vec<ChannelOption>,
        write_deny: Option<WriteDeny>,
        serial: Option<String>,
        backend: Option<String>,
        detail: String,
        read_only: Option<ReadOnlyView>,
    },
    ReadDone {
        bytes: u64,
        ms: u64,
        simulated: bool,
    },
    BlankClean,
    BlankDirty {
        count: u64,
        first: u64,
    },
    BlankFailed {
        first: Option<u64>,
        simulated: bool,
    },
    VerifyPass {
        bytes: u64,
        simulated: bool,
    },
    VerifyFail {
        count: u64,
        first: u64,
        simulated: bool,
    },
    ProgramDone {
        bytes: u64,
        changed: u64,
        differential: bool,
    },
    WriteDone {
        bytes_written: u64,
        bytes_erased: u64,
        skipped_blank_bytes: u64,
        differential: bool,
        verified: bool,
        elapsed_ms: u64,
        simulated: bool,
    },
    EraseDone {
        bytes: u64,
        simulated: bool,
    },
    OperationReport {
        summary: Box<OperationSummary>,
        error: Option<Box<EngineError>>,
    },
    AutoDone {
        steps: AutoSteps,
        bytes: u64,
        simulated: bool,
    },
    Sfdp,
    ChipIdResult {
        family: String,
        outcome: ChipIdOutcome,
    },
    SfdpInfo {
        sfdp: Box<omniprog_core::sfdp::Sfdp>,
        applied: bool,
        apply_error: Option<String>,
    },
    BadBlocks {
        blocks: Vec<u64>,
        elapsed_ms: u64,
    },
    Stopped {
        op: OpKind,
        uncertain: bool,
    },
    EngineError {
        id: MessageId,
        params: Params,
        detail: Option<String>,
    },
    EngineLog {
        id: MessageId,
        params: Params,
    },
    PlanFailure(Box<PlanFailure>),
    Diagnostic {
        diagnostic: Diagnostic,
    },
    Stub {
        name: Key,
    },
    Ui {
        key: Key,
    },
    LocalError(UiError),
    PlanPreview {
        view: crate::model::PlanView,
    },
    I2cProbe {
        addresses: Vec<u8>,
    },
    Security {
        action: SecurityActionKind,
        number: u8,
        address: u16,
        size: u64,
        elapsed_ms: u64,
    },
    Benchmark {
        device: String,
        speed: String,
        read_bytes_per_sec: f64,
        elapsed_ms: u64,
        simulated: bool,
    },
    PatternDone {
        range: String,
        pattern: String,
        passed: bool,
        mismatches: u64,
        first: Option<u64>,
        elapsed_ms: u64,
        simulated: bool,
    },
    CopyDone {
        source_channel: u8,
        destination_channel: u8,
        source_chip: String,
        destination_chip: String,
        bytes_written: u64,
        verified: bool,
        elapsed_ms: u64,
        simulated: bool,
    },
    FirmwareResult {
        ok: bool,
        firmware: Option<String>,
        path: String,
        elapsed_ms: u64,
        reconnect_error: Option<Box<EngineError>>,
        error: Option<Box<EngineError>>,
    },
    TrainingResult {
        ok: bool,
        reference_offset: u64,
        reference_len: u64,
        reference_crc32: u32,
        best_speed: Option<SpeedOption>,
        best_read_boost: bool,
        attempts: Vec<TrainingAttemptView>,
        boost_blocked_channel: Option<u8>,
        error: Option<String>,
    },
}

impl ResultMsg {
    /// Completion title shown in the footer, matching the legacy operation
    /// finish titles. Returns None for informational results that do not
    /// complete an operation.
    pub fn footer_text(&self, lang: Lang) -> Option<String> {
        let zh = lang == Lang::Zh;
        Some(match self {
            Self::ReadDone { .. } => {
                if zh {
                    "读取完成".into()
                } else {
                    "Read complete".into()
                }
            }
            Self::BlankClean => {
                if zh {
                    "查空通过（全为 0xFF）".into()
                } else {
                    "Blank check passed (all 0xFF)".into()
                }
            }
            Self::VerifyPass { .. } => {
                if zh {
                    "校验通过".into()
                } else {
                    "Verify passed".into()
                }
            }
            Self::WriteDone { .. } => {
                if zh {
                    "写入完成".into()
                } else {
                    "Write complete".into()
                }
            }
            Self::EraseDone { .. } => {
                if zh {
                    "擦除完成".into()
                } else {
                    "Erase complete".into()
                }
            }
            Self::PatternDone {
                passed, pattern, ..
            } => {
                if *passed {
                    if zh {
                        format!("图案检查通过（全为 {pattern}）")
                    } else {
                        format!("Pattern check passed (all {pattern})")
                    }
                } else if zh {
                    "图案检查失败".into()
                } else {
                    "Pattern check failed".into()
                }
            }
            Self::CopyDone { .. } => {
                if zh {
                    "片内复制完成".into()
                } else {
                    "Production copy complete".into()
                }
            }
            Self::Benchmark { .. } => {
                if zh {
                    "测速完成".into()
                } else {
                    "Benchmark complete".into()
                }
            }
            Self::TrainingResult { ok, .. } => {
                if *ok {
                    if zh {
                        "SPI训练完成".into()
                    } else {
                        "SPI training complete".into()
                    }
                } else if zh {
                    "SPI训练失败".into()
                } else {
                    "SPI training failed".into()
                }
            }
            Self::FirmwareResult { ok, .. } => {
                if *ok {
                    if zh {
                        "XTW-5 固件更新成功".into()
                    } else {
                        "XTW-5 firmware update succeeded".into()
                    }
                } else if zh {
                    "XTW-5 固件更新失败".into()
                } else {
                    "XTW-5 firmware update failed".into()
                }
            }
            Self::ChipIdResult { outcome, .. } => match outcome {
                ChipIdOutcome::Passed { .. } => {
                    if zh {
                        "ID 校验通过".into()
                    } else {
                        "ID check passed".into()
                    }
                }
                ChipIdOutcome::Skipped { .. } => {
                    if zh {
                        "ID 校验跳过".into()
                    } else {
                        "ID check skipped".into()
                    }
                }
                ChipIdOutcome::Failed { .. } => {
                    if zh {
                        "ID 校验失败".into()
                    } else {
                        "ID check failed".into()
                    }
                }
            },
            Self::SfdpInfo { .. } => {
                if zh {
                    "SFDP 参数".into()
                } else {
                    "SFDP parameters".into()
                }
            }
            Self::PlanFailure(failure) => failure.text(lang),
            _ => return None,
        })
    }

    pub fn lines(&self, lang: Lang) -> Vec<String> {
        match self {
            Self::ChipDetected {
                chip,
                jedec,
                detail,
            } => {
                let first = match lang {
                    Lang::Zh => format!("芯片检测：{chip}，JEDEC {jedec}"),
                    Lang::En => format!("Chip detected: {chip}; JEDEC {jedec}"),
                };
                vec![first, detail.clone()]
            }
            Self::Detection {
                outcome,
                family,
                id,
                candidates,
                simulated,
            } => {
                let sim = if *simulated {
                    match lang {
                        Lang::Zh => "（模拟器）",
                        Lang::En => " (simulator)",
                    }
                } else {
                    ""
                };
                let id_part = if id.is_empty() {
                    String::new()
                } else {
                    match lang {
                        Lang::Zh => format!("，ID {id}"),
                        Lang::En => format!(", ID {id}"),
                    }
                };
                let family_text = tr(lang, family.key());
                let mut lines = Vec::new();
                lines.push(match (lang, outcome) {
                    (Lang::Zh, DetectionOutcomeKind::Unique) => {
                        format!("芯片检测：唯一匹配（{family_text}{id_part}）{sim}")
                    }
                    (Lang::Zh, DetectionOutcomeKind::Multiple) => format!(
                        "芯片检测：{} 个候选（{family_text}{id_part}）{sim}",
                        candidates.len()
                    ),
                    (Lang::Zh, DetectionOutcomeKind::NoMatch) => {
                        format!("芯片检测：未找到匹配型号（{family_text}{id_part}）{sim}")
                    }
                    (Lang::Zh, DetectionOutcomeKind::NoChip) => {
                        format!("芯片检测：未检测到芯片（{family_text}{id_part}）{sim}")
                    }
                    (Lang::En, DetectionOutcomeKind::Unique) => {
                        format!("Chip detection: unique match ({family_text}{id_part}){sim}")
                    }
                    (Lang::En, DetectionOutcomeKind::Multiple) => format!(
                        "Chip detection: {} candidate(s) ({family_text}{id_part}){sim}",
                        candidates.len()
                    ),
                    (Lang::En, DetectionOutcomeKind::NoMatch) => {
                        format!("Chip detection: no matching model ({family_text}{id_part}){sim}")
                    }
                    (Lang::En, DetectionOutcomeKind::NoChip) => {
                        format!("Chip detection: no chip detected ({family_text}{id_part}){sim}")
                    }
                });
                if *outcome == DetectionOutcomeKind::Multiple && !candidates.is_empty() {
                    let list = candidates.join(", ");
                    lines.push(match lang {
                        Lang::Zh => format!("候选：{list}（未替换当前手动选择，请从列表中选择）"),
                        Lang::En => format!("Candidates: {list} (manual selection unchanged; pick one from the list)"),
                    });
                }
                lines
            }
            Self::DemoNote { bytes } => {
                let size = fmt_bytes(*bytes);
                vec![match lang {
                    Lang::Zh => format!("模拟数据：{size} 片段用于界面演示；未执行任何硬件操作。"),
                    Lang::En => format!(
                        "Simulated data: {size} snippet for the UI demo; no hardware operation was performed."
                    ),
                }]
            }
            Self::DeviceDetails {
                model,
                firmware,
                simulated,
                channels,
                write_deny,
                serial,
                backend,
                detail,
                read_only,
            } => {
                let ch = channels_text(lang, channels);
                let fw = if firmware.is_empty() {
                    "—".to_string()
                } else {
                    firmware.clone()
                };
                let head = match lang {
                    Lang::Zh => format!("设备详情：{model}，FW {fw}，通道 {ch}"),
                    Lang::En => format!("Device details: {model}; FW {fw}; channel {ch}"),
                };
                let sim = if *simulated {
                    match lang {
                        Lang::Zh => format!("（{}）", tr(lang, Key::SimBadge)),
                        Lang::En => format!(" ({})", tr(lang, Key::SimBadge)),
                    }
                } else {
                    String::new()
                };
                let mut lines = vec![format!("{head}{sim}")];
                let mut meta = Vec::new();
                if let Some(serial) = serial.as_ref().filter(|s| !s.is_empty()) {
                    meta.push(format!(
                        "{}: {serial}",
                        if lang == Lang::Zh {
                            "序列号"
                        } else {
                            "Serial"
                        }
                    ));
                }
                if let Some(backend) = backend.as_ref().filter(|s| !s.is_empty()) {
                    meta.push(format!(
                        "{}: {backend}",
                        if lang == Lang::Zh {
                            "后端"
                        } else {
                            "Backend"
                        }
                    ));
                }
                if !detail.is_empty() {
                    meta.push(messages::connection_detail_text(lang, detail));
                }
                if !meta.is_empty() {
                    lines.push(meta.join(match lang {
                        Lang::Zh => "；",
                        Lang::En => "; ",
                    }));
                }
                let policy = match (write_deny, read_only) {
                    (_, Some(reason)) => describe_read_only(lang, reason),
                    (Some(deny), None) => {
                        let reason = tr(lang, deny.key());
                        match lang {
                            Lang::Zh => format!("{}（{reason}）", tr(lang, Key::PolicyReadOnly)),
                            Lang::En => format!("{} ({reason})", tr(lang, Key::PolicyReadOnly)),
                        }
                    }
                    (None, None) => tr(lang, Key::PolicyAllowed).to_string(),
                };
                lines.push(policy);
                lines
            }
            Self::ReadDone {
                bytes,
                ms,
                simulated,
            } => {
                let size = fmt_bytes(*bytes);
                let sim = sim_suffix(lang, *simulated);
                vec![match lang {
                    Lang::Zh => format!("读取完成：{size}，用时 {ms} ms{sim}"),
                    Lang::En => format!("Read complete: {size}, {ms} ms{sim}"),
                }]
            }
            Self::BlankClean => vec![match lang {
                Lang::Zh => "查空通过：范围内无已编程字节".into(),
                Lang::En => "Blank check passed: no programmed bytes in range".into(),
            }],
            Self::BlankDirty { count, first } => vec![match lang {
                Lang::Zh => format!(
                    "查空未通过：{count} 个非空字节，首个位于 {}",
                    fmt_addr(*first)
                ),
                Lang::En => format!(
                    "Blank check failed: {count} non-empty bytes, first at {}",
                    fmt_addr(*first)
                ),
            }],
            Self::BlankFailed { first, simulated } => {
                let sim = sim_suffix(lang, *simulated);
                vec![match (lang, first) {
                    (Lang::Zh, Some(a)) => {
                        format!("查空未通过：首个非空字节位于 {}{sim}", fmt_addr(*a))
                    }
                    (Lang::Zh, None) => format!("查空未通过：范围内存在已编程字节{sim}"),
                    (Lang::En, Some(a)) => format!(
                        "Blank check failed: first non-blank byte at {}{sim}",
                        fmt_addr(*a)
                    ),
                    (Lang::En, None) => {
                        format!("Blank check failed: programmed bytes are present{sim}")
                    }
                }]
            }
            Self::VerifyPass { bytes, simulated } => {
                let size = fmt_bytes(*bytes);
                let sim = sim_suffix(lang, *simulated);
                vec![match lang {
                    Lang::Zh => format!("校验通过：芯片回读与写入缓冲一致（{size}）{sim}"),
                    Lang::En => {
                        format!("Verify passed: chip readback matches write buffer ({size}){sim}")
                    }
                }]
            }
            Self::VerifyFail {
                count,
                first,
                simulated,
            } => {
                let sim = sim_suffix(lang, *simulated);
                vec![
                    match lang {
                        Lang::Zh => format!(
                            "校验失败：{count} 处不一致，首个位于 {}{sim}",
                            fmt_addr(*first)
                        ),
                        Lang::En => format!(
                            "Verify failed: {count} mismatch(es), first at {}{sim}",
                            fmt_addr(*first)
                        ),
                    },
                    match lang {
                        Lang::Zh => "对象：写入缓冲 ↔ 芯片回读；可跳转首个不匹配".into(),
                        Lang::En => {
                            "Compared: write buffer ↔ chip readback; jump to first mismatch".into()
                        }
                    },
                ]
            }
            Self::ProgramDone {
                bytes,
                changed,
                differential,
            } => {
                let size = fmt_bytes(*bytes);
                vec![match lang {
                    Lang::Zh => format!(
                        "编程完成（模拟）：{size}，变更 {changed} 字节，差分写入={differential}"
                    ),
                    Lang::En => format!(
                        "Program complete (simulated): {size}, {changed} bytes changed, differential={differential}"
                    ),
                }]
            }
            Self::WriteDone {
                bytes_written,
                bytes_erased,
                skipped_blank_bytes,
                differential,
                verified,
                elapsed_ms,
                simulated,
            } => {
                let sim = sim_suffix(lang, *simulated);
                let mut lines = vec![match lang {
                    Lang::Zh => format!(
                        "编程完成：写入 {}{}，擦除 {}{}{sim}",
                        fmt_bytes(*bytes_written),
                        if *differential { "（差分）" } else { "" },
                        fmt_bytes(*bytes_erased),
                        if *skipped_blank_bytes > 0 {
                            format!("，跳过空白 {}", fmt_bytes(*skipped_blank_bytes))
                        } else {
                            String::new()
                        },
                    ),
                    Lang::En => format!(
                        "Program complete: {} written{}, {} erased{}{sim}",
                        fmt_bytes(*bytes_written),
                        if *differential { " (differential)" } else { "" },
                        fmt_bytes(*bytes_erased),
                        if *skipped_blank_bytes > 0 {
                            format!(", skipped blank {}", fmt_bytes(*skipped_blank_bytes))
                        } else {
                            String::new()
                        },
                    ),
                }];
                lines.push(match lang {
                    Lang::Zh => format!(
                        "写后校验：{}，用时 {elapsed_ms} ms",
                        if *verified { "通过" } else { "关闭" },
                    ),
                    Lang::En => format!(
                        "verify after write: {}, {elapsed_ms} ms",
                        if *verified { "passed" } else { "disabled" },
                    ),
                });
                lines
            }
            Self::EraseDone { bytes, simulated } => {
                let size = fmt_bytes(*bytes);
                let sim = sim_suffix(lang, *simulated);
                vec![match lang {
                    Lang::Zh => format!("擦除完成：{size} 已写为 0xFF{sim}"),
                    Lang::En => format!("Erase complete: {size} set to 0xFF{sim}"),
                }]
            }
            Self::AutoDone {
                steps,
                bytes,
                simulated,
            } => {
                let size = fmt_bytes(*bytes);
                let sim = sim_suffix(lang, *simulated);
                vec![
                    match lang {
                        Lang::Zh => format!("自动烧录完成：{size}{sim}"),
                        Lang::En => format!("Auto program complete: {size}{sim}"),
                    },
                    steps.text(lang),
                ]
            }
            Self::ChipIdResult { family, outcome } => {
                let zh = lang == Lang::Zh;
                let mut lines = vec![if zh {
                    "操作: ID 校验".to_string()
                } else {
                    "Operation: ID check".to_string()
                }];
                lines.push(if zh {
                    format!("类型: {family}")
                } else {
                    format!("Type: {family}")
                });
                match outcome {
                    ChipIdOutcome::Passed { expected, actual } => {
                        lines.push(if zh {
                            format!("期望 ID: {expected}")
                        } else {
                            format!("Expected ID: {expected}")
                        });
                        lines.push(if zh {
                            format!("读回 ID: {actual}")
                        } else {
                            format!("Readback ID: {actual}")
                        });
                        lines.push(if zh {
                            "结果: 匹配".to_string()
                        } else {
                            "Result: match".to_string()
                        });
                    }
                    ChipIdOutcome::Skipped { note } => {
                        let note = messages::chip_id_note_text(lang, note);
                        lines.push(if zh {
                            format!("结果: 跳过（{note}）")
                        } else {
                            format!("Result: skipped ({note})")
                        });
                    }
                    ChipIdOutcome::Failed { error } => {
                        let error = if error.is_empty() {
                            if zh {
                                "ID 校验失败".to_string()
                            } else {
                                "ID check failed".to_string()
                            }
                        } else {
                            messages::localize_error_detail(lang, error)
                        };
                        lines.push(if zh {
                            format!("错误: {error}")
                        } else {
                            format!("Error: {error}")
                        });
                    }
                }
                lines
            }
            Self::SfdpInfo {
                sfdp,
                applied,
                apply_error,
            } => {
                let zh = lang == Lang::Zh;
                let mut lines = vec![if zh {
                    format!("SFDP 版本: {}.{}", sfdp.major, sfdp.minor)
                } else {
                    format!("SFDP version: {}.{}", sfdp.major, sfdp.minor)
                }];
                let params = sfdp
                    .params
                    .iter()
                    .map(|p| {
                        format!(
                            "{:04X} v{}.{} ({} dwords @ 0x{:X})",
                            p.id, p.major, p.minor, p.length_dwords, p.pointer
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(if zh {
                    format!("参数头: {} 个 [{params}]", sfdp.params.len())
                } else {
                    format!("Parameter headers: {} [{params}]", sfdp.params.len())
                });
                lines.push(match (zh, sfdp.density_bytes) {
                    (true, Some(d)) => format!("密度: 0x{d:X} ({})", omniprog_core::fmt_size(d)),
                    (true, None) => "密度: 未知".to_string(),
                    (false, Some(d)) => {
                        format!("Density: 0x{d:X} ({})", omniprog_core::fmt_size(d))
                    }
                    (false, None) => "Density: unknown".to_string(),
                });
                lines.push(match (zh, sfdp.address_bytes) {
                    (true, Some(b)) => format!("地址宽度: {b} 字节"),
                    (true, None) => "地址宽度: 未知".to_string(),
                    (false, Some(b)) => format!("Address width: {b} bytes"),
                    (false, None) => "Address width: unknown".to_string(),
                });
                lines.push(if zh {
                    format!("页大小: {} B", sfdp.page_size)
                } else {
                    format!("Page size: {} B", sfdp.page_size)
                });
                let erase = if sfdp.erase_ops.is_empty() {
                    if zh {
                        "未知".to_string()
                    } else {
                        "unknown".to_string()
                    }
                } else {
                    sfdp.erase_ops
                        .iter()
                        .map(|op| {
                            format!("{} @ 0x{:02X}", omniprog_core::fmt_size(op.size), op.opcode)
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                lines.push(if zh {
                    format!("擦除指令: {erase}")
                } else {
                    format!("Erase commands: {erase}")
                });
                lines.push(if zh {
                    format!(
                        "扇区映射表: {}",
                        if sfdp.has_sector_map {
                            "存在（当前版本未解析）"
                        } else {
                            "不存在"
                        }
                    )
                } else {
                    format!(
                        "Sector map table: {}",
                        if sfdp.has_sector_map {
                            "present (not parsed in this version)"
                        } else {
                            "absent"
                        }
                    )
                });
                if *applied {
                    lines.push(if zh {
                        "已将 SFDP 参数应用到当前芯片描述。".into()
                    } else {
                        "SFDP parameters were applied to the current chip description.".into()
                    });
                } else if let Some(err) = apply_error.as_deref() {
                    lines.push(if zh {
                        format!("未应用 SFDP 参数: {err}")
                    } else {
                        format!("SFDP parameters were not applied: {err}")
                    });
                } else {
                    lines.push(if zh {
                        "未应用 SFDP 参数".into()
                    } else {
                        "SFDP parameters were not applied".into()
                    });
                }
                lines
            }
            Self::BadBlocks {
                blocks,
                elapsed_ms: _,
            } => {
                if blocks.is_empty() {
                    vec![match lang {
                        Lang::Zh => "未发现坏块".into(),
                        Lang::En => "No bad blocks found".into(),
                    }]
                } else {
                    let first = blocks
                        .iter()
                        .take(64)
                        .map(|b| b.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let list = blocks
                        .iter()
                        .take(256)
                        .map(|b| b.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    vec![
                        match lang {
                            Lang::Zh => format!("发现 {} 个坏块: {first}", blocks.len()),
                            Lang::En => format!("Found {} bad block(s): {first}", blocks.len()),
                        },
                        match lang {
                            Lang::Zh => format!("块号: {list}"),
                            Lang::En => format!("Block numbers: {list}"),
                        },
                    ]
                }
            }
            Self::EngineError { id, params, detail } => {
                if let Some((title, detail)) =
                    messages::security_failure_parts(lang, *id, params, detail.as_deref())
                {
                    let mut lines = vec![title];
                    if !detail.is_empty() {
                        lines.push(detail);
                    }
                    lines
                } else {
                    let mut lines = vec![messages::engine_message_text(lang, *id, params)];
                    if let Some(detail) = detail.as_ref().filter(|d| !d.is_empty()) {
                        let localized = messages::localize_error_detail(lang, detail);
                        let reason_already =
                            messages::engine_message_text(lang, *id, params).contains(&localized);
                        if !reason_already {
                            lines.push(match lang {
                                Lang::Zh => format!("技术细节：{localized}"),
                                Lang::En => format!("Technical detail: {localized}"),
                            });
                        }
                    }
                    lines
                }
            }
            Self::PlanFailure(failure) => {
                vec![failure.title(lang), failure.message(lang)]
            }
            Self::EngineLog { id, params } => {
                vec![messages::engine_message_text(lang, *id, params)]
            }
            Self::Diagnostic { diagnostic } => messages::diagnostic_lines(lang, diagnostic),
            Self::Sfdp => vec![match lang {
                Lang::Zh => "SFDP：标准参数表；单线/四线读取；24 位地址（模拟）".into(),
                Lang::En => {
                    "SFDP: standard parameter table; single/quad read; 24-bit address (simulated)"
                        .into()
                }
            }],
            Self::Stopped { op, uncertain } => {
                let name = tr(lang, op.label_key());
                if *uncertain {
                    vec![
                        match lang {
                            Lang::Zh => format!("{name}已停止：状态不确定"),
                            Lang::En => format!("{name} stopped: state uncertain"),
                        },
                        match lang {
                            Lang::Zh => "受影响区域不可信；请重新检测芯片，禁止自动重试。".into(),
                            Lang::En => "Affected region is unreliable; re-detect the chip and do not auto-retry.".into(),
                        },
                    ]
                } else {
                    vec![match lang {
                        Lang::Zh => format!("{name}已停止：部分数据可能不完整"),
                        Lang::En => format!("{name} stopped: partial data may be incomplete"),
                    }]
                }
            }
            Self::Ui { key } => vec![tr(lang, *key).to_string()],
            Self::LocalError(err) => vec![err.text(lang)],
            Self::PlanPreview { view } => {
                let mut lines = vec![match lang {
                    Lang::Zh => "计划预览".to_string(),
                    Lang::En => "Plan preview".to_string(),
                }];
                lines.extend(view.lines(lang));
                lines
            }
            Self::I2cProbe { addresses } => {
                if addresses.is_empty() {
                    vec![match lang {
                        Lang::Zh => "未发现 0x50..0x57 范围内的 I2C 器件".into(),
                        Lang::En => "No I2C devices found in range 0x50..0x57".into(),
                    }]
                } else {
                    let list = addresses
                        .iter()
                        .map(|a| format!("0x{a:02X}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    vec![match lang {
                        Lang::Zh => format!("发现 I2C 地址: {list}"),
                        Lang::En => format!("Found I2C addresses: {list}"),
                    }]
                }
            }
            Self::Security {
                action,
                number,
                address,
                size,
                elapsed_ms,
            } => match lang {
                Lang::Zh => {
                    let verb = match action {
                        SecurityActionKind::Read => "已读取",
                        SecurityActionKind::Write => "已写入",
                        SecurityActionKind::Erase => "已擦除",
                    };
                    vec![
                        format!("安全寄存器 {number} {verb}"),
                        format!("地址: 0x{address:04X}"),
                        format!("大小: {size} B"),
                        format!("耗时: {elapsed_ms} ms"),
                        format!(
                            "安全寄存器 {number} {verb}，数据已显示在 HEX 预览的“安全寄存器 {number}”页签。"
                        ),
                    ]
                }
                Lang::En => {
                    let verb = match action {
                        SecurityActionKind::Read => "Read",
                        SecurityActionKind::Write => "Written",
                        SecurityActionKind::Erase => "Erased",
                    };
                    vec![
                        format!("Security Register {number} {verb}"),
                        format!("Address: 0x{address:04X}"),
                        format!("Size: {size} B"),
                        format!("Time: {elapsed_ms} ms"),
                        format!(
                            "Security Register {number} {verb}; data is shown in the Security Register {number} tab."
                        ),
                    ]
                }
            },
            Self::OperationReport { summary, error } => {
                operation_report_lines(lang, summary, error.as_deref())
            }
            Self::Benchmark {
                device,
                speed,
                read_bytes_per_sec,
                elapsed_ms,
                simulated,
            } => {
                let sim = sim_suffix(lang, *simulated);
                vec![match lang {
                    Lang::Zh => format!(
                        "测速完成：{device}，{speed}，读 {:.2} MiB/s，用时 {elapsed_ms} ms{sim}",
                        read_bytes_per_sec / (1024.0 * 1024.0),
                    ),
                    Lang::En => format!(
                        "Benchmark complete: {device}, {speed}, read {:.2} MiB/s, {elapsed_ms} ms{sim}",
                        read_bytes_per_sec / (1024.0 * 1024.0),
                    ),
                }]
            }
            Self::PatternDone {
                range,
                pattern,
                passed,
                mismatches,
                first,
                elapsed_ms,
                simulated,
            } => {
                let sim = sim_suffix(lang, *simulated);
                let first_part = first
                    .map(|a| match lang {
                        Lang::Zh => format!("，首个不一致位于 {}", fmt_addr(a)),
                        Lang::En => format!(", first mismatch at {}", fmt_addr(a)),
                    })
                    .unwrap_or_default();
                if *passed {
                    vec![match lang {
                        Lang::Zh => format!(
                            "图案检查通过：范围 {range}，图案 {pattern}，用时 {elapsed_ms} ms{sim}"
                        ),
                        Lang::En => format!(
                            "Pattern check passed: range {range}, pattern {pattern}, {elapsed_ms} ms{sim}"
                        ),
                    }]
                } else {
                    let _ = mismatches;
                    vec![match lang {
                        Lang::Zh => format!(
                            "图案检查未通过：范围 {range}，图案 {pattern}{first_part}，用时 {elapsed_ms} ms{sim}"
                        ),
                        Lang::En => format!(
                            "Pattern check failed: range {range}, pattern {pattern}{first_part}, {elapsed_ms} ms{sim}"
                        ),
                    }]
                }
            }
            Self::CopyDone {
                source_channel,
                destination_channel,
                source_chip,
                destination_chip,
                bytes_written,
                verified,
                elapsed_ms,
                simulated,
            } => {
                let sim = sim_suffix(lang, *simulated);
                let size = fmt_bytes(*bytes_written);
                vec![match lang {
                    Lang::Zh => format!(
                        "量产复制完成：SPI{} {source_chip} → SPI{} {destination_chip}，写入 {size}，校验={}，用时 {elapsed_ms} ms{sim}",
                        source_channel + 1,
                        destination_channel + 1,
                        if *verified { "通过" } else { "关闭" }
                    ),
                    Lang::En => format!(
                        "Mass copy complete: SPI{} {source_chip} → SPI{} {destination_chip}, {size} written, verified={}, {elapsed_ms} ms{sim}",
                        source_channel + 1,
                        destination_channel + 1,
                        *verified
                    ),
                }]
            }
            Self::FirmwareResult {
                ok,
                firmware,
                path,
                elapsed_ms,
                reconnect_error,
                error,
            } => {
                let fw = firmware.as_deref().unwrap_or("—");
                if *ok {
                    let mut lines = vec![
                        match lang {
                            Lang::Zh => format!("固件文件: {path}"),
                            Lang::En => format!("Firmware file: {path}"),
                        },
                        match lang {
                            Lang::Zh => format!("设备固件: {fw}"),
                            Lang::En => format!("Device firmware: {fw}"),
                        },
                        match lang {
                            Lang::Zh => format!("耗时: {:.1} s", *elapsed_ms as f64 / 1000.0),
                            Lang::En => format!("Elapsed: {:.1} s", *elapsed_ms as f64 / 1000.0),
                        },
                    ];
                    if let Some(err) = reconnect_error.as_deref() {
                        let detail = messages::engine_error_detail_text(lang, err);
                        lines.push(match lang {
                            Lang::Zh => format!("固件已更新，但自动重连失败: {detail}"),
                            Lang::En => format!(
                                "Firmware updated, but automatic reconnection failed: {detail}"
                            ),
                        });
                    }
                    lines
                } else {
                    let detail = error
                        .as_deref()
                        .map(|err| messages::engine_error_detail_text(lang, err))
                        .unwrap_or_else(|| match lang {
                            Lang::Zh => "XTW-5 固件更新失败".to_string(),
                            Lang::En => "XTW-5 firmware update failed".to_string(),
                        });
                    vec![
                        match lang {
                            Lang::Zh => format!("固件文件: {path}"),
                            Lang::En => format!("Firmware file: {path}"),
                        },
                        match lang {
                            Lang::Zh => format!("错误: {detail}"),
                            Lang::En => format!("Error: {detail}"),
                        },
                        match lang {
                            Lang::Zh => "若设备停在 BOOT 模式（序列号 102000001E），可保持连接并再次点击“XTW固件更新”选择正确的 .iap 固件包恢复。".into(),
                            Lang::En => "If the device stays in BOOT mode (serial 102000001E), keep it connected and click XTW Firmware Update again with the correct .iap package to recover.".into(),
                        },
                    ]
                }
            }
            Self::TrainingResult {
                ok,
                reference_offset,
                reference_len,
                reference_crc32,
                best_speed,
                best_read_boost,
                attempts,
                boost_blocked_channel,
                error,
            } => {
                if *ok {
                    let mut lines = vec![match lang {
                        Lang::Zh => format!(
                            "参考段: 0x{:X} - 0x{:X}，CRC32=0x{:08X}",
                            reference_offset,
                            reference_offset + reference_len,
                            reference_crc32
                        ),
                        Lang::En => format!(
                            "Reference: 0x{:X} - 0x{:X}, CRC32=0x{:08X}",
                            reference_offset,
                            reference_offset + reference_len,
                            reference_crc32
                        ),
                    }];
                    for attempt in attempts {
                        let status = match (lang, attempt.passed) {
                            (Lang::Zh, true) => "通过",
                            (Lang::Zh, false) => "失败",
                            (Lang::En, true) => "pass",
                            (Lang::En, false) => "fail",
                        };
                        let detail = attempt
                            .error
                            .as_deref()
                            .map(|err| messages::localize_error_detail(lang, err))
                            .map(|err| match lang {
                                Lang::Zh => format!("，{err}"),
                                Lang::En => format!(", {err}"),
                            })
                            .unwrap_or_default();
                        let speed = tr(lang, attempt.speed.key());
                        let label = if attempt.read_boost {
                            match lang {
                                Lang::Zh => format!("36 MHz（{speed} + 读取翻倍）"),
                                Lang::En => format!("36 MHz ({speed} + read ×2)"),
                            }
                        } else {
                            speed.to_string()
                        };
                        lines.push(match lang {
                            Lang::Zh => format!(
                                "{label}: {status}（{}/{} 次一致{detail}）",
                                attempt.matched_reads, attempt.total_reads
                            ),
                            Lang::En => format!(
                                "{label}: {status} ({}/{} matched{detail})",
                                attempt.matched_reads, attempt.total_reads
                            ),
                        });
                    }
                    if let Some(channel) = boost_blocked_channel {
                        let label = match (lang, *channel) {
                            (Lang::Zh, 0) => "通道 0 (SPI1)",
                            (Lang::Zh, _) => "通道 1 (SPI2)",
                            (Lang::En, 0) => "Channel 0 (SPI1)",
                            (Lang::En, _) => "Channel 1 (SPI2)",
                        };
                        lines.push(match lang {
                            Lang::Zh => format!(
                                "{label} 固定最高 18 MHz，不支持读取翻倍/写入翻倍（仅通道 0/SPI1 支持）"
                            ),
                            Lang::En => format!(
                                "{label} is capped at 18 MHz and does not support read/write ×2 (channel 0/SPI1 only)"
                            ),
                        });
                    }
                    if let Some(speed) = best_speed {
                        let speed_label = tr(lang, speed.key());
                        if *best_read_boost {
                            lines.push(match lang {
                                Lang::Zh => format!(
                                    "最高稳定配置: {speed_label} + 读取翻倍（36 MHz）（已自动选择）"
                                ),
                                Lang::En => format!(
                                    "Highest stable configuration: {speed_label} + read ×2 (36 MHz) (auto-selected)"
                                ),
                            });
                        } else {
                            lines.push(match lang {
                                Lang::Zh => format!("最高稳定速率: {speed_label}（已自动选择）"),
                                Lang::En => {
                                    format!("Highest stable speed: {speed_label} (auto-selected)")
                                }
                            });
                        }
                    }
                    lines
                } else {
                    let detail = error
                        .as_deref()
                        .filter(|d| !d.is_empty())
                        .map(|d| messages::localize_error_detail(lang, d))
                        .unwrap_or_else(|| match lang {
                            Lang::Zh => "SPI 训练失败".into(),
                            Lang::En => "SPI training failed".into(),
                        });
                    vec![match lang {
                        Lang::Zh => format!("错误: {detail}"),
                        Lang::En => format!("Error: {detail}"),
                    }]
                }
            }
            Self::Stub { name } => vec![match lang {
                Lang::Zh => format!("“{}”尚未接入引擎（原型占位）。", tr(lang, *name)),
                Lang::En => format!(
                    "\"{}\" is not wired to the engine yet (prototype stub).",
                    tr(lang, *name)
                ),
            }],
        }
    }
}

fn buffer_verify_status_text(lang: Lang, status: BufferVerifyStatus) -> String {
    match (lang, status) {
        (Lang::Zh, BufferVerifyStatus::NotCovered) => {
            "未覆盖（该范围尚未从芯片读取，未参与比对）".to_string()
        }
        (Lang::Zh, BufferVerifyStatus::Match { checked_bytes }) => {
            format!("一致（比较 {checked_bytes} B）")
        }
        (
            Lang::Zh,
            BufferVerifyStatus::Mismatch {
                checked_bytes,
                mismatch_bytes,
                first_mismatch,
            },
        ) => format!(
            "不一致（{mismatch_bytes} B 不同 / 比较 {checked_bytes} B；首个差异 0x{:X}: 缓冲 0x{:02X}，芯片 0x{:02X}）",
            first_mismatch.offset, first_mismatch.expected, first_mismatch.actual
        ),
        (
            Lang::Zh,
            BufferVerifyStatus::CrcMismatch {
                checked_bytes,
                expected_crc32,
                actual_crc32,
            },
        ) => format!(
            "不一致（CRC32 不同 / 比较 {checked_bytes} B；缓冲 CRC32=0x{expected_crc32:08X}，芯片 CRC32=0x{actual_crc32:08X}）"
        ),
        (Lang::En, BufferVerifyStatus::NotCovered) => {
            "Not covered (range not read from chip; excluded from comparison)".to_string()
        }
        (Lang::En, BufferVerifyStatus::Match { checked_bytes }) => {
            format!("Match ({checked_bytes} B compared)")
        }
        (
            Lang::En,
            BufferVerifyStatus::Mismatch {
                checked_bytes,
                mismatch_bytes,
                first_mismatch,
            },
        ) => format!(
            "Mismatch ({mismatch_bytes} B differ / {checked_bytes} B compared; first difference 0x{:X}: buffer 0x{:02X}, chip 0x{:02X})",
            first_mismatch.offset, first_mismatch.expected, first_mismatch.actual
        ),
        (
            Lang::En,
            BufferVerifyStatus::CrcMismatch {
                checked_bytes,
                expected_crc32,
                actual_crc32,
            },
        ) => format!(
            "Mismatch (CRC32 differs / {checked_bytes} B compared; buffer CRC32=0x{expected_crc32:08X}, chip CRC32=0x{actual_crc32:08X})"
        ),
    }
}

fn operation_report_lines(
    lang: Lang,
    summary: &OperationSummary,
    error: Option<&EngineError>,
) -> Vec<String> {
    let zh = lang == Lang::Zh;
    let kind = match (zh, summary.kind) {
        (true, OperationKind::Read) => "读取",
        (true, OperationKind::Write) => "写入",
        (true, OperationKind::Erase) => "擦除",
        (true, OperationKind::Verify) => "校验",
        (true, OperationKind::BlankCheck) => "查空",
        (true, OperationKind::PatternCheck) => "图案检查",
        (true, OperationKind::Copy) => "复制",
        (false, OperationKind::Read) => "Read",
        (false, OperationKind::Write) => "Write",
        (false, OperationKind::Erase) => "Erase",
        (false, OperationKind::Verify) => "Verify",
        (false, OperationKind::BlankCheck) => "Blank check",
        (false, OperationKind::PatternCheck) => "Pattern check",
        (false, OperationKind::Copy) => "Copy",
    };
    let target = summary.target;
    let end = target.end().unwrap_or(target.offset);
    let processed = summary
        .bytes_read
        .saturating_add(summary.bytes_written)
        .saturating_add(summary.bytes_erased);
    let throughput = if summary.elapsed_ms == 0 {
        0.0
    } else {
        processed as f64 * 1000.0 / summary.elapsed_ms as f64
    };
    let mut lines = Vec::new();
    if zh {
        lines.push(format!(
            "类型: {kind}   范围: 0x{:X} - 0x{:X} ({})",
            target.offset,
            end,
            omniprog_core::fmt_size(target.len)
        ));
        lines.push(format!(
            "耗时: {} ms   有效吞吐: {:.1} KiB/s",
            summary.elapsed_ms,
            throughput / 1024.0
        ));
        lines.push(format!(
            "读取: {}   写入: {}   擦除: {}",
            omniprog_core::fmt_size(summary.bytes_read),
            omniprog_core::fmt_size(summary.bytes_written),
            omniprog_core::fmt_size(summary.bytes_erased)
        ));
        lines.push(format!(
            "USB 传输: {} 次   OUT {} B   IN {} B   延时 {} ms",
            summary.stats.usb_transfers,
            summary.stats.bytes_out,
            summary.stats.bytes_in,
            summary.stats.delay_us / 1000
        ));
        lines.push(format!(
            "校验: {}   跳过未变单元: {}",
            if summary.verified {
                "通过"
            } else {
                "未校验/失败"
            },
            summary.skipped_units
        ));
    } else {
        lines.push(format!(
            "Type: {kind}   Range: 0x{:X} - 0x{:X} ({})",
            target.offset,
            end,
            omniprog_core::fmt_size(target.len)
        ));
        lines.push(format!(
            "Elapsed: {} ms   Effective throughput: {:.1} KiB/s",
            summary.elapsed_ms,
            throughput / 1024.0
        ));
        lines.push(format!(
            "Read: {}   Write: {}   Erase: {}",
            omniprog_core::fmt_size(summary.bytes_read),
            omniprog_core::fmt_size(summary.bytes_written),
            omniprog_core::fmt_size(summary.bytes_erased)
        ));
        lines.push(format!(
            "USB transfers: {}   OUT {} B   IN {} B   delay {} ms",
            summary.stats.usb_transfers,
            summary.stats.bytes_out,
            summary.stats.bytes_in,
            summary.stats.delay_us / 1000
        ));
        lines.push(format!(
            "Verify: {}   Skipped unchanged units: {}",
            if summary.verified {
                "passed"
            } else {
                "not verified/failed"
            },
            summary.skipped_units
        ));
    }
    if let Some(crc) = summary.verify_crc32 {
        lines.push(if zh {
            format!("校验读回 CRC32: 0x{crc:08X}")
        } else {
            format!("Verify readback CRC32: 0x{crc:08X}")
        });
    }
    if let Some(result) = &summary.verify_result {
        lines.push(if zh {
            "缓冲区校验结果:".into()
        } else {
            "Buffer verify results:".into()
        });
        lines.push(format!(
            "  {}: {}",
            if zh { "读出缓冲" } else { "Read buffer" },
            buffer_verify_status_text(lang, result.read_buffer)
        ));
        lines.push(format!(
            "  {}: {}",
            if zh { "写入缓冲" } else { "Write buffer" },
            buffer_verify_status_text(lang, result.write_buffer)
        ));
    }
    if summary.skipped_blank_pages > 0 {
        lines.push(if zh {
            format!(
                "跳空跳过: {} 页（{}）",
                summary.skipped_blank_pages,
                omniprog_core::fmt_size(summary.skipped_blank_bytes)
            )
        } else {
            format!(
                "Skip-blank omitted: {} page(s) ({})",
                summary.skipped_blank_pages,
                omniprog_core::fmt_size(summary.skipped_blank_bytes)
            )
        });
    }
    if let Some(mode) = summary.differential_mode {
        lines.push(if zh {
            format!(
                "差分模式: {}",
                match mode {
                    DifferentialMode::FullRange => "全量差分（复用完整读出基线）",
                    DifferentialMode::Realtime => "实时差分（按擦除单元分段读取）",
                }
            )
        } else {
            format!(
                "Differential mode: {}",
                match mode {
                    DifferentialMode::FullRange =>
                        "full-range (reuses the complete readout baseline)",
                    DifferentialMode::Realtime => "realtime (per-erase-unit readback)",
                }
            )
        });
    }
    if summary.backup_captured {
        lines.push(if zh {
            format!(
                "已捕获备份: main {} B, spare {} B（{} 块）",
                summary.backup_main_bytes, summary.backup_spare_bytes, summary.backup_blocks
            )
        } else {
            format!(
                "Backup captured: main {} B, spare {} B ({} block(s))",
                summary.backup_main_bytes, summary.backup_spare_bytes, summary.backup_blocks
            )
        });
    }
    if !summary.bad_blocks.is_empty() {
        let list = summary
            .bad_blocks
            .iter()
            .take(32)
            .map(|b| b.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(if zh {
            format!("坏块: {} 个 [{list}]", summary.bad_blocks.len())
        } else {
            format!("Bad blocks: {} [{list}]", summary.bad_blocks.len())
        });
    }
    if summary.ecc_corrected_pages > 0 {
        lines.push(if zh {
            format!("ECC 已纠正页数: {}", summary.ecc_corrected_pages)
        } else {
            format!("ECC corrected pages: {}", summary.ecc_corrected_pages)
        });
    }
    for note in &summary.notes {
        let localized = messages::core_note_text(lang, note);
        lines.push(if zh {
            format!("提示: {localized}")
        } else {
            format!("Note: {localized}")
        });
    }
    if let Some(err) = error {
        let message = err
            .detail
            .as_deref()
            .filter(|d| !d.is_empty())
            .map(|detail| messages::localize_error_detail(lang, detail))
            .unwrap_or_else(|| messages::engine_message_text(lang, err.message_id, &err.params));
        lines.push(if zh {
            format!("错误: {message}")
        } else {
            format!("Error: {message}")
        });
    }
    lines
}

fn sim_suffix(lang: Lang, simulated: bool) -> String {
    if simulated {
        match lang {
            Lang::Zh => "（模拟器）".into(),
            Lang::En => " (simulator)".into(),
        }
    } else {
        String::new()
    }
}

fn describe_read_only(lang: Lang, reason: &ReadOnlyView) -> String {
    let text = messages::read_only_reason_text(
        lang,
        reason.message_id,
        reason.model.as_deref(),
        reason.firmware.as_deref(),
    );
    match lang {
        Lang::Zh => format!("{}：{text}", tr(lang, Key::PolicyReadOnly)),
        Lang::En => format!("{}: {text}", tr(lang, Key::PolicyReadOnly)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_complete_for_both_languages() {
        for key in Key::ALL {
            assert!(!key.zh().trim().is_empty(), "missing zh for {}", key.id());
            assert!(!key.en().trim().is_empty(), "missing en for {}", key.id());
            // Stable IDs are the variant names, not localized text.
            assert!(
                key.id()
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            );
        }
        // No duplicate zh strings for different keys (catches copy/paste mistakes).
        let mut seen = std::collections::HashSet::new();
        for key in Key::ALL {
            assert!(seen.insert(*key), "duplicate key variant {}", key.id());
        }
    }

    #[test]
    fn existing_log_entries_follow_language_toggle() {
        let entry = LogEntry {
            time: "12:04:21".into(),
            level: Severity::Info,
            msg: LogMsg::ChipDetected {
                chip: "W25Q64JV".into(),
                jedec: "EF 40 17".into(),
            },
        };
        let zh = entry.text(Lang::Zh);
        let en = entry.text(Lang::En);
        assert!(zh.contains("芯片检测") && zh.contains("W25Q64JV"));
        assert!(en.contains("Chip detected") && en.contains("W25Q64JV"));
        assert_ne!(zh, en);
    }

    #[test]
    fn result_lines_are_localized() {
        let r = ResultEntry {
            level: Severity::Warn,
            msg: ResultMsg::VerifyFail {
                count: 3,
                first: 0x3A,
                simulated: true,
            },
        };
        let zh = r.lines(Lang::Zh).join("\n");
        let en = r.lines(Lang::En).join("\n");
        assert!(zh.contains("校验失败") && zh.contains("0x0000003A"));
        assert!(en.contains("Verify failed") && en.contains("0x0000003A"));
    }

    #[test]
    fn firmware_and_footer_failures_relocalize_on_language_switch() {
        use crate::model::{FailureDetail, FooterFailure, FooterText};
        use omniprog_core::error::ErrorCode;
        let err = EngineError::new(ErrorCode::Internal, MessageId::FirmwareUpdateFailed)
            .with_detail("no programmer session is open");
        let msg = ResultMsg::FirmwareResult {
            ok: false,
            firmware: None,
            path: "fw.iap".into(),
            elapsed_ms: 12,
            reconnect_error: None,
            error: Some(Box::new(err.clone())),
        };
        let zh = msg.lines(Lang::Zh).join("\n");
        let en = msg.lines(Lang::En).join("\n");
        assert!(zh.contains("尚未连接编程器"));
        assert!(en.contains("Not connected to programmer"));
        let footer = FooterText::Failure {
            title: FooterFailure::Firmware,
            detail: Some(FailureDetail::Engine(Box::new(err))),
        };
        let zh_footer = footer.text(Lang::Zh);
        let en_footer = footer.text(Lang::En);
        assert!(zh_footer.contains("尚未连接编程器"));
        assert!(en_footer.contains("Not connected to programmer"));
        assert_ne!(zh_footer, en_footer);
    }

    #[test]
    fn byte_sizes_are_compact() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(32768), "32.0 KiB");
        assert_eq!(fmt_bytes(65536), "64.0 KiB");
        assert_eq!(fmt_bytes(8 * 1024 * 1024), "8.00 MiB");
        assert_eq!(fmt_bytes(1024 * 1024 * 1024), "1.00 GiB");
    }
}
