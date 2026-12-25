// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Pure-Rust WinUI 3 front-end built on `windows-reactor` 0.101.
//!
//! The UI thread only renders state and forwards messages. All device, file
//! and protocol work is executed by the `service` worker thread.

mod clipboard;
mod i18n;
mod service;

use i18n::Language;
use omniprog_core::model::ChipFamily;
use omniprog_core::range::ByteRange;
use omniprog_core::security::SecurityRegisterSpec;
use omniprog_core::{MemoryPattern, SpiChannelSetting, SpiSpeed, SpiVcc, crc32, fmt_size};
use omniprog_transport::{CH341A_PROFILES, DriverBackend, XTW5_PROFILES};
use service::{
    BufferRegion, BufferSideSnapshot, BufferSnapshot, BufferSource, ChipRow, Command,
    ConfirmAction, Event, EventSink, ServiceHandle,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use windows_pickers::{OpenFilePicker, SaveFilePicker};
use windows_reactor::*;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED,
    LoadImageW, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SendMessageW, WM_SETICON,
};

/// Resource ID of the embedded multi-size application icon (see build.rs).
const APP_ICON_RESOURCE_ID: u32 = 1;
/// Small RGBA PNG used for the in-window title-bar logo.
const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/omniprog-256.png");
const HEX_ROW_BYTES: usize = 16;
const HEX_WINDOW_ROWS: usize = 512; // rows kept realized at once around the viewport
const HEX_PREFETCH_ROWS: usize = 128;
/// Coalesce scrollbar drags that jump far outside the current row window.
const HEX_SCROLL_THROTTLE: Duration = Duration::from_millis(34);
const HEX_ROW_HEIGHT: f64 = 18.0;
const HEX_ADDR_WIDTH: f64 = 76.0;
/// Per-byte column width in single/wide HEX layouts. Sized so the gap
/// between the last HEX byte and ASCII matches the offset-to-HEX gap in the
/// 12 DIP Cascadia Mono/Consolas font.
const HEX_CELL_WIDTH: f64 = 21.75;
const HEX_ASCII_WIDTH: f64 = 126.0;
const HEX_COMPACT_ADDR_WIDTH: f64 = 72.0;
const HEX_COMPACT_CELL_WIDTH: f64 = 22.0;
const HEX_FONT: &str = "Cascadia Mono, Consolas";
/// Compact dual-column layout (hex bytes only) needs this client width.
const DUAL_BUFFER_MIN_WIDTH: f64 = 1128.0;
/// Wide dual-column layout also shows the ASCII pane on each side.
const DUAL_BUFFER_FULL_WIDTH: f64 = 1536.0;
const TOP_BAR_CONTROL_SPACING: f64 = 4.0;
const TOP_BAR_GROUP_SPACING: f64 = 6.0;
/// Unified font size for top-bar labels, dropdown values and buttons.
const TOP_BAR_FONT_SIZE: f64 = 14.0;
const LOG_CAP: usize = 300;
const CHIP_PAGE_LIMIT: usize = 150;
/// Overlay scrollbars cover the right edge of scroll content; reserve this
/// gutter in every scroll container so wrapped text is never obscured.
const SCROLLBAR_GUTTER: f64 = 14.0;
/// System caption buttons (minimize/maximize/close) occupy the rightmost
/// 3 × 46 DIP of the title bar; reserve the same area so the pin button sits
/// directly beside Minimize instead of inside the TitleBar control's
/// right-header area (which WinUI separates by a min-drag-region gap).
const CAPTION_BUTTONS_WIDTH: f64 = 138.0;
const CAPTION_BUTTON_WIDTH: f64 = 46.0;
const CAPTION_BUTTON_HEIGHT: f64 = 32.0;

#[derive(Clone)]
struct InfoState {
    title: String,
    message: String,
    severity: InfoBarSeverity,
}

#[derive(Clone)]
struct ConfirmState {
    action: ConfirmAction,
    range: ByteRange,
    verify: bool,
    preserve_outside: bool,
    differential: bool,
    skip_blank: bool,
    lines: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadBoostRiskAction {
    EnableReadBoost,
    SelectSpiSpeed(usize),
}

#[derive(Clone)]
struct PendingConfirm {
    action: ConfirmAction,
    range: ByteRange,
    verify: bool,
    preserve_outside: bool,
    differential: bool,
    skip_blank: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutoStep {
    IdCheck,
    Erase,
    BlankCheck,
    Write,
    Verify,
}

impl AutoStep {
    fn label(self) -> &'static str {
        match self {
            Self::IdCheck => "ID 校验",
            Self::Erase => "擦除",
            Self::BlankCheck => "查空",
            Self::Write => "写入",
            Self::Verify => "校验",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HexTab {
    Main,
    Spare,
    Security(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BufferView {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HexEditTarget {
    Buffer(BufferRegion),
    Security(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RangeInputMode {
    OffsetLength,
    StartEnd,
}

/// Byte-level selection in the active hex view. `anchor` is the fixed end
/// (click / Shift+click origin) and `focus` is the active cursor end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HexSelection {
    anchor: usize,
    focus: usize,
}

impl HexSelection {
    fn point(offset: usize) -> Self {
        Self {
            anchor: offset,
            focus: offset,
        }
    }

    fn start(self) -> usize {
        self.anchor.min(self.focus)
    }

    fn end_inclusive(self) -> usize {
        self.anchor.max(self.focus)
    }

    fn end_exclusive(self) -> usize {
        self.end_inclusive().saturating_add(1)
    }

    fn len(self) -> usize {
        self.end_exclusive().saturating_sub(self.start())
    }

    fn contains(self, offset: usize) -> bool {
        offset >= self.start() && offset <= self.end_inclusive()
    }

    fn range(self) -> ByteRange {
        ByteRange::new(self.start() as u64, self.len() as u64)
    }

    fn row_bounds(self) -> (usize, usize) {
        (
            self.start() / HEX_ROW_BYTES,
            self.end_inclusive() / HEX_ROW_BYTES,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FillField {
    Offset,
    Length,
    Start,
    End,
    Value,
}

#[derive(Clone, Debug)]
struct FillDialogState {
    target: HexEditTarget,
    mode: RangeInputMode,
    offset_text: String,
    length_text: String,
    start_text: String,
    end_text: String,
    value_text: String,
}

#[derive(Clone, Debug)]
struct PatternCheckDialogState {
    range: ByteRange,
    dword: bool,
    value_text: String,
}

/// Window-space anchor captured when a byte row is pressed. Rows are refreshed
/// on selection changes, so dragging is polled from the cursor and left mouse
/// button instead of relying on pointer capture inside virtualized row content.
#[derive(Clone, Copy, Debug)]
struct HexDragState {
    row_start: usize,
    cell_width: f64,
    origin_window_x: f64,
    origin_window_y: f64,
    window_offset_x: f64,
    window_offset_y: f64,
    view: BufferView,
}

/// Row window currently published to the hex `VirtualSource`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HexWindowBounds {
    start_row: usize,
    window_rows: usize,
    total_rows: usize,
}

impl HexWindowBounds {
    fn new(start_row: usize, total_rows: usize) -> Self {
        Self {
            start_row,
            window_rows: total_rows.min(HEX_WINDOW_ROWS),
            total_rows,
        }
    }

    fn needs_shift(self, metrics: ScrollViewMetrics) -> bool {
        if self.total_rows == 0 || self.window_rows == 0 {
            return false;
        }
        let (first_visible, visible_end) = hex_visible_row_span(metrics);
        let first_visible = first_visible.min(self.total_rows - 1);
        let visible_end = visible_end.min(self.total_rows);
        first_visible < self.start_row
            || visible_end > self.start_row.saturating_add(self.window_rows)
    }
}

/// Shared between the native `ScrollView` observer and the component.
///
/// Most scroll events happen entirely inside the active row window and must not
/// wake the component (which re-renders the whole app view). Requests are
/// coalesced while one is queued, then throttled during fast scrollbar drags.
#[derive(Default)]
struct HexScrollBridge {
    bounds: HexWindowBounds,
    latest: Option<ScrollViewMetrics>,
    pending: bool,
    cooldown: bool,
}

fn hex_visible_row_span(metrics: ScrollViewMetrics) -> (usize, usize) {
    let first_visible = (metrics.vertical_offset / HEX_ROW_HEIGHT).floor().max(0.0) as usize;
    let viewport_rows = ((metrics.viewport_height / HEX_ROW_HEIGHT).ceil() as usize).max(1);
    (
        first_visible,
        first_visible
            .saturating_add(viewport_rows)
            .saturating_add(1),
    )
}

fn mix_revision(hash: u64, value: u64) -> u64 {
    hash ^ value
        .wrapping_add(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(hash << 6)
        .wrapping_add(hash >> 2)
}

#[allow(clippy::too_many_arguments)]
fn hex_source_revision(
    data_rev: u64,
    dark: bool,
    layout_mode: u8,
    start_row: usize,
    total_rows: usize,
    selection: Option<(usize, usize)>,
    pending_nibble: Option<(usize, u8)>,
    buffer_ptr: u64,
    write_buffer_ptr: u64,
) -> u64 {
    let mut rev = mix_revision(0x243F_6A88_85A3_08D3, data_rev);
    rev = mix_revision(rev, buffer_ptr);
    rev = mix_revision(rev, write_buffer_ptr);
    rev = mix_revision(rev, u64::from(dark));
    rev = mix_revision(rev, u64::from(layout_mode));
    rev = mix_revision(rev, start_row as u64);
    rev = mix_revision(rev, total_rows as u64);
    rev = match selection {
        Some((anchor, focus)) => {
            let rev = mix_revision(rev, (anchor as u64).wrapping_add(1));
            mix_revision(rev, (focus as u64).wrapping_add(1))
        }
        None => mix_revision(rev, 0),
    };
    match pending_nibble {
        Some((offset, high)) => {
            let rev = mix_revision(rev, (offset as u64).wrapping_add(1));
            mix_revision(rev, high as u64)
        }
        None => mix_revision(rev, 0),
    }
}

#[derive(Clone)]
struct SecurityTabData {
    data: Arc<Vec<u8>>,
    elapsed_ms: u64,
    modified: bool,
    revision: u64,
}

#[derive(Clone)]
enum Message {
    Service(Event),
    // Connection
    TransportChanged(Option<usize>),
    ProfileChanged(Option<usize>),
    SpiSpeedChanged(Option<usize>),
    ChannelChanged(Option<usize>),
    SpiVccChanged(Option<usize>),
    TrainXtwSpi,
    ReadBoostChanged(Option<bool>),
    WriteBoostChanged(Option<bool>),
    PickXtwFirmware,
    XtwFirmwarePicked(Result<Option<PathBuf>, String>),
    XtwFirmwareConfirmClosed(ContentDialogResult),
    XtwReadBoostRiskClosed(ContentDialogResult),
    ToggleXtwCopyDirection,
    RunXtwCopy,
    DeviceChanged(Option<usize>),
    RefreshDevices,
    AutoProbe,
    Connect,
    Disconnect,
    // Chip database / detection
    ChipQueryChanged(String),
    ToggleSourceDetails,
    FamilyChanged(Option<usize>),
    SearchChips,
    ChipPicked(Option<usize>),
    CandidatePicked(Option<usize>),
    DetectChip,
    DetectNor,
    DetectNand,
    ProbeI2c,
    // Range / buffer / operations
    OffsetChanged(String),
    LengthChanged(String),
    StartChanged(String),
    EndChanged(String),
    ToggleRangeMode,
    SetFullRange,
    JumpHexView,
    Read,
    BlankCheck,
    OpenPatternCheck,
    PatternDwordChanged(Option<bool>),
    PatternValueChanged(String),
    PatternDialogClosed(ContentDialogResult),
    Verify,
    PickLoadFile,
    LoadFilePicked(Result<Option<PathBuf>, String>),
    PickSaveFile,
    SaveFilePicked(Result<Option<PathBuf>, String>),
    CopyReadToWrite,
    SelectBufferView(BufferView),
    RequestWrite,
    RequestErase,
    ConfirmClosed(ContentDialogResult),
    VerifyChanged(Option<bool>),
    DifferentialChanged(Option<bool>),
    SkipBlankChanged(Option<bool>),
    SelectHexTab(HexTab),
    RefreshSecurity,
    WriteSecurityRegister,
    EraseSecurityRegister,
    HexSelectByte {
        offset: usize,
        extend: bool,
        view: BufferView,
        origin_window_x: f64,
        origin_window_y: f64,
        press_window_x: f64,
        press_window_y: f64,
        row_start: usize,
        cell_width: f64,
    },
    HexDragTick,
    WindowHandleReady(isize),
    HexRightClick {
        offset: usize,
        view: BufferView,
    },
    HexKey(KeyEventInfo),
    HexChar(u16),
    HexContextAction(String),
    FillOffsetChanged(String),
    FillLengthChanged(String),
    FillStartChanged(String),
    FillEndChanged(String),
    FillValueChanged(String),
    ToggleFillRangeMode,
    FillDialogClosed(ContentDialogResult),
    CancelOperation,
    // Auto sequence
    ToggleAutoPanel,
    AutoIdChanged(Option<bool>),
    AutoEraseChanged(Option<bool>),
    AutoBlankChanged(Option<bool>),
    AutoWriteChanged(Option<bool>),
    AutoVerifyChanged(Option<bool>),
    RunAuto,
    // Misc
    ReadSfdp,
    ScanBadBlocks,
    Benchmark,
    DismissInfo,
    ToggleAlwaysOnTop,
    ToggleLanguage,
    // Output scroll panes
    LogScroll(ScrollViewMetrics),
    DetailScroll(ScrollViewMetrics),
    HexScroll,
    HexScrollTick,
    ScrollLogsToBottom,
    ScrollDetailsToBottom,
    // UI environment
    ColorSchemeChanged(ColorScheme),
    WindowSizeChanged(WindowSize),
}

#[derive(Clone)]
struct ChannelUiState {
    selected_chip: Option<ChipRow>,
    buffer: Option<BufferSnapshot>,
    buffer_view: BufferView,
    range_mode: RangeInputMode,
    offset_text: String,
    length_text: String,
    start_text: String,
    end_text: String,
    detection_candidates: Vec<ChipRow>,
    candidate_index: Option<usize>,
    detection_summary: String,
    chip_index: Option<usize>,
    security_data: Vec<Option<SecurityTabData>>,
    security_loading: Option<usize>,
    has_backup: bool,
    source_details_open: bool,
    hex_window_start_row: usize,
    hex_selection: Option<HexSelection>,
    hex_pending_nibble: Option<(usize, u8)>,
    hex_tab: HexTab,
}

impl Default for ChannelUiState {
    fn default() -> Self {
        Self {
            selected_chip: None,
            buffer: None,
            buffer_view: BufferView::Write,
            range_mode: RangeInputMode::OffsetLength,
            offset_text: "0x0".into(),
            length_text: "0x100".into(),
            start_text: "0x0".into(),
            end_text: "0x100".into(),
            detection_candidates: Vec::new(),
            candidate_index: None,
            detection_summary: String::new(),
            chip_index: None,
            security_data: Vec::new(),
            security_loading: None,
            has_backup: false,
            source_details_open: false,
            hex_window_start_row: 0,
            hex_selection: None,
            hex_pending_nibble: None,
            hex_tab: HexTab::Main,
        }
    }
}

struct OmniProgApp {
    service: ServiceHandle,
    // Connection state
    connected: bool,
    connection_summary: String,
    transport_index: usize,
    profile_index: usize,
    spi_speed_index: usize,
    spi_speed_applied_index: usize,
    spi_speed_dirty: bool,
    /// XTW-5 selector top entry "Auto train": run SPI training and let it
    /// choose the base speed plus the optional 36 MHz read-boost mode.
    spi_auto_train: bool,
    channel_supported: bool,
    /// XTW-5 SPI channel selector index: 0=auto, 1=channel 0 (SPI1), 2=channel 1 (SPI2).
    channel_index: usize,
    channel_applied_index: usize,
    channel_active: Option<u8>,
    channel_available: [bool; 2],
    spi_vcc_index: usize,
    spi_vcc_applied_index: usize,
    vcc_override_supported: bool,
    read_boost_enabled: bool,
    read_boost_applied: bool,
    read_boost_supported: bool,
    write_boost_enabled: bool,
    write_boost_applied: bool,
    write_boost_supported: bool,
    fast_verify_supported: bool,
    devices: Vec<String>,
    device_index: Option<usize>,
    // Chip selection
    chip_query: String,
    family_index: usize,
    chips: Vec<ChipRow>,
    chips_total: usize,
    chip_index: Option<usize>,
    chip_combo: ElementRef<ComboBox>,
    chip_dropdown_open: bool,
    search_open_pending: bool,
    focus_chip_combo: bool,
    detection_candidates: Vec<ChipRow>,
    candidate_index: Option<usize>,
    detection_summary: String,
    selected_chip: Option<ChipRow>,
    source_details_open: bool,
    /// Independent UI state (chip selection, buffers, ranges, security data)
    /// for XTW-5 channel 0 (SPI1) and channel 1 (SPI2).
    channel_ui: [ChannelUiState; 2],
    ui_channel: usize,
    // Working buffers and range
    buffer: Option<BufferSnapshot>,
    buffer_view: BufferView,
    range_mode: RangeInputMode,
    offset_text: String,
    length_text: String,
    start_text: String,
    end_text: String,
    hex_window_start_row: usize,
    hex_scroll: ElementRef<ScrollView>,
    hex_scroll_bridge: Rc<RefCell<HexScrollBridge>>,
    hex_scroll_timer: Option<ComponentTimer>,
    _hex_scroll_obs: ElementObservation,
    hex_focus: ElementRef<Border>,
    hex_selection: Option<HexSelection>,
    hex_pending_nibble: Option<(usize, u8)>,
    hex_dragging: bool,
    hex_drag: Option<HexDragState>,
    hex_drag_timer: Option<ComponentTimer>,
    window_hwnd: isize,
    hex_tab: HexTab,
    security_data: Vec<Option<SecurityTabData>>,
    security_loading: Option<usize>,
    // Operation options and status
    verify_enabled: bool,
    differential_write: bool,
    skip_blank_write: bool,
    busy: bool,
    firmware_updating: bool,
    cancel_requested: bool,
    progress: f64,
    progress_text: String,
    progress_elapsed_ms: u64,
    progress_eta_ms: Option<u64>,
    progress_rate_bytes_per_sec: Option<f64>,
    progress_offset: Option<u64>,
    progress_segment: Option<ByteRange>,
    progress_chip_size: Option<u64>,
    info: Option<InfoState>,
    // Confirmation and output
    pending_confirm: Option<PendingConfirm>,
    pending_save_range: Option<ByteRange>,
    confirm: Option<ConfirmState>,
    xtw_firmware_confirm: Option<PathBuf>,
    xtw_read_boost_risk: Option<ReadBoostRiskAction>,
    fill_dialog: Option<FillDialogState>,
    pattern_check_dialog: Option<PatternCheckDialogState>,
    /// Production copy direction: 0 = SPI1(ch0) -> SPI2(ch1), 1 = reverse.
    xtw_copy_direction: usize,
    output_title: String,
    output_text: String,
    has_backup: bool,
    // Logs (chronological; the scroll pane exposes full history)
    logs: Vec<(u64, String)>,
    log_seq: u64,
    // Output scroll panes with auto-follow + history scrolling
    log_scroll: ElementRef<ScrollView>,
    detail_scroll: ElementRef<ScrollView>,
    log_metrics: ScrollViewMetrics,
    detail_metrics: ScrollViewMetrics,
    log_follow: bool,
    detail_follow: bool,
    log_scroll_pending: bool,
    detail_scroll_pending: bool,
    _log_scroll_obs: ElementObservation,
    _detail_scroll_obs: ElementObservation,
    // UI environment
    dark: bool,
    language: Language,
    window_width: f64,
    always_on_top: bool,
    // Auto sequence
    auto_panel_open: bool,
    auto_id_check: bool,
    auto_erase: bool,
    auto_blank_check: bool,
    auto_write: bool,
    auto_verify: bool,
    auto_queue: VecDeque<AutoStep>,
    auto_range: Option<ByteRange>,
}

impl OmniProgApp {
    /// Set of chip model/alias names visible in the UI (chip list, selected
    /// chip and detection candidates), used to highlight model names in logs.
    fn chip_model_set(&self) -> std::collections::HashSet<String> {
        let mut models = std::collections::HashSet::new();
        for row in &self.chips {
            push_summary_model_names(&row.summary, &mut models);
        }
        if let Some(chip) = &self.selected_chip {
            push_summary_model_names(&chip.summary, &mut models);
        }
        for row in &self.detection_candidates {
            push_summary_model_names(&row.summary, &mut models);
        }
        models
    }

    /// 检测结果行：芯片族正常显示、ID 黄色；候选数 >0 绿色、=0 红色。
    fn detection_summary_view(&self, dark: bool) -> RichTextBlock {
        let summary = i18n::string(&self.detection_summary);
        let (head, tail) = match summary.split_once('：') {
            Some(parts) => parts,
            None => (summary.as_str(), ""),
        };
        let status_color = if self.detection_candidates.is_empty() {
            log_color(LogKind::Error, dark).unwrap_or_else(|| ink_color(dark))
        } else {
            log_color(LogKind::Success, dark).unwrap_or_else(|| ink_color(dark))
        };
        let mut inlines: Vec<RichTextInline> = Vec::new();
        for token in log_tokens(head) {
            inlines.push(RichTextInline::Run(RichTextRun::colored(
                token.text,
                log_token_color(token.kind, ink_color(dark), dark),
            )));
        }
        if !tail.is_empty() {
            inlines.push(RichTextInline::Run(RichTextRun::colored(
                format!("：{tail}"),
                status_color,
            )));
        }
        RichTextBlock::new()
            .paragraphs(RichText::new(vec![RichTextParagraph::new(inlines)]))
            .font_size(12.5)
            .text_wrapping(TextWrapping::Wrap)
    }

    fn push_log(&mut self, text: String) {
        self.log_seq = self.log_seq.wrapping_add(1);
        self.logs.push((self.log_seq, text));
        if self.logs.len() > LOG_CAP {
            let excess = self.logs.len() - LOG_CAP;
            self.logs.drain(0..excess);
        }
        if self.log_follow {
            self.log_scroll_pending = true;
        }
    }

    fn update_output(&mut self, title: impl Into<String>, text: impl Into<String>) {
        self.output_title = title.into();
        self.output_text = text.into();
        if self.detail_follow {
            self.detail_scroll_pending = true;
        }
    }

    fn show_info(&mut self, title: &str, message: &str, severity: InfoBarSeverity) {
        self.info = Some(InfoState {
            title: title.to_string(),
            message: message.to_string(),
            severity,
        });
    }

    fn local_error(&mut self, title: &str, message: &str) {
        self.show_info(title, message, InfoBarSeverity::Error);
        self.push_log(format!("{title}: {message}"));
    }

    fn reset_overall_progress(&mut self) {
        self.progress_offset = None;
        self.progress_segment = None;
        self.progress_chip_size = self.selected_chip.as_ref().map(|chip| chip.size);
    }

    fn start_overall_progress(&mut self) {
        self.progress_offset = Some(0);
        self.progress_segment = None;
        if let Some(chip) = &self.selected_chip {
            self.progress_chip_size = Some(chip.size);
        }
    }

    fn start_busy(&mut self, label: &str) {
        self.busy = true;
        self.cancel_requested = false;
        self.progress = 0.0;
        self.progress_text = format!("{label}…");
        self.progress_elapsed_ms = 0;
        self.progress_eta_ms = None;
        self.progress_rate_bytes_per_sec = None;
        self.start_overall_progress();
    }

    fn start_auto_step(&mut self, step: AutoStep, range: ByteRange) {
        self.start_busy(&format!("自动：{}", step.label()));
        match step {
            AutoStep::IdCheck => {
                self.service.send(Command::VerifyChipId);
            }
            AutoStep::Erase => {
                self.service.send(Command::Erase {
                    range,
                    verify: false,
                    preserve_outside: true,
                });
            }
            AutoStep::BlankCheck => {
                self.service.send(Command::BlankCheck { range });
            }
            AutoStep::Write => {
                let differential = self.differential_write;
                self.service.send(Command::Write {
                    range,
                    verify: false,
                    differential,
                    skip_blank: self.skip_blank_write,
                    fast_verify: false,
                });
            }
            AutoStep::Verify => {
                self.service.send(Command::Verify {
                    range,
                    fast_verify: self.can_fast_verify(),
                });
            }
        }
    }

    fn run_auto(&mut self) {
        if self.busy || !self.connected || self.selected_chip.is_none() {
            return;
        }
        if (self.auto_erase || self.auto_write)
            && !self
                .selected_chip
                .as_ref()
                .is_some_and(|chip| chip.writable)
        {
            self.local_error("自动操作", "当前芯片为只读/不支持的协议，禁止擦除或写入");
            return;
        }
        let mut steps = VecDeque::new();
        if self.auto_id_check {
            steps.push_back(AutoStep::IdCheck);
        }
        if self.auto_erase {
            steps.push_back(AutoStep::Erase);
        }
        if self.auto_blank_check {
            steps.push_back(AutoStep::BlankCheck);
        }
        if self.auto_write {
            steps.push_back(AutoStep::Write);
        }
        if self.auto_verify {
            steps.push_back(AutoStep::Verify);
        }
        if steps.is_empty() {
            self.local_error(
                "自动操作",
                "请至少选择 ID 校验/擦除/查空/写入/校验 中的一项",
            );
            return;
        }
        if self.auto_write && self.buffer.is_none() {
            self.local_error("自动操作", "缓冲区不可用，无法写入");
            return;
        }
        let range = match self.parsed_range() {
            Ok(range) => range,
            Err(err) => {
                self.local_error("范围无效", &err);
                return;
            }
        };
        let sequence = steps
            .iter()
            .map(|step| step.label())
            .collect::<Vec<_>>()
            .join(" → ");
        self.push_log(format!(
            "自动操作开始: {sequence}，范围 0x{:X} - 0x{:X}",
            range.offset,
            range.end().unwrap_or(range.offset)
        ));
        if self.auto_write {
            match (self.differential_write, self.skip_blank_write) {
                (true, true) => self.push_log(
                    "自动写入步骤同时勾选跳空与差分：不会自动查空，直接按跳空写入执行；请确认芯片已为空（可启用自动序列中的查空步骤）"
                        .into(),
                ),
                (true, false) => {
                    if self.auto_erase {
                        self.push_log(
                            "自动序列包含擦除：擦除后芯片为全 FF，差分写入会自动跳过目标中的 FF 字节"
                                .into(),
                        );
                    } else {
                        self.push_log("自动写入步骤使用差分写入模式".into());
                    }
                }
                (false, true) => self.push_log(
                    "自动写入步骤使用跳空写入：从写入缓冲跳过全 FF 页并直接写入非空页（不读改写）"
                        .into(),
                ),
                (false, false) => {}
            }
        }
        self.auto_range = Some(range);
        self.auto_queue = steps;
        if let Some(step) = self.auto_queue.pop_front()
            && let Some(range) = self.auto_range
        {
            self.start_auto_step(step, range);
        }
    }

    fn send_search(&self) {
        let family = match self.family_index {
            1 => Some(ChipFamily::SpiNor),
            2 => Some(ChipFamily::I2cEeprom),
            3 => Some(ChipFamily::Microwire),
            4 => Some(ChipFamily::SpiNand),
            _ => None,
        };
        self.service.send(Command::SearchChips {
            query: self.chip_query.clone(),
            family,
            limit: CHIP_PAGE_LIMIT,
        });
    }

    fn set_range_fields(&mut self, offset: u64, length: u64) {
        self.offset_text = format!("0x{offset:X}");
        self.length_text = format!("0x{length:X}");
        self.start_text = format!("0x{offset:X}");
        self.end_text = format!("0x{:X}", offset.saturating_add(length));
    }

    fn sync_range_pair(&mut self, edited: RangeInputMode) {
        match edited {
            RangeInputMode::OffsetLength => {
                if let (Ok(offset), Ok(length)) =
                    (parse_num(&self.offset_text), parse_num(&self.length_text))
                    && let Some(end) = offset.checked_add(length)
                {
                    self.start_text = format!("0x{offset:X}");
                    self.end_text = format!("0x{end:X}");
                }
            }
            RangeInputMode::StartEnd => {
                if let (Ok(start), Ok(end)) =
                    (parse_num(&self.start_text), parse_num(&self.end_text))
                    && end >= start
                {
                    self.offset_text = format!("0x{start:X}");
                    self.length_text = format!("0x{:X}", end - start);
                }
            }
        }
    }

    fn range_start_text(&self) -> &str {
        match self.range_mode {
            RangeInputMode::OffsetLength => &self.offset_text,
            RangeInputMode::StartEnd => &self.start_text,
        }
    }

    fn parsed_range(&self) -> Result<ByteRange, String> {
        let (first, second) = match self.range_mode {
            RangeInputMode::OffsetLength => (&self.offset_text, &self.length_text),
            RangeInputMode::StartEnd => (&self.start_text, &self.end_text),
        };
        let range = parse_range_inputs(self.range_mode, first, second)?;
        if let Some(chip) = &self.selected_chip {
            range
                .validate(chip.size, "范围")
                .map_err(|e| e.to_string())?;
        }
        Ok(range)
    }

    fn security_register_count(&self) -> usize {
        self.selected_chip
            .as_ref()
            .map_or(0, |chip| chip.security_registers.len())
    }

    fn active_snapshot(&self) -> Option<&BufferSideSnapshot> {
        let snapshot = self.buffer.as_ref()?;
        Some(match self.buffer_view {
            BufferView::Read => &snapshot.read,
            BufferView::Write => &snapshot.write,
        })
    }

    fn active_buffer_label(&self) -> &'static str {
        match self.buffer_view {
            BufferView::Read => "读出缓冲",
            BufferView::Write => "写入缓冲",
        }
    }

    fn active_view(&self) -> Option<Arc<Vec<u8>>> {
        match self.hex_tab {
            HexTab::Main => self
                .active_snapshot()
                .map(|snapshot| Arc::clone(&snapshot.data)),
            HexTab::Spare => self
                .active_snapshot()
                .filter(|snapshot| !snapshot.spare.is_empty())
                .map(|snapshot| Arc::clone(&snapshot.spare)),
            HexTab::Security(index) => self
                .security_data
                .get(index)
                .and_then(|slot| slot.as_ref())
                .map(|tab| Arc::clone(&tab.data)),
        }
    }

    fn dual_buffer_layout(&self) -> bool {
        self.window_width >= DUAL_BUFFER_MIN_WIDTH
            && self.buffer.is_some()
            && matches!(self.hex_tab, HexTab::Main | HexTab::Spare)
    }

    fn dual_buffer_ascii(&self) -> bool {
        self.window_width >= DUAL_BUFFER_FULL_WIDTH
    }

    fn hex_layout_mode(&self) -> u8 {
        if !self.dual_buffer_layout() {
            0
        } else if self.dual_buffer_ascii() {
            2
        } else {
            1
        }
    }

    fn has_spare_view(&self) -> bool {
        let Some(snapshot) = &self.buffer else {
            return false;
        };
        if self.dual_buffer_layout() {
            !snapshot.read.spare.is_empty() || !snapshot.write.spare.is_empty()
        } else {
            let side = match self.buffer_view {
                BufferView::Read => &snapshot.read,
                BufferView::Write => &snapshot.write,
            };
            !side.spare.is_empty()
        }
    }

    fn active_view_len(&self) -> usize {
        if self.dual_buffer_layout() {
            let Some(snapshot) = &self.buffer else {
                return 0;
            };
            return match self.hex_tab {
                HexTab::Spare => snapshot.read.spare.len().max(snapshot.write.spare.len()),
                _ => snapshot.read.data.len().max(snapshot.write.data.len()),
            };
        }
        self.active_view().map(|data| data.len()).unwrap_or(0)
    }

    fn clear_hex_selection(&mut self) {
        self.hex_selection = None;
        self.hex_pending_nibble = None;
        self.end_hex_drag();
    }

    fn clamp_hex_selection(&mut self) {
        let len = self.active_view_len();
        if len == 0 {
            self.clear_hex_selection();
            return;
        }
        if let Some(selection) = &mut self.hex_selection {
            selection.anchor = selection.anchor.min(len - 1);
            selection.focus = selection.focus.min(len - 1);
        }
        if let Some((offset, _)) = self.hex_pending_nibble
            && offset >= len
        {
            self.hex_pending_nibble = None;
        }
    }

    fn current_hex_region(&self) -> Option<BufferRegion> {
        match self.hex_tab {
            HexTab::Main => Some(BufferRegion::Main),
            HexTab::Spare if self.has_spare_view() => Some(BufferRegion::Spare),
            _ => None,
        }
    }

    fn hex_edit_target(&self) -> Option<HexEditTarget> {
        if self.busy {
            return None;
        }
        if let HexTab::Security(index) = self.hex_tab {
            if self
                .security_data
                .get(index)
                .and_then(|slot| slot.as_ref())
                .is_some()
            {
                return Some(HexEditTarget::Security(index));
            }
            return None;
        }
        if self.buffer_view != BufferView::Write {
            return None;
        }
        self.current_hex_region().map(HexEditTarget::Buffer)
    }

    fn edit_security_byte(&mut self, index: usize, offset: usize, byte: u8) -> bool {
        let Some(Some(tab)) = self.security_data.get_mut(index) else {
            return false;
        };
        let data = Arc::make_mut(&mut tab.data);
        if offset >= data.len() {
            return false;
        }
        data[offset] = byte;
        tab.modified = true;
        tab.revision = tab.revision.wrapping_add(1);
        true
    }

    fn edit_security_paste(
        &mut self,
        index: usize,
        offset: usize,
        bytes: &[u8],
        insert: bool,
    ) -> Option<usize> {
        let tab = self.security_data.get_mut(index)?.as_mut()?;
        let data = Arc::make_mut(&mut tab.data);
        let original_len = data.len();
        if offset > original_len {
            return None;
        }
        let written = if insert {
            let take = bytes.len().min(original_len.saturating_sub(offset));
            if take == 0 {
                return None;
            }
            data.splice(offset..offset, bytes[..take].iter().copied());
            data.truncate(original_len);
            take
        } else {
            let take = bytes.len().min(original_len.saturating_sub(offset));
            if take == 0 {
                return None;
            }
            data[offset..offset + take].copy_from_slice(&bytes[..take]);
            take
        };
        tab.modified = true;
        tab.revision = tab.revision.wrapping_add(1);
        Some(written)
    }

    fn edit_security_fill(&mut self, index: usize, range: ByteRange, value: u8) -> bool {
        let Some(Some(tab)) = self.security_data.get_mut(index) else {
            return false;
        };
        let data = Arc::make_mut(&mut tab.data);
        let len = data.len();
        let start = (range.offset as usize).min(len);
        let end = range
            .offset
            .checked_add(range.len)
            .map(|v| (v as usize).min(len))
            .unwrap_or(len);
        if start >= end {
            return false;
        }
        data[start..end].fill(value);
        tab.modified = true;
        tab.revision = tab.revision.wrapping_add(1);
        true
    }

    fn set_range_fields_from_selection(&mut self) {
        if let Some(selection) = self.hex_selection
            && !matches!(self.hex_tab, HexTab::Security(_))
        {
            self.set_range_fields(selection.start() as u64, selection.len() as u64);
        }
    }

    fn select_buffer_view(&mut self, view: BufferView) {
        self.buffer_view = view;
        if matches!(self.hex_tab, HexTab::Security(_)) {
            self.hex_tab = HexTab::Main;
        }
        if matches!(self.hex_tab, HexTab::Spare) && !self.has_spare_view() {
            self.hex_tab = HexTab::Main;
        }
        self.clear_hex_selection();
        self.hex_window_start_row = 0;
        self.clamp_hex_window();
    }

    /// Follow the action that produced/focused a buffer. In single-column
    /// mode this automatically shows the matching buffer; the scroll position
    /// is preserved unless the visible tab has to fall back to main storage.
    fn focus_buffer_view(&mut self, view: BufferView) {
        self.buffer_view = view;
        let switch_to_main = matches!(self.hex_tab, HexTab::Security(_))
            || (matches!(self.hex_tab, HexTab::Spare) && !self.has_spare_view());
        if switch_to_main {
            self.hex_tab = HexTab::Main;
            self.clear_hex_selection();
            self.hex_window_start_row = 0;
            self.clamp_hex_window();
        }
    }

    fn active_row_count(&self) -> usize {
        let dual = self.dual_buffer_layout();
        if dual {
            let Some(snapshot) = &self.buffer else {
                return 0;
            };
            let len = match self.hex_tab {
                HexTab::Spare => snapshot.read.spare.len().max(snapshot.write.spare.len()),
                _ => snapshot.read.data.len().max(snapshot.write.data.len()),
            };
            return len.div_ceil(HEX_ROW_BYTES);
        }
        self.active_view()
            .map(|data| data.len().div_ceil(HEX_ROW_BYTES))
            .unwrap_or(0)
    }

    fn window_start_for_row(&self, row: usize) -> usize {
        let total = self.active_row_count();
        let window_rows = total.min(HEX_WINDOW_ROWS);
        let max_start = total.saturating_sub(window_rows);
        row.saturating_sub(HEX_PREFETCH_ROWS).min(max_start)
    }

    fn apply_hex_scroll_metrics(&mut self, metrics: ScrollViewMetrics) -> bool {
        let total = self.active_row_count();
        if total == 0 {
            let changed = self.hex_window_start_row != 0;
            self.hex_window_start_row = 0;
            return changed;
        }
        let (first_visible, visible_end) = hex_visible_row_span(metrics);
        let first_visible = first_visible.min(total - 1);
        let visible_end = visible_end.min(total);
        let window_rows = total.min(HEX_WINDOW_ROWS);
        let max_start = total.saturating_sub(window_rows);
        let start = self.hex_window_start_row.min(max_start);
        if first_visible < start || visible_end > start.saturating_add(window_rows) {
            let next = first_visible
                .saturating_sub(HEX_PREFETCH_ROWS)
                .min(max_start);
            let changed = next != self.hex_window_start_row;
            self.hex_window_start_row = next;
            changed
        } else if self.hex_window_start_row != start {
            self.hex_window_start_row = start;
            true
        } else {
            false
        }
    }

    fn handle_hex_scroll_request(&mut self, context: &ComponentContext<Self>) {
        let metrics = {
            let mut bridge = self.hex_scroll_bridge.borrow_mut();
            bridge.pending = false;
            bridge.latest
        };
        let changed = metrics.is_some_and(|metrics| self.apply_hex_scroll_metrics(metrics));
        if changed {
            self.start_hex_scroll_cooldown(context);
        }
    }

    fn handle_hex_scroll_tick(&mut self, context: &ComponentContext<Self>) {
        self.hex_scroll_timer = None;
        let (metrics, needs_shift) = {
            let mut bridge = self.hex_scroll_bridge.borrow_mut();
            bridge.cooldown = false;
            let metrics = bridge.latest;
            let needs_shift = metrics.is_some_and(|metrics| bridge.bounds.needs_shift(metrics));
            (metrics, needs_shift)
        };
        if needs_shift
            && let Some(metrics) = metrics
            && self.apply_hex_scroll_metrics(metrics)
        {
            self.start_hex_scroll_cooldown(context);
        }
    }

    fn start_hex_scroll_cooldown(&mut self, context: &ComponentContext<Self>) {
        self.hex_scroll_bridge.borrow_mut().cooldown = true;
        self.hex_scroll_timer =
            Some(context.set_timeout(HEX_SCROLL_THROTTLE, Message::HexScrollTick));
    }

    fn set_hex_scroll_bounds(&self, start_row: usize, total_rows: usize) {
        self.hex_scroll_bridge.borrow_mut().bounds = HexWindowBounds::new(start_row, total_rows);
    }

    fn select_hex_tab(&mut self, tab: HexTab) {
        let allowed = match tab {
            HexTab::Main => true,
            HexTab::Spare => self.has_spare_view(),
            HexTab::Security(index) => index < self.security_register_count(),
        };
        if !allowed {
            return;
        }
        self.hex_tab = tab;
        self.clear_hex_selection();
        self.hex_window_start_row = 0;
        self.clamp_hex_window();
        if let HexTab::Security(index) = tab {
            let loaded = self
                .security_data
                .get(index)
                .and_then(|slot| slot.as_ref())
                .is_some();
            if !loaded && self.connected && !self.busy && self.selected_chip.is_some() {
                self.request_security_register(index);
            }
        }
    }

    fn apply_security_tab_event(
        &mut self,
        index: usize,
        number: u8,
        address: u16,
        data: Arc<Vec<u8>>,
        elapsed_ms: u64,
        action: &str,
    ) {
        let revision = self
            .security_data
            .get(index)
            .and_then(|slot| slot.as_ref())
            .map_or(1, |tab| tab.revision.wrapping_add(1));
        if self.security_data.len() <= index {
            self.security_data.resize(index + 1, None);
        }
        self.security_data[index] = Some(SecurityTabData {
            data: Arc::clone(&data),
            elapsed_ms,
            modified: false,
            revision,
        });
        self.security_loading = None;
        self.busy = false;
        self.cancel_requested = false;
        self.progress = 100.0;
        self.progress_text = format!("安全寄存器 {number} {action}");
        self.progress_elapsed_ms = elapsed_ms;
        self.progress_eta_ms = None;
        self.progress_rate_bytes_per_sec = if elapsed_ms > 0 {
            Some(data.len() as f64 * 1000.0 / elapsed_ms as f64)
        } else {
            None
        };
        self.progress_offset = None;
        self.progress_segment = None;
        let text = format!(
            "地址: 0x{address:04X}\n大小: {} B\n耗时: {elapsed_ms} ms\n安全寄存器 {number} {action}，数据已显示在 HEX 预览的“安全寄存器 {number}”页签。",
            data.len()
        );
        self.update_output(format!("安全寄存器 {number} {action}"), text);
        self.info = None;
        self.clear_hex_selection();
        self.hex_window_start_row = 0;
        self.clamp_hex_window();
    }

    fn request_security_register(&mut self, index: usize) {
        if self.busy || !self.connected {
            return;
        }
        let Some(chip) = self.selected_chip.as_ref() else {
            return;
        };
        let Some(reg) = chip.security_registers.get(index) else {
            return;
        };
        let number = reg.number;
        self.start_busy(&format!("读取安全寄存器 {number}"));
        self.security_loading = Some(index);
        self.service.send(Command::ReadSecurityRegister { index });
    }

    fn refresh_security(&mut self) {
        if let HexTab::Security(index) = self.hex_tab {
            self.request_security_register(index);
        }
    }

    fn request_write_security_register(&mut self) {
        if self.busy || !self.connected {
            return;
        }
        let HexTab::Security(index) = self.hex_tab else {
            return;
        };
        let Some(reg) = self
            .selected_chip
            .as_ref()
            .and_then(|chip| chip.security_registers.get(index))
            .cloned()
        else {
            return;
        };
        let Some(tab) = self.security_data.get(index).and_then(|slot| slot.as_ref()) else {
            self.local_error("写入安全寄存器失败", "安全寄存器尚未读取");
            return;
        };
        let data = tab.data.as_ref().clone();
        self.start_busy(&format!("写入安全寄存器 {}", reg.number));
        self.service
            .send(Command::WriteSecurityRegister { index, data });
    }

    fn request_erase_security_register(&mut self) {
        if self.busy || !self.connected {
            return;
        }
        let HexTab::Security(index) = self.hex_tab else {
            return;
        };
        let Some(reg) = self
            .selected_chip
            .as_ref()
            .and_then(|chip| chip.security_registers.get(index))
            .cloned()
        else {
            return;
        };
        if !self
            .selected_chip
            .as_ref()
            .is_some_and(|chip| chip.security_erase_supported)
        {
            self.local_error(
                "擦除安全寄存器失败",
                "当前芯片的安全寄存器配置不支持擦除命令",
            );
            return;
        }
        self.start_busy(&format!("擦除安全寄存器 {}", reg.number));
        self.service.send(Command::EraseSecurityRegister { index });
    }

    fn handle_log_scroll(&mut self, metrics: ScrollViewMetrics) {
        let previous = self.log_metrics;
        let max_offset = (metrics.extent_height - metrics.viewport_height).max(0.0);
        let at_bottom = metrics.vertical_offset >= max_offset - 2.0;
        if metrics.vertical_offset + 2.0 < previous.vertical_offset {
            self.log_follow = false;
            self.log_scroll_pending = false;
        }
        if at_bottom {
            self.log_follow = true;
            self.log_scroll_pending = false;
        }
        self.log_metrics = metrics;
        if self.log_follow && self.log_scroll_pending && !at_bottom {
            let _ = self.log_scroll.request_scroll_to(
                metrics.horizontal_offset,
                max_offset,
                false,
                |_| {},
            );
        }
    }

    fn handle_detail_scroll(&mut self, metrics: ScrollViewMetrics) {
        let previous = self.detail_metrics;
        let max_offset = (metrics.extent_height - metrics.viewport_height).max(0.0);
        let at_bottom = metrics.vertical_offset >= max_offset - 2.0;
        if metrics.vertical_offset + 2.0 < previous.vertical_offset {
            self.detail_follow = false;
            self.detail_scroll_pending = false;
        }
        if at_bottom {
            self.detail_follow = true;
            self.detail_scroll_pending = false;
        }
        self.detail_metrics = metrics;
        if self.detail_follow && self.detail_scroll_pending && !at_bottom {
            let _ = self
                .detail_scroll
                .request_scroll_to(0.0, max_offset, false, |_| {});
        }
    }

    fn scroll_logs_to_bottom(&mut self) {
        self.log_follow = true;
        self.log_scroll_pending = true;
        let max_offset =
            (self.log_metrics.extent_height - self.log_metrics.viewport_height).max(0.0);
        let _ = self
            .log_scroll
            .request_scroll_to(0.0, max_offset, false, |_| {});
    }

    fn scroll_details_to_bottom(&mut self) {
        self.detail_follow = true;
        self.detail_scroll_pending = true;
        let max_offset =
            (self.detail_metrics.extent_height - self.detail_metrics.viewport_height).max(0.0);
        let _ = self
            .detail_scroll
            .request_scroll_to(0.0, max_offset, false, |_| {});
    }

    fn clamp_hex_window(&mut self) {
        let total = self.active_row_count();
        if total == 0 {
            self.hex_window_start_row = 0;
        } else {
            let max_start = total.saturating_sub(total.min(HEX_WINDOW_ROWS));
            self.hex_window_start_row = self.hex_window_start_row.min(max_start);
        }
    }

    fn hex_require_editable(&mut self, action: &str) -> Option<HexEditTarget> {
        if let Some(target) = self.hex_edit_target() {
            return Some(target);
        }
        let message = if self.busy {
            "后台操作进行中，暂时无法编辑缓冲区"
        } else if let HexTab::Security(index) = self.hex_tab {
            if self
                .security_data
                .get(index)
                .and_then(|slot| slot.as_ref())
                .is_some()
            {
                "安全寄存器当前不可编辑"
            } else {
                "安全寄存器尚未读取，无法编辑"
            }
        } else if self.buffer_view == BufferView::Read {
            "读出缓冲为只读；请切换到写入缓冲或点击右侧写入缓冲列后再编辑"
        } else {
            "当前缓冲区不可编辑"
        };
        self.local_error(&format!("{action}失败"), message);
        None
    }

    fn end_hex_drag(&mut self) {
        self.hex_dragging = false;
        self.hex_drag = None;
        self.hex_drag_timer = None;
    }

    fn handle_hex_drag_tick(&mut self, context: &ComponentContext<Self>) {
        self.hex_drag_timer = None;
        if !self.hex_dragging {
            return;
        }
        if let Some((cursor_x, cursor_y)) = cursor_window_dip(self.window_hwnd)
            && let Some(drag) = self.hex_drag
        {
            self.hex_drag_window(
                cursor_x + drag.window_offset_x,
                cursor_y + drag.window_offset_y,
            );
        }
        if self.hex_dragging && left_button_down() {
            self.hex_drag_timer =
                Some(context.set_timeout(Duration::from_millis(16), Message::HexDragTick));
        } else {
            self.end_hex_drag();
        }
    }

    fn hex_select_byte(
        &mut self,
        offset: usize,
        extend: bool,
        view: BufferView,
        drag: Option<HexDragState>,
    ) {
        let len = self.active_view_len();
        if len == 0 {
            return;
        }
        let offset = offset.min(len - 1);
        self.buffer_view = view;
        if extend && let Some(selection) = self.hex_selection {
            self.hex_selection = Some(HexSelection {
                anchor: selection.anchor,
                focus: offset,
            });
        } else {
            self.hex_selection = Some(HexSelection::point(offset));
        }
        self.hex_pending_nibble = None;
        self.hex_dragging = drag.is_some();
        self.hex_drag = drag;
        self.set_range_fields_from_selection();
    }

    fn hex_drag_window(&mut self, window_x: f64, window_y: f64) {
        if !self.hex_dragging {
            return;
        }
        let Some(drag) = self.hex_drag else {
            return;
        };
        let len = self.active_view_len();
        if len == 0 {
            return;
        }
        let offset = hex_window_drag_offset(
            drag.row_start,
            drag.cell_width,
            drag.origin_window_x,
            drag.origin_window_y,
            window_x,
            window_y,
        )
        .min(len - 1);
        self.buffer_view = drag.view;
        if let Some(selection) = &mut self.hex_selection {
            if selection.focus == offset {
                return;
            }
            selection.focus = offset;
            let updated = *selection;
            self.hex_selection = Some(updated);
            self.hex_pending_nibble = None;
            self.set_range_fields_from_selection();
        }
    }

    fn hex_right_click(&mut self, offset: usize, view: BufferView) {
        let len = self.active_view_len();
        if len == 0 {
            return;
        }
        let offset = offset.min(len - 1);
        self.end_hex_drag();
        if let Some(selection) = self.hex_selection
            && selection.contains(offset)
        {
            return;
        }
        self.hex_select_byte(offset, false, view, None);
    }

    fn reveal_hex_offset(&mut self, offset: usize) {
        let total = self.active_row_count();
        if total == 0 {
            return;
        }
        let row = (offset / HEX_ROW_BYTES).min(total - 1);
        if row < self.hex_window_start_row
            || row >= self.hex_window_start_row.saturating_add(HEX_WINDOW_ROWS)
        {
            self.hex_window_start_row = self.window_start_for_row(row);
        }
        let metrics = self.hex_scroll_bridge.borrow().latest;
        if let Some(metrics) = metrics {
            let (first_visible, visible_end) = hex_visible_row_span(metrics);
            if row < first_visible || row >= visible_end {
                let viewport_rows = (metrics.viewport_height / HEX_ROW_HEIGHT).ceil().max(1.0);
                let target_row = (row as f64 - viewport_rows / 2.0).max(0.0);
                let _ = self.hex_scroll.request_scroll_to(
                    0.0,
                    target_row * HEX_ROW_HEIGHT,
                    false,
                    |_| {},
                );
            }
        } else {
            let _ =
                self.hex_scroll
                    .request_scroll_to(0.0, row as f64 * HEX_ROW_HEIGHT, false, |_| {});
        }
    }

    fn hex_navigate(&mut self, key: VirtualKey, modifiers: InputModifiers) {
        let len = self.active_view_len();
        if len == 0 {
            return;
        }
        let shift = modifiers.contains(InputModifiers::SHIFT);
        let control = modifiers.contains(InputModifiers::CONTROL);
        let current = self
            .hex_selection
            .map(|selection| selection.focus)
            .unwrap_or(0)
            .min(len - 1);
        let row_start = current - current % HEX_ROW_BYTES;
        let row_end = (row_start + HEX_ROW_BYTES - 1).min(len - 1);
        let target = match key {
            VirtualKey::LEFT => current.saturating_sub(1),
            VirtualKey::RIGHT => (current + 1).min(len - 1),
            VirtualKey::UP => current.saturating_sub(HEX_ROW_BYTES),
            VirtualKey::DOWN => (current + HEX_ROW_BYTES).min(len - 1),
            VirtualKey::HOME => {
                if control {
                    0
                } else {
                    row_start
                }
            }
            VirtualKey::END => {
                if control {
                    len - 1
                } else {
                    row_end
                }
            }
            VirtualKey::PAGE_UP => current.saturating_sub(HEX_ROW_BYTES * 10),
            VirtualKey::PAGE_DOWN => (current + HEX_ROW_BYTES * 10).min(len - 1),
            _ => return,
        };
        let anchor = if shift {
            self.hex_selection
                .map(|selection| selection.anchor)
                .unwrap_or(current)
        } else {
            target
        };
        self.hex_selection = Some(HexSelection {
            anchor,
            focus: target,
        });
        self.hex_pending_nibble = None;
        self.end_hex_drag();
        self.reveal_hex_offset(target);
    }

    fn hex_handle_char(&mut self, character: u16) {
        let Some(ch) = char::from_u32(character as u32) else {
            return;
        };
        let Some(digit) = ch.to_digit(16) else {
            return;
        };
        let digit = digit as u8;
        let len = self.active_view_len();
        if len == 0 {
            return;
        }
        let Some(edit_target) = self.hex_require_editable("编辑") else {
            return;
        };
        let target = self
            .hex_selection
            .map(|selection| selection.start())
            .unwrap_or(0)
            .min(len - 1);
        if let Some((pending_offset, high)) = self.hex_pending_nibble
            && pending_offset == target
        {
            // The pending high nibble replaces the old high nibble and the new
            // digit replaces the low nibble; remaining bytes are untouched.
            let byte = (high << 4) | digit;
            self.hex_pending_nibble = None;
            match edit_target {
                HexEditTarget::Buffer(region) => {
                    self.service.send(Command::WriteBuffer {
                        region,
                        offset: target as u64,
                        data: vec![byte],
                    });
                }
                HexEditTarget::Security(index) => {
                    self.edit_security_byte(index, target, byte);
                }
            }
            let next = (target + 1).min(len - 1);
            self.hex_selection = Some(HexSelection::point(next));
            self.set_range_fields_from_selection();
            self.reveal_hex_offset(next);
        } else {
            self.hex_selection = Some(HexSelection::point(target));
            self.hex_pending_nibble = Some((target, digit));
            self.set_range_fields_from_selection();
        }
    }

    fn hex_copy(&mut self) {
        let Some(selection) = self.hex_selection else {
            self.push_log("复制失败: 当前没有选区".into());
            return;
        };
        let Some(data) = self.active_view() else {
            self.push_log("复制失败: 当前视图没有数据".into());
            return;
        };
        let start = selection.start().min(data.len());
        let end = selection.end_exclusive().min(data.len());
        if start >= end {
            self.push_log("复制失败: 选区为空".into());
            return;
        }
        let text = clipboard::format_hex_bytes(&data[start..end]);
        match clipboard::set_text(&text) {
            Ok(()) => self.push_log(format!(
                "已复制选区 0x{:X}..0x{:X}（{} 字节）到剪贴板",
                start,
                end,
                end - start
            )),
            Err(err) => self.local_error("复制失败", &err),
        }
    }

    fn hex_paste(&mut self, insert: bool) {
        let Some(edit_target) =
            self.hex_require_editable(if insert { "插入粘贴" } else { "粘贴" })
        else {
            return;
        };
        let text = match clipboard::get_text() {
            Ok(text) => text,
            Err(err) => {
                self.local_error("粘贴失败", &err);
                return;
            }
        };
        let Some(bytes) = clipboard::parse_clipboard_bytes(&text) else {
            self.local_error("粘贴失败", "剪贴板内容为空");
            return;
        };
        let len = self.active_view_len();
        if len == 0 {
            return;
        }
        let offset = if let Some(selection) = self.hex_selection {
            selection.start()
        } else {
            match parse_num(self.range_start_text()) {
                Ok(offset) => (offset as usize).min(len.saturating_sub(1)),
                Err(_) => 0,
            }
        };
        let take = bytes.len().min(len.saturating_sub(offset));
        if take == 0 {
            self.local_error("粘贴失败", "选区位于缓冲区末尾，没有可写入空间");
            return;
        }
        let take = match edit_target {
            HexEditTarget::Buffer(region) => {
                self.service.send(Command::PasteBuffer {
                    region,
                    offset: offset as u64,
                    data: bytes,
                    insert,
                });
                take
            }
            HexEditTarget::Security(index) => {
                match self.edit_security_paste(index, offset, &bytes, insert) {
                    Some(written) => written,
                    None => {
                        self.local_error("粘贴失败", "安全寄存器没有可写入空间");
                        return;
                    }
                }
            }
        };
        self.hex_selection = Some(HexSelection {
            anchor: offset,
            focus: offset + take - 1,
        });
        self.hex_pending_nibble = None;
        self.set_range_fields_from_selection();
        self.reveal_hex_offset(offset + take - 1);
    }

    fn hex_select_all(&mut self) {
        let len = self.active_view_len();
        if len == 0 {
            return;
        }
        self.hex_selection = Some(HexSelection {
            anchor: 0,
            focus: len - 1,
        });
        self.hex_pending_nibble = None;
        self.end_hex_drag();
        self.set_range_fields_from_selection();
        let _ = self.hex_focus.request_focus();
    }

    fn open_fill_dialog(&mut self) {
        let Some(target) = self.hex_require_editable("填充") else {
            return;
        };
        let region_len = match target {
            HexEditTarget::Buffer(region) => match (&self.buffer, region) {
                (Some(snapshot), BufferRegion::Main) => snapshot.chip_size,
                (Some(snapshot), BufferRegion::Spare) => snapshot.spare_size,
                _ => {
                    self.local_error("填充失败", "缓冲区不可用");
                    return;
                }
            },
            HexEditTarget::Security(index) => {
                match self.security_data.get(index).and_then(|slot| slot.as_ref()) {
                    Some(tab) => tab.data.len() as u64,
                    None => {
                        self.local_error("填充失败", "安全寄存器尚未读取");
                        return;
                    }
                }
            }
        };
        let range = if let Some(selection) = self.hex_selection {
            selection.range()
        } else {
            let parsed = match target {
                HexEditTarget::Security(_) => parse_range_inputs(
                    self.range_mode,
                    match self.range_mode {
                        RangeInputMode::OffsetLength => &self.offset_text,
                        RangeInputMode::StartEnd => &self.start_text,
                    },
                    match self.range_mode {
                        RangeInputMode::OffsetLength => &self.length_text,
                        RangeInputMode::StartEnd => &self.end_text,
                    },
                )
                .map_err(|err| err.to_string()),
                HexEditTarget::Buffer(_) => self.parsed_range().map_err(|err| err.to_string()),
            };
            match parsed {
                Ok(range) => {
                    if let Err(err) = range.validate(region_len, "填充范围") {
                        self.local_error("填充失败", &err.to_string());
                        return;
                    }
                    range
                }
                Err(err) => {
                    self.local_error("填充失败", &format!("当前范围无效: {err}"));
                    return;
                }
            }
        };
        if range.len == 0 {
            self.local_error("填充失败", "填充范围不能为空");
            return;
        }
        let end = range.end().unwrap_or(range.offset);
        self.fill_dialog = Some(FillDialogState {
            target,
            mode: self.range_mode,
            // keep current input pair mode; both pairs are kept synchronized
            offset_text: format!("0x{:X}", range.offset),
            length_text: format!("0x{:X}", range.len),
            start_text: format!("0x{:X}", range.offset),
            end_text: format!("0x{:X}", end),
            value_text: "FF".into(),
        });
    }

    fn fill_dialog_target(&self) -> Option<(HexEditTarget, ByteRange, u8)> {
        let state = self.fill_dialog.as_ref()?;
        let (first, second) = match state.mode {
            RangeInputMode::OffsetLength => (&state.offset_text, &state.length_text),
            RangeInputMode::StartEnd => (&state.start_text, &state.end_text),
        };
        let range = parse_range_inputs(state.mode, first, second).ok()?;
        let region_len = match state.target {
            HexEditTarget::Buffer(region) => match (&self.buffer, region) {
                (Some(snapshot), BufferRegion::Main) => snapshot.chip_size,
                (Some(snapshot), BufferRegion::Spare) => snapshot.spare_size,
                _ => return None,
            },
            HexEditTarget::Security(index) => self
                .security_data
                .get(index)
                .and_then(|slot| slot.as_ref())
                .map(|tab| tab.data.len() as u64)?,
        };
        range.validate(region_len, "填充").ok()?;
        let value = parse_fill_byte(&state.value_text).ok()?;
        Some((state.target, range, value))
    }

    fn sync_fill_range(&mut self, edited: RangeInputMode) {
        let Some(state) = self.fill_dialog.as_mut() else {
            return;
        };
        match edited {
            RangeInputMode::OffsetLength => {
                if let (Ok(offset), Ok(length)) =
                    (parse_num(&state.offset_text), parse_num(&state.length_text))
                    && let Some(end) = offset.checked_add(length)
                {
                    state.start_text = format!("0x{offset:X}");
                    state.end_text = format!("0x{end:X}");
                }
            }
            RangeInputMode::StartEnd => {
                if let (Ok(start), Ok(end)) =
                    (parse_num(&state.start_text), parse_num(&state.end_text))
                    && end >= start
                {
                    state.offset_text = format!("0x{start:X}");
                    state.length_text = format!("0x{:X}", end - start);
                }
            }
        }
    }

    fn fill_field_changed(&mut self, field: FillField, text: String) {
        let Some(state) = self.fill_dialog.as_mut() else {
            return;
        };
        match field {
            FillField::Offset => {
                state.offset_text = text;
                self.sync_fill_range(RangeInputMode::OffsetLength);
            }
            FillField::Length => {
                state.length_text = text;
                self.sync_fill_range(RangeInputMode::OffsetLength);
            }
            FillField::Start => {
                state.start_text = text;
                self.sync_fill_range(RangeInputMode::StartEnd);
            }
            FillField::End => {
                state.end_text = text;
                self.sync_fill_range(RangeInputMode::StartEnd);
            }
            FillField::Value => state.value_text = text,
        }
    }

    fn toggle_fill_range_mode(&mut self) {
        let Some(current) = self.fill_dialog.as_ref().map(|state| state.mode) else {
            return;
        };
        self.sync_fill_range(current);
        if let Some(state) = self.fill_dialog.as_mut() {
            state.mode = match current {
                RangeInputMode::OffsetLength => RangeInputMode::StartEnd,
                RangeInputMode::StartEnd => RangeInputMode::OffsetLength,
            };
        }
    }

    fn xtw_copy_direction_label(&self) -> &'static str {
        if self.xtw_copy_direction == 1 {
            "SPI2→SPI1 ⇄"
        } else {
            "SPI1→SPI2 ⇄"
        }
    }

    fn toggle_xtw_copy_direction(&mut self) {
        self.xtw_copy_direction = usize::from(self.xtw_copy_direction != 1);
        let text = if self.xtw_copy_direction == 1 {
            "SPI2（通道 1） → SPI1（通道 0）"
        } else {
            "SPI1（通道 0） → SPI2（通道 1）"
        };
        self.push_log(format!("量产复制方向已切换为: {text}"));
    }

    fn run_xtw_production_copy(&mut self) {
        if self.busy || self.transport_index != 4 || !self.connected || !self.channel_supported {
            return;
        }
        let Some(chip) = self.selected_chip.as_ref() else {
            self.local_error("量产（片内复制）", "尚未选择芯片");
            return;
        };
        if !chip.writable {
            self.local_error("量产（片内复制）", "当前芯片不可写");
            return;
        }
        if chip.family != ChipFamily::SpiNor {
            self.local_error(
                "量产（片内复制）",
                "量产（片内复制）目前仅支持 SPI NOR 芯片",
            );
            return;
        }
        let (source_channel, destination_channel) = if self.xtw_copy_direction == 1 {
            (1u8, 0u8)
        } else {
            (0u8, 1u8)
        };
        self.push_log(format!(
            "量产（片内复制）: {} → {}，整片 {}（目标 RMW 差分写入并校验）",
            SpiChannelSetting::Fixed(source_channel).label(),
            SpiChannelSetting::Fixed(destination_channel).label(),
            fmt_size(chip.size)
        ));
        self.start_busy("量产复制");
        self.service.send(Command::ProductionCopy {
            source_channel,
            destination_channel,
        });
    }

    fn open_pattern_check_dialog(&mut self) {
        if self.busy || !self.connected || self.selected_chip.is_none() {
            return;
        }
        match self.parsed_range() {
            Ok(range) => {
                if range.len == 0 {
                    self.local_error("图案检查失败", "图案检查范围不能为空");
                    return;
                }
                self.pattern_check_dialog = Some(PatternCheckDialogState {
                    range,
                    dword: false,
                    value_text: "FF".into(),
                });
            }
            Err(err) => self.local_error("图案检查失败", &err),
        }
    }

    fn pattern_check_target(&self) -> Option<(ByteRange, MemoryPattern)> {
        let state = self.pattern_check_dialog.as_ref()?;
        if state.dword && state.range.len % 4 != 0 {
            return None;
        }
        let pattern = parse_pattern_value(state.dword, &state.value_text).ok()?;
        Some((state.range, pattern))
    }

    fn pattern_dialog_closed(&mut self, result: ContentDialogResult) {
        if result != ContentDialogResult::Primary {
            self.pattern_check_dialog = None;
            self.push_log("已取消图案检查".into());
            return;
        }
        let Some((range, pattern)) = self.pattern_check_target() else {
            self.pattern_check_dialog = None;
            self.local_error("图案检查失败", "范围或图案输入无效");
            return;
        };
        self.pattern_check_dialog = None;
        self.start_busy("图案检查");
        self.service.send(Command::PatternCheck { range, pattern });
    }

    fn fill_dialog_closed(&mut self, result: ContentDialogResult) {
        if result != ContentDialogResult::Primary {
            self.fill_dialog = None;
            self.push_log("已取消填充".into());
            return;
        }
        let Some((target, range, value)) = self.fill_dialog_target() else {
            self.fill_dialog = None;
            self.local_error("填充失败", "范围或字节输入无效");
            return;
        };
        let same_view = match target {
            HexEditTarget::Buffer(region) => Some(region) == self.current_hex_region(),
            HexEditTarget::Security(index) => self.hex_tab == HexTab::Security(index),
        };
        self.fill_dialog = None;
        match target {
            HexEditTarget::Buffer(region) => {
                self.service.send(Command::FillBuffer {
                    region,
                    range,
                    value,
                });
            }
            HexEditTarget::Security(index) => {
                self.edit_security_fill(index, range, value);
            }
        }
        if same_view {
            let len = self.active_view_len();
            let start = range.offset as usize;
            if start < len {
                let end =
                    ((range.end().unwrap_or(range.offset) as usize).saturating_sub(1)).min(len - 1);
                self.hex_selection = Some(HexSelection {
                    anchor: start,
                    focus: end.max(start),
                });
                self.hex_pending_nibble = None;
                self.set_range_fields_from_selection();
                self.reveal_hex_offset(start);
            }
        }
        let _ = self.hex_focus.request_focus();
    }

    fn jump_hex_view(&mut self) {
        let start_text = self.range_start_text().to_string();
        let Ok(offset) = parse_num(&start_text) else {
            let message = match self.range_mode {
                RangeInputMode::OffsetLength => "偏移格式无效",
                RangeInputMode::StartEnd => "起点格式无效",
            };
            self.local_error("跳转失败", message);
            return;
        };
        let total = self.active_row_count();
        let view_len = self.active_view_len();
        if total == 0 || view_len == 0 {
            return;
        }
        let byte_offset = (offset as usize).min(view_len - 1);
        let row = byte_offset / HEX_ROW_BYTES;
        self.hex_selection = Some(HexSelection::point(byte_offset));
        self.hex_pending_nibble = None;
        let start_row = self.window_start_for_row(row);
        self.hex_window_start_row = start_row;
        let _ = self
            .hex_scroll
            .request_scroll_to(0.0, row as f64 * HEX_ROW_HEIGHT, false, |_| {});
        let _ = self.hex_focus.request_focus();
    }

    fn save_channel_ui(&mut self) {
        let index = self.ui_channel.min(1);
        self.channel_ui[index] = ChannelUiState {
            selected_chip: self.selected_chip.clone(),
            buffer: self.buffer.clone(),
            buffer_view: self.buffer_view,
            range_mode: self.range_mode,
            offset_text: self.offset_text.clone(),
            length_text: self.length_text.clone(),
            start_text: self.start_text.clone(),
            end_text: self.end_text.clone(),
            detection_candidates: self.detection_candidates.clone(),
            candidate_index: self.candidate_index,
            detection_summary: self.detection_summary.clone(),
            chip_index: self.chip_index,
            security_data: self.security_data.clone(),
            security_loading: self.security_loading,
            has_backup: self.has_backup,
            source_details_open: self.source_details_open,
            hex_window_start_row: self.hex_window_start_row,
            hex_selection: self.hex_selection,
            hex_pending_nibble: self.hex_pending_nibble,
            hex_tab: self.hex_tab,
        };
    }

    fn load_channel_ui(&mut self, channel: usize) {
        let index = channel.min(1);
        let state = self.channel_ui[index].clone();
        self.selected_chip = state.selected_chip;
        self.buffer = state.buffer;
        self.buffer_view = state.buffer_view;
        self.range_mode = state.range_mode;
        self.offset_text = state.offset_text;
        self.length_text = state.length_text;
        self.start_text = state.start_text;
        self.end_text = state.end_text;
        self.detection_candidates = state.detection_candidates;
        self.candidate_index = state.candidate_index;
        self.detection_summary = state.detection_summary;
        self.security_data = state.security_data;
        self.security_loading = state.security_loading;
        self.has_backup = state.has_backup;
        self.source_details_open = state.source_details_open;
        self.hex_window_start_row = state.hex_window_start_row;
        self.hex_selection = state.hex_selection;
        self.hex_pending_nibble = state.hex_pending_nibble;
        self.hex_tab = state.hex_tab;
        self.chip_index = self
            .selected_chip
            .clone()
            .map(|selected| ensure_chip_in_list(&mut self.chips, &selected))
            .or(state.chip_index);
        self.ui_channel = index;
    }

    fn ensure_ui_channel(&mut self, channel: u8) {
        let index = usize::from(channel.min(1));
        if index != self.ui_channel {
            self.save_channel_ui();
            self.load_channel_ui(index);
        }
    }

    fn on_event(&mut self, event: Event) {
        match event {
            Event::Devices(list) => {
                let found = list.len();
                self.devices = list;
                self.device_index = Some(0);
                if found == 0 {
                    self.push_log("未发现设备（请确认驱动已绑定且与所选接口/驱动匹配）".into());
                } else {
                    self.push_log(format!("发现 {found} 台设备"));
                }
            }
            Event::TransportSelected {
                transport_index,
                devices,
            } => {
                self.transport_index = transport_index.min(4);
                self.profile_index = 0;
                self.devices = devices;
                self.device_index = Some(0);
            }
            Event::Connected {
                summary,
                write_boost_supported,
                read_boost_supported,
                fast_verify_supported,
                vcc_override_supported,
                channel_supported,
                channel_setting,
                channel_active,
                channel_available,
            } => {
                let was_firmware_updating = self.firmware_updating;
                self.connected = true;
                self.connection_summary = summary.clone();
                self.busy = false;
                self.firmware_updating = false;
                self.cancel_requested = false;
                self.progress = 0.0;
                self.progress_text = "就绪".into();
                self.progress_elapsed_ms = 0;
                self.progress_eta_ms = None;
                self.progress_rate_bytes_per_sec = None;
                self.reset_overall_progress();
                self.info = None;
                self.security_loading = None;
                self.security_data.fill(None);
                if self.spi_auto_train {
                    // Auto mode starts with both manual boost flags off; the
                    // training run re-applies read boost only if 36 MHz passes.
                    self.read_boost_enabled = false;
                    self.read_boost_applied = false;
                    self.write_boost_enabled = false;
                    self.write_boost_applied = false;
                }
                self.channel_supported = channel_supported && self.transport_index == 4;
                if self.channel_supported {
                    self.channel_active = channel_active;
                    self.channel_available = channel_available;
                    if let Some(active) = channel_active {
                        self.ensure_ui_channel(active);
                    }
                    self.channel_applied_index = channel_setting.selector_index();
                    if self.channel_index != self.channel_applied_index
                        && let Some(setting) =
                            SpiChannelSetting::from_selector_index(self.channel_index)
                    {
                        // Re-apply a channel explicitly selected before connect.
                        self.service.send(Command::SetXtwChannel { setting });
                    }
                } else {
                    self.channel_active = None;
                    self.channel_available = [false; 2];
                    self.channel_applied_index = 0;
                }
                // If the user pre-selected a channel before connecting, judge
                // boost availability from that pending selection so we do not
                // queue an Enable command that would fail on SPI2.
                let pending_channel_one = self.channel_supported
                    && if self.channel_index != self.channel_applied_index {
                        self.channel_index == 2
                    } else {
                        self.channel_active == Some(1)
                    };
                let channel_boost_ok = !self.channel_supported || !pending_channel_one;
                self.read_boost_supported =
                    read_boost_supported && self.transport_index == 4 && channel_boost_ok;
                if !self.read_boost_supported {
                    self.read_boost_enabled = false;
                    self.read_boost_applied = false;
                } else {
                    // Sync the device with the current checkbox state after
                    // every connection (the flag is RAM-only in firmware).
                    self.service.send(Command::SetXtwReadBoost {
                        enabled: self.read_boost_enabled,
                    });
                }
                self.write_boost_supported =
                    write_boost_supported && self.transport_index == 4 && channel_boost_ok;
                if !self.write_boost_supported {
                    self.write_boost_enabled = false;
                    self.write_boost_applied = false;
                } else {
                    // Sync the device with the current checkbox state after
                    // every connection (the flag is RAM-only in firmware).
                    self.service.send(Command::SetXtwWriteBoost {
                        enabled: self.write_boost_enabled,
                    });
                }
                self.fast_verify_supported = fast_verify_supported && self.transport_index == 4;
                self.vcc_override_supported = vcc_override_supported && self.transport_index == 4;
                self.spi_vcc_applied_index = 0;
                if self.transport_index == 4
                    && self.spi_vcc_index != 0
                    && self.vcc_override_supported
                {
                    let vcc = Self::spi_vcc_from_index(self.spi_vcc_index);
                    self.service.send(Command::SetXtwVcc { vcc });
                }
                if self.transport_index == 4 && !self.spi_auto_train && self.spi_speed_dirty {
                    let speed = SpiSpeed::ALL[self.spi_speed_index.min(SpiSpeed::ALL.len() - 1)];
                    self.service.send(Command::SetSpiSpeed { speed });
                }
                if !was_firmware_updating {
                    self.maybe_start_auto_train();
                }
            }
            Event::Disconnected => {
                self.connected = false;
                self.connection_summary = "未连接".into();
                self.busy = false;
                self.firmware_updating = false;
                self.cancel_requested = false;
                self.progress = 0.0;
                self.progress_text = String::new();
                self.progress_elapsed_ms = 0;
                self.progress_eta_ms = None;
                self.progress_rate_bytes_per_sec = None;
                self.reset_overall_progress();
                self.security_loading = None;
                self.security_data.fill(None);
                self.read_boost_supported = false;
                self.read_boost_applied = false;
                self.write_boost_supported = false;
                self.write_boost_applied = false;
                self.fast_verify_supported = false;
                self.vcc_override_supported = false;
                self.channel_supported = false;
                self.channel_active = None;
                self.channel_available = [false; 2];
                self.channel_applied_index = 0;
                self.spi_vcc_applied_index = 0;
                self.xtw_read_boost_risk = None;
            }
            Event::XtwVccApplied { vcc, ok } => {
                let index = Self::spi_vcc_index_of(vcc);
                if ok {
                    self.spi_vcc_applied_index = index;
                } else if self.spi_vcc_index == index {
                    self.spi_vcc_index = self.spi_vcc_applied_index;
                }
            }
            Event::SpiSpeedApplied { speed, ok } => {
                let Some(index) = SpiSpeed::ALL.iter().position(|s| *s == speed) else {
                    return;
                };
                if ok {
                    self.spi_speed_applied_index = index;
                    if self.spi_speed_index == index {
                        self.spi_speed_dirty = false;
                    }
                } else if self.spi_speed_index == index {
                    // Match the vendor app: a failed change leaves the
                    // previously applied menu entry checked.
                    self.spi_speed_index = self.spi_speed_applied_index;
                    self.spi_speed_dirty = false;
                }
            }
            Event::SpiTrainingFinished { speed, read_boost } => {
                if let Some(index) = SpiSpeed::ALL.iter().position(|s| *s == speed) {
                    self.spi_speed_index = index;
                    self.spi_speed_applied_index = index;
                    self.spi_speed_dirty = false;
                }
                let read_boost = read_boost && self.xtw_channel_allows_boost();
                self.read_boost_enabled = read_boost;
                self.read_boost_applied = read_boost;
            }
            Event::SpiTrainingFailed => {
                if self.spi_auto_train {
                    self.spi_auto_train = false;
                    self.read_boost_enabled = false;
                    self.read_boost_applied = false;
                    self.write_boost_enabled = false;
                    self.write_boost_applied = false;
                    self.xtw_read_boost_risk = None;
                    self.push_log("自动训练未成功，已退出 Auto train 并恢复原 SPI 速率".into());
                }
            }
            Event::XtwReadBoostApplied { enabled, ok } => {
                if ok {
                    self.read_boost_applied = enabled;
                    self.read_boost_enabled = enabled;
                } else if self.read_boost_enabled == enabled {
                    self.read_boost_enabled = self.read_boost_applied;
                }
            }
            Event::XtwWriteBoostApplied { enabled, ok } => {
                if ok {
                    self.write_boost_applied = enabled;
                    self.write_boost_enabled = enabled;
                } else if self.write_boost_enabled == enabled {
                    self.write_boost_enabled = self.write_boost_applied;
                }
            }
            Event::XtwChannelApplied {
                setting,
                active,
                available,
                boost_capable,
                read_boost_supported,
                write_boost_supported,
                ok,
            } => {
                let selector = setting.selector_index();
                if !ok && self.channel_index == selector {
                    self.channel_index = self.channel_applied_index;
                }
                if self.transport_index == 4 {
                    if ok {
                        self.channel_index = selector;
                        self.channel_applied_index = selector;
                        self.channel_active = Some(active);
                        self.channel_available = available;
                        self.ensure_ui_channel(active);
                    }
                    let boost_channel_ok = boost_capable && active != 1;
                    self.read_boost_supported = read_boost_supported && boost_channel_ok;
                    if !self.read_boost_supported {
                        self.read_boost_enabled = false;
                        self.read_boost_applied = false;
                    }
                    self.write_boost_supported = write_boost_supported && boost_channel_ok;
                    if !self.write_boost_supported {
                        self.write_boost_enabled = false;
                        self.write_boost_applied = false;
                    }
                    if !boost_capable {
                        self.xtw_read_boost_risk = None;
                    }
                }
            }
            Event::XtwFirmwareUpdated { ok } => {
                self.firmware_updating = false;
                if ok && self.transport_index == 4 {
                    if self.spi_auto_train {
                        self.spi_speed_dirty = false;
                        self.maybe_start_auto_train();
                    } else {
                        self.spi_speed_dirty = true;
                        if self.connected {
                            let speed =
                                SpiSpeed::ALL[self.spi_speed_index.min(SpiSpeed::ALL.len() - 1)];
                            self.service.send(Command::SetSpiSpeed { speed });
                        }
                    }
                }
            }
            Event::Error { title, message } => {
                self.busy = false;
                self.firmware_updating = false;
                self.cancel_requested = false;
                self.security_loading = None;
                self.progress_text = format!("{title}: {message}");
                self.show_info(&title, &message, InfoBarSeverity::Error);
                self.update_output(title, message);
            }
            Event::Log(line) => self.push_log(line),
            Event::Chips { items, total } => {
                self.chips = items;
                self.chips_total = total;
                self.chip_index = self
                    .selected_chip
                    .as_ref()
                    .and_then(|sel| self.chips.iter().position(|row| row.id == sel.id));
                if std::mem::take(&mut self.search_open_pending) {
                    if self.chips.len() == 1 {
                        if self.chip_index != Some(0) {
                            let id = self.chips[0].id;
                            self.service.send(Command::SelectChip(id));
                        }
                    } else if self.chips.len() > 1 {
                        self.chip_dropdown_open = true;
                        self.focus_chip_combo = true;
                    }
                }
            }
            Event::ChipSelected { channel, chip } => {
                self.ensure_ui_channel(channel);
                let same_chip = self
                    .selected_chip
                    .as_ref()
                    .is_some_and(|selected| selected.id == chip.id);
                self.chip_index = Some(ensure_chip_in_list(&mut self.chips, &chip));
                self.candidate_index = self
                    .detection_candidates
                    .iter()
                    .position(|row| row.id == chip.id);
                if !same_chip {
                    self.set_range_fields(0, chip.size);
                    self.clear_hex_selection();
                    self.hex_window_start_row = 0;
                    self.hex_tab = HexTab::Main;
                    self.buffer_view = BufferView::Write;
                    self.security_data = vec![None; chip.security_registers.len()];
                    self.security_loading = None;
                    self.has_backup = false;
                    self.source_details_open = false;
                    self.reset_overall_progress();
                }
                self.selected_chip = Some(chip);
                if !same_chip {
                    if self.transport_index == 4
                        && self.connected
                        && !self.busy
                        && self.vcc_override_supported
                        && self.spi_vcc_index != 0
                    {
                        let vcc = Self::spi_vcc_from_index(self.spi_vcc_index);
                        self.service.send(Command::SetXtwVcc { vcc });
                    }
                    self.maybe_start_auto_train();
                }
            }
            Event::ChipCleared { channel } => {
                self.ensure_ui_channel(channel);
                self.selected_chip = None;
                self.reset_overall_progress();
                self.source_details_open = false;
                self.chip_index = None;
                self.candidate_index = None;
                self.detection_candidates.clear();
                self.detection_summary.clear();
                self.buffer = None;
                self.buffer_view = BufferView::Write;
                self.security_data.clear();
                self.security_loading = None;
                self.has_backup = false;
                self.set_range_fields(0, 0x100);
                self.hex_tab = HexTab::Main;
                self.clear_hex_selection();
                self.hex_window_start_row = 0;
                self.fill_dialog = None;
            }
            Event::Detection {
                channel,
                family,
                id,
                candidates,
                notes,
            } => {
                self.ensure_ui_channel(channel);
                self.detection_summary = if notes.is_empty() {
                    format!("{family} ID {id}：{} 个候选", candidates.len())
                } else {
                    format!(
                        "{family} ID {id}：{} 个候选 · {}",
                        candidates.len(),
                        notes.join("；")
                    )
                };
                self.detection_candidates = candidates;
                self.candidate_index = self.selected_chip.as_ref().and_then(|selected| {
                    self.detection_candidates
                        .iter()
                        .position(|row| row.id == selected.id)
                });
            }
            Event::I2cProbe { summary } => {
                self.update_output("I2C 探测", summary.clone());
                self.info = None;
            }
            Event::Buffer { channel, snapshot } => {
                self.ensure_ui_channel(channel);
                let layer_changed = self.buffer.as_ref().is_none_or(|old| {
                    old.chip_size != snapshot.chip_size || old.spare_size != snapshot.spare_size
                });
                self.buffer = Some(snapshot);
                if matches!(self.hex_tab, HexTab::Spare) && !self.has_spare_view() {
                    self.hex_tab = HexTab::Main;
                }
                if layer_changed {
                    self.clear_hex_selection();
                    self.hex_window_start_row = 0;
                } else {
                    self.clamp_hex_selection();
                }
                self.clamp_hex_window();
            }
            Event::SecurityRegister {
                index,
                number,
                address,
                data,
                elapsed_ms,
            } => self.apply_security_tab_event(index, number, address, data, elapsed_ms, "已读取"),
            Event::SecurityRegisterWritten {
                index,
                number,
                address,
                data,
                elapsed_ms,
            } => self.apply_security_tab_event(index, number, address, data, elapsed_ms, "已写入"),
            Event::SecurityRegisterErased {
                index,
                number,
                address,
                data,
                elapsed_ms,
            } => self.apply_security_tab_event(index, number, address, data, elapsed_ms, "已擦除"),
            Event::OperationStarted { label } => {
                self.busy = true;
                self.cancel_requested = false;
                self.progress = 0.0;
                self.progress_text = format!("{label}…");
                self.progress_elapsed_ms = 0;
                self.progress_eta_ms = None;
                self.progress_rate_bytes_per_sec = None;
                self.start_overall_progress();
            }
            Event::Progress {
                phase,
                done,
                total,
                message,
                elapsed_ms,
                eta_ms,
                rate_bytes_per_sec,
                offset,
                segment,
                chip_size,
            } => {
                let pct = if total == 0 {
                    0.0
                } else {
                    (done.min(total) as f64) * 100.0 / total as f64
                };
                self.progress = pct;
                self.progress_elapsed_ms = elapsed_ms;
                self.progress_eta_ms = eta_ms;
                self.progress_rate_bytes_per_sec = rate_bytes_per_sec;
                if chip_size > 0 {
                    self.progress_chip_size = Some(chip_size);
                }
                self.progress_offset = offset;
                self.progress_segment = segment;
                let phase_text = progress_phase_label(&phase);
                self.progress_text = if message.is_empty() {
                    phase_text.to_string()
                } else {
                    format!("{phase_text} {message}")
                };
            }
            Event::OperationFinished {
                ok,
                title,
                lines,
                error,
                has_backup,
                elapsed_ms,
                rate_bytes_per_sec,
            } => {
                self.busy = false;
                self.firmware_updating = false;
                self.cancel_requested = false;
                self.security_loading = None;
                if has_backup {
                    self.has_backup = true;
                }
                self.progress_elapsed_ms = elapsed_ms;
                self.progress_eta_ms = None;
                self.progress_rate_bytes_per_sec = rate_bytes_per_sec;
                self.progress_segment = None;
                if ok {
                    self.progress = 100.0;
                    self.progress_text = title.clone();
                    self.info = None;
                } else {
                    let message = error.clone().unwrap_or_else(|| title.clone());
                    self.progress_text = format!("{title}: {message}");
                    self.show_info(&title, &message, InfoBarSeverity::Error);
                }
                self.update_output(title, lines.join("\n"));
                if !self.auto_queue.is_empty() {
                    if ok {
                        if let Some(step) = self.auto_queue.pop_front()
                            && let Some(range) = self.auto_range
                        {
                            self.start_auto_step(step, range);
                        }
                    } else {
                        self.auto_queue.clear();
                        self.auto_range = None;
                        self.push_log("自动操作已中止".to_string());
                    }
                } else if self.auto_range.take().is_some() {
                    if ok {
                        self.push_log("自动操作完成".to_string());
                    } else {
                        self.push_log("自动操作已中止".to_string());
                    }
                }
            }
            Event::ConfirmPreview { action, lines } => {
                if let Some(pending) = self.pending_confirm.take()
                    && pending.action == action
                {
                    self.confirm = Some(ConfirmState {
                        action,
                        range: pending.range,
                        verify: pending.verify,
                        preserve_outside: pending.preserve_outside,
                        differential: pending.differential,
                        skip_blank: pending.skip_blank,
                        lines,
                    });
                }
            }
            Event::Sfdp { lines } => {
                self.update_output("SFDP 参数", lines.join("\n"));
                self.info = None;
            }
            Event::BadBlocks { blocks, summary } => {
                self.busy = false;
                self.cancel_requested = false;
                self.progress_text = summary.clone();
                self.output_title = "坏块扫描".into();
                let list = if blocks.is_empty() {
                    String::new()
                } else {
                    format!(
                        "\n块号: {}",
                        blocks
                            .iter()
                            .take(256)
                            .map(|b| b.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                self.update_output("坏块扫描", format!("{summary}{list}"));
                self.info = None;
            }
        }
    }
}

impl Component for OmniProgApp {
    type Input = ();
    type Message = Message;

    fn create(_input: &(), context: &ComponentContext<Self>) -> Self {
        let completion = context.completion();
        let sink: EventSink = Arc::new(move |event| {
            let _ = completion.clone().complete(Message::Service(event));
        });
        let service = ServiceHandle::spawn(sink);
        let _ = context.run_window(|handle| Message::WindowHandleReady(handle.as_raw() as isize));
        service.send(Command::SearchChips {
            query: String::new(),
            family: None,
            limit: CHIP_PAGE_LIMIT,
        });
        let log_scroll = ElementRef::<ScrollView>::new();
        let log_sender = context.sender();
        let log_scroll_obs = log_scroll.observe_view(move |metrics| {
            let _ = log_sender.send(Message::LogScroll(metrics));
        });
        let detail_scroll = ElementRef::<ScrollView>::new();
        let detail_sender = context.sender();
        let detail_scroll_obs = detail_scroll.observe_view(move |metrics| {
            let _ = detail_sender.send(Message::DetailScroll(metrics));
        });
        let hex_scroll = ElementRef::<ScrollView>::new();
        let hex_focus = ElementRef::<Border>::new();
        let chip_combo = ElementRef::<ComboBox>::new();
        let hex_sender = context.sender();
        let hex_scroll_bridge = Rc::new(RefCell::new(HexScrollBridge::default()));
        let observer_bridge = Rc::clone(&hex_scroll_bridge);
        let hex_scroll_obs = hex_scroll.observe_view(move |metrics| {
            let mut bridge = observer_bridge.borrow_mut();
            bridge.latest = Some(metrics);
            if bridge.pending || bridge.cooldown || !bridge.bounds.needs_shift(metrics) {
                return;
            }
            bridge.pending = true;
            drop(bridge);
            let _ = hex_sender.send(Message::HexScroll);
        });
        Self {
            service,
            connected: false,
            connection_summary: "未连接".into(),
            transport_index: 0,
            profile_index: 0,
            spi_speed_index: 0,
            spi_speed_applied_index: 0,
            spi_speed_dirty: false,
            spi_auto_train: false,
            channel_supported: false,
            channel_index: 0,
            channel_applied_index: 0,
            channel_active: None,
            channel_available: [false; 2],
            spi_vcc_index: 0,
            spi_vcc_applied_index: 0,
            vcc_override_supported: false,
            read_boost_enabled: false,
            read_boost_applied: false,
            read_boost_supported: false,
            write_boost_enabled: false,
            write_boost_applied: false,
            write_boost_supported: false,
            fast_verify_supported: false,
            devices: Vec::new(),
            device_index: Some(0),
            chip_query: String::new(),
            family_index: 0,
            chips: Vec::new(),
            chips_total: 0,
            chip_index: None,
            chip_combo,
            chip_dropdown_open: false,
            search_open_pending: false,
            focus_chip_combo: false,
            detection_candidates: Vec::new(),
            candidate_index: None,
            detection_summary: String::new(),
            selected_chip: None,
            source_details_open: false,
            channel_ui: [ChannelUiState::default(), ChannelUiState::default()],
            ui_channel: 0,
            buffer: None,
            buffer_view: BufferView::Write,
            range_mode: RangeInputMode::OffsetLength,
            offset_text: "0x0".into(),
            length_text: "0x100".into(),
            start_text: "0x0".into(),
            end_text: "0x100".into(),
            hex_window_start_row: 0,
            hex_scroll,
            hex_scroll_bridge,
            hex_scroll_timer: None,
            _hex_scroll_obs: hex_scroll_obs,
            hex_focus,
            hex_selection: None,
            hex_pending_nibble: None,
            hex_dragging: false,
            hex_drag: None,
            hex_drag_timer: None,
            window_hwnd: 0,
            hex_tab: HexTab::Main,
            security_data: Vec::new(),
            security_loading: None,
            verify_enabled: true,
            differential_write: true,
            skip_blank_write: false,
            busy: false,
            firmware_updating: false,
            cancel_requested: false,
            progress: 0.0,
            progress_text: "就绪".into(),
            progress_elapsed_ms: 0,
            progress_eta_ms: None,
            progress_rate_bytes_per_sec: None,
            progress_offset: None,
            progress_segment: None,
            progress_chip_size: None,
            info: None,
            pending_confirm: None,
            pending_save_range: None,
            confirm: None,
            xtw_firmware_confirm: None,
            xtw_read_boost_risk: None,
            fill_dialog: None,
            pattern_check_dialog: None,
            xtw_copy_direction: 0,
            output_title: String::new(),
            output_text: String::new(),
            has_backup: false,
            logs: Vec::new(),
            log_seq: 0,
            log_scroll,
            detail_scroll,
            log_metrics: ScrollViewMetrics::default(),
            detail_metrics: ScrollViewMetrics::default(),
            log_follow: true,
            detail_follow: true,
            log_scroll_pending: false,
            detail_scroll_pending: false,
            _log_scroll_obs: log_scroll_obs,
            _detail_scroll_obs: detail_scroll_obs,
            dark: false,
            language: Language::Zh,
            window_width: 1100.0,
            always_on_top: false,
            auto_panel_open: false,
            auto_id_check: true,
            auto_erase: true,
            auto_blank_check: true,
            auto_write: true,
            auto_verify: true,
            auto_queue: VecDeque::new(),
            auto_range: None,
        }
    }

    fn update(&mut self, message: Message, context: &ComponentContext<Self>) {
        match message {
            Message::Service(event) => {
                self.on_event(event);
                if self.focus_chip_combo {
                    self.focus_chip_combo = false;
                    let _ = self.chip_combo.request_focus();
                }
            }
            Message::TransportChanged(Some(index)) => {
                self.transport_index = index.min(4);
                self.xtw_read_boost_risk = None;
                self.profile_index = 0;
                self.devices.clear();
                self.device_index = Some(0);
                if let Some(backend) = transport_backend(self.transport_index) {
                    self.service.send(Command::RefreshDevices { backend });
                }
            }
            Message::ProfileChanged(Some(index)) => {
                if index < profiles_for_transport(self.transport_index).len() {
                    self.profile_index = index;
                }
            }
            Message::SpiSpeedChanged(Some(ui_index)) => {
                if self.transport_index != 4 || self.busy {
                    return;
                }
                if ui_index == 0 {
                    self.select_xtw_auto_train();
                } else {
                    let index = ui_index - 1;
                    if index < SpiSpeed::ALL.len() {
                        self.spi_auto_train = false;
                        if index != self.spi_speed_index
                            && self.is_xtw_36mhz_read_combo(index, self.read_boost_enabled)
                        {
                            self.xtw_read_boost_risk =
                                Some(ReadBoostRiskAction::SelectSpiSpeed(index));
                        } else {
                            self.apply_xtw_spi_speed_selection(index);
                        }
                    }
                }
            }
            Message::SpiSpeedChanged(None) => {}
            Message::ChannelChanged(Some(ui_index)) => {
                if self.transport_index != 4 || self.busy {
                    return;
                }
                let Some(setting) = SpiChannelSetting::from_selector_index(ui_index) else {
                    return;
                };
                if self.connected && !self.channel_supported {
                    self.channel_index = self.channel_applied_index;
                    self.push_log("当前 XTW-5 连接不支持显式 SPI 通道选择".into());
                    return;
                }
                self.channel_index = ui_index;
                if self.connected {
                    self.push_log(format!("正在切换 XTW-5 SPI 通道: {}", setting.label()));
                    self.service.send(Command::SetXtwChannel { setting });
                } else {
                    self.push_log(format!(
                        "已选择 XTW-5 SPI 通道 {}，连接后应用",
                        setting.label()
                    ));
                }
            }
            Message::ChannelChanged(None) => {}
            Message::SpiVccChanged(Some(ui_index)) => {
                if self.transport_index != 4 || self.busy {
                    return;
                }
                if self.connected && !self.vcc_override_supported {
                    self.spi_vcc_index = self.spi_vcc_applied_index;
                    self.push_log("当前连接不支持 XTW-5 SPI VCC 覆盖（仅 XTW-5 后端可用）".into());
                    return;
                }
                let index = ui_index.min(SpiVcc::ALL.len());
                self.spi_vcc_index = index;
                let vcc = Self::spi_vcc_from_index(index);
                if self.connected {
                    if let Some(selected) = vcc {
                        self.push_log(format!("正在设置 XTW-5 SPI VCC 覆盖: {}", selected.label()));
                    } else {
                        self.push_log("正在恢复 XTW-5 SPI VCC 自动（跟随芯片元数据）".into());
                    }
                    self.service.send(Command::SetXtwVcc { vcc });
                } else if let Some(selected) = vcc {
                    self.push_log(format!(
                        "已选择 XTW-5 SPI VCC 覆盖: {}，连接后应用",
                        selected.label()
                    ));
                } else {
                    self.push_log("已选择 XTW-5 SPI VCC 自动（跟随芯片元数据），连接后应用".into());
                }
            }
            Message::SpiVccChanged(None) => {}
            Message::TrainXtwSpi => {
                if self.transport_index != 4 || self.busy {
                    return;
                }
                self.select_xtw_auto_train();
            }
            Message::ReadBoostChanged(Some(enabled)) => {
                if self.transport_index != 4 || self.busy || self.spi_auto_train {
                    return;
                }
                if !self.xtw_channel_allows_boost() {
                    self.read_boost_enabled = false;
                    self.read_boost_applied = false;
                    self.push_log(
                        "当前为 XTW-5 通道 1（SPI2），固定最高 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）"
                            .into(),
                    );
                    return;
                }
                if self.connected && !self.read_boost_supported {
                    self.read_boost_enabled = false;
                    self.push_log(
                        "当前 XTW-5 固件不支持读取翻倍（需要带 .8R/.8C/.8K/.8P 标记的 v16+ 固件）"
                            .into(),
                    );
                    return;
                }
                if enabled
                    && !self.read_boost_enabled
                    && self.is_xtw_36mhz_read_combo(self.spi_speed_index, true)
                {
                    self.xtw_read_boost_risk = Some(ReadBoostRiskAction::EnableReadBoost);
                    return;
                }
                self.apply_xtw_read_boost_selection(enabled);
            }
            Message::ReadBoostChanged(None) => {}
            Message::WriteBoostChanged(Some(enabled)) => {
                if self.transport_index != 4 || self.busy || self.spi_auto_train {
                    return;
                }
                if !self.xtw_channel_allows_boost() {
                    self.write_boost_enabled = false;
                    self.write_boost_applied = false;
                    self.push_log(
                        "当前为 XTW-5 通道 1（SPI2），固定最高 18 MHz，不支持写入翻倍（仅通道 0/SPI1 支持）"
                            .into(),
                    );
                    return;
                }
                if self.connected && !self.write_boost_supported {
                    self.write_boost_enabled = false;
                    self.push_log(
                        "当前 XTW-5 固件不支持写入翻倍（需要带 .8B/.8S/.8R/.8C/.8K/.8P 标记的 v14+ 固件）"
                            .into(),
                    );
                    return;
                }
                self.write_boost_enabled = enabled;
                if self.connected {
                    self.service.send(Command::SetXtwWriteBoost { enabled });
                } else {
                    self.push_log(format!(
                        "已选择 XTW-5 写入翻倍{}，连接后应用",
                        if enabled { "开启" } else { "关闭" }
                    ));
                }
            }
            Message::WriteBoostChanged(None) => {}
            Message::PickXtwFirmware => {
                if self.busy || self.transport_index != 4 {
                    return;
                }
                let _ = OpenFilePicker::new()
                    .title(i18n::tr("选择 XTW-5 固件更新包 (.iap)"))
                    .filter_extensions(i18n::tr("XTW-5 固件包"), ["iap"])
                    .filter_all()
                    .request(context, |result| {
                        Message::XtwFirmwarePicked(result.map_err(|e| e.to_string()))
                    });
            }
            Message::XtwFirmwarePicked(Ok(Some(path))) => {
                if self.busy || self.transport_index != 4 {
                    return;
                }
                self.xtw_firmware_confirm = Some(path);
            }
            Message::XtwFirmwarePicked(Ok(None)) => {
                self.push_log("已取消选择 XTW-5 固件包".into());
            }
            Message::XtwFirmwarePicked(Err(err)) => {
                self.local_error("文件对话框失败", &err);
            }
            Message::XtwReadBoostRiskClosed(result) => {
                let Some(action) = self.xtw_read_boost_risk.take() else {
                    return;
                };
                if result == ContentDialogResult::Primary {
                    match action {
                        ReadBoostRiskAction::EnableReadBoost => {
                            if self.transport_index == 4
                                && !self.busy
                                && self.xtw_channel_allows_boost()
                                && (!self.connected || self.read_boost_supported)
                            {
                                self.apply_xtw_read_boost_selection(true);
                                self.push_log(
                                    "已接受 36 MHz 读取风险；主机会在读取时自动校准并补偿 1-bit 对齐"
                                        .into(),
                                );
                            } else {
                                self.push_log("已取消开启 XTW-5 读取翻倍：当前状态已变化".into());
                            }
                        }
                        ReadBoostRiskAction::SelectSpiSpeed(index) => {
                            if self.transport_index == 4 && index < SpiSpeed::ALL.len() {
                                self.apply_xtw_spi_speed_selection(index);
                                self.push_log(
                                    "已接受 36 MHz 读取风险；主机会在读取时自动校准并补偿 1-bit 对齐"
                                        .into(),
                                );
                            }
                        }
                    }
                } else {
                    match action {
                        ReadBoostRiskAction::EnableReadBoost => {
                            self.push_log("已取消开启 XTW-5 读取翻倍".into())
                        }
                        ReadBoostRiskAction::SelectSpiSpeed(_) => {
                            self.push_log("已取消切换到 18 MHz（保持原 SPI 速率）".into())
                        }
                    }
                }
            }
            Message::ToggleXtwCopyDirection => self.toggle_xtw_copy_direction(),
            Message::RunXtwCopy => self.run_xtw_production_copy(),
            Message::XtwFirmwareConfirmClosed(result) => {
                let Some(path) = self.xtw_firmware_confirm.take() else {
                    return;
                };
                if result == ContentDialogResult::Primary {
                    if self.busy || self.transport_index != 4 {
                        return;
                    }
                    self.firmware_updating = true;
                    self.start_busy("XTW-5 固件更新");
                    self.push_log(format!("XTW-5 固件更新: {}", path.display()));
                    self.service.send(Command::FlashXtw5Firmware { path });
                } else {
                    self.push_log("已取消 XTW-5 固件更新".into());
                }
            }
            Message::DeviceChanged(Some(index)) => {
                self.device_index = Some(index);
            }
            Message::RefreshDevices => {
                if !self.busy
                    && let Some(backend) = transport_backend(self.transport_index)
                {
                    self.service.send(Command::RefreshDevices { backend });
                }
            }
            Message::AutoProbe => {
                if self.busy {
                    return;
                }
                let profiles = profiles_for_transport(self.transport_index);
                let profile = profiles.get(self.profile_index).unwrap_or(&profiles[0]);
                self.start_busy("自动探测");
                self.service.send(Command::AutoConnect {
                    profile_id: profile.id.to_string(),
                });
            }
            Message::Connect => {
                if self.busy || self.connected {
                    return;
                }
                let profiles = profiles_for_transport(self.transport_index);
                let profile = profiles.get(self.profile_index).unwrap_or(&profiles[0]);
                let mock = self.transport_index == 0;
                let backend =
                    transport_backend(self.transport_index).unwrap_or(DriverBackend::WinUsb);
                let device = if mock {
                    None
                } else {
                    self.device_index.and_then(|index| index.checked_sub(1))
                };
                self.start_busy("连接");
                self.service.send(Command::Connect {
                    mock,
                    backend,
                    profile_id: profile.id.to_string(),
                    device,
                });
            }
            Message::Disconnect => {
                if self.busy || !self.connected {
                    return;
                }
                self.service.send(Command::Disconnect);
            }
            Message::ChipQueryChanged(query) => self.chip_query = query,
            Message::ToggleSourceDetails => {
                if self.selected_chip.is_some() {
                    self.source_details_open = !self.source_details_open;
                }
            }
            Message::FamilyChanged(Some(index)) => {
                self.family_index = index.min(4);
                self.search_open_pending = false;
                self.chip_dropdown_open = false;
                self.send_search();
            }
            Message::SearchChips => {
                self.search_open_pending = true;
                self.chip_dropdown_open = false;
                self.send_search();
            }
            Message::ChipPicked(Some(index)) => {
                self.chip_index = Some(index);
                if let Some(row) = self.chips.get(index) {
                    self.service.send(Command::SelectChip(row.id));
                }
            }
            Message::CandidatePicked(Some(index)) => {
                self.candidate_index = Some(index);
                if let Some(row) = self.detection_candidates.get(index) {
                    self.service.send(Command::SelectChip(row.id));
                }
            }
            Message::DetectChip => {
                if self.connected && !self.busy {
                    self.service.send(Command::DetectChip);
                }
            }
            Message::DetectNor => {
                if self.connected && !self.busy {
                    self.service.send(Command::DetectNor);
                }
            }
            Message::DetectNand => {
                if self.connected && !self.busy {
                    self.service.send(Command::DetectNand);
                }
            }
            Message::ProbeI2c => {
                if self.connected && !self.busy {
                    self.service.send(Command::ProbeI2c);
                }
            }
            Message::OffsetChanged(text) => {
                self.offset_text = text;
                self.sync_range_pair(RangeInputMode::OffsetLength);
            }
            Message::LengthChanged(text) => {
                self.length_text = text;
                self.sync_range_pair(RangeInputMode::OffsetLength);
            }
            Message::StartChanged(text) => {
                self.start_text = text;
                self.sync_range_pair(RangeInputMode::StartEnd);
            }
            Message::EndChanged(text) => {
                self.end_text = text;
                self.sync_range_pair(RangeInputMode::StartEnd);
            }
            Message::ToggleRangeMode => {
                let current = self.range_mode;
                self.sync_range_pair(current);
                self.range_mode = match current {
                    RangeInputMode::OffsetLength => RangeInputMode::StartEnd,
                    RangeInputMode::StartEnd => RangeInputMode::OffsetLength,
                };
            }
            Message::SetFullRange => {
                if let Some(chip) = &self.selected_chip {
                    let size = chip.size;
                    self.set_range_fields(0, size);
                }
            }
            Message::JumpHexView => self.jump_hex_view(),
            Message::Read => {
                if self.busy || !self.connected || self.selected_chip.is_none() {
                    return;
                }
                match self.parsed_range() {
                    Ok(range) => {
                        self.focus_buffer_view(BufferView::Read);
                        self.start_busy("读取");
                        self.service.send(Command::Read { range });
                    }
                    Err(err) => self.local_error("范围无效", &err),
                }
            }
            Message::BlankCheck => {
                if self.busy || !self.connected || self.selected_chip.is_none() {
                    return;
                }
                match self.parsed_range() {
                    Ok(range) => {
                        self.start_busy("查空");
                        self.service.send(Command::BlankCheck { range });
                    }
                    Err(err) => self.local_error("范围无效", &err),
                }
            }
            Message::OpenPatternCheck => self.open_pattern_check_dialog(),
            Message::PatternDwordChanged(value) => {
                if let Some(state) = self.pattern_check_dialog.as_mut() {
                    state.dword = value.unwrap_or(false);
                }
            }
            Message::PatternValueChanged(text) => {
                if let Some(state) = self.pattern_check_dialog.as_mut() {
                    state.value_text = text;
                }
            }
            Message::PatternDialogClosed(result) => self.pattern_dialog_closed(result),
            Message::Verify => {
                if self.busy
                    || !self.connected
                    || self.selected_chip.is_none()
                    || self.buffer.is_none()
                {
                    return;
                }
                match self.parsed_range() {
                    Ok(range) => {
                        self.start_busy("校验");
                        self.service.send(Command::Verify {
                            range,
                            fast_verify: self.can_fast_verify(),
                        });
                    }
                    Err(err) => self.local_error("范围无效", &err),
                }
            }
            Message::PickLoadFile => {
                if self.buffer.is_none() || self.busy {
                    return;
                }
                let _ = OpenFilePicker::new()
                    .title(i18n::tr("加载文件到写入缓冲"))
                    .filter_extensions(
                        i18n::tr("固件 / 镜像"),
                        ["bin", "rom", "img", "hex", "ihex"],
                    )
                    .filter_all()
                    .request(context, |result| {
                        Message::LoadFilePicked(result.map_err(|e| e.to_string()))
                    });
            }
            Message::LoadFilePicked(Ok(Some(path))) => {
                let start_text = self.range_start_text().to_string();
                let offset = match parse_num(&start_text) {
                    Ok(offset) => offset,
                    Err(err) => {
                        self.local_error("加载文件失败", &err);
                        return;
                    }
                };
                self.focus_buffer_view(BufferView::Write);
                self.service.send(Command::LoadFile { path, offset });
            }
            Message::LoadFilePicked(Ok(None)) => self.push_log("已取消选择文件".into()),
            Message::LoadFilePicked(Err(err)) => self.local_error("文件对话框失败", &err),
            Message::PickSaveFile => {
                if self.buffer.is_none() || self.busy {
                    return;
                }
                match self.parsed_range() {
                    Ok(range) => {
                        self.pending_save_range = Some(range);
                        let _ = SaveFilePicker::new()
                            .title(i18n::tr("保存选区到文件"))
                            .suggested_name("firmware.bin")
                            .default_extension("bin")
                            .filter_extensions(i18n::tr("二进制 BIN"), ["bin"])
                            .filter_extensions("Intel HEX", ["hex", "ihex"])
                            .filter_all()
                            .request(context, |result| {
                                Message::SaveFilePicked(result.map_err(|e| e.to_string()))
                            });
                    }
                    Err(err) => self.local_error("范围无效", &err),
                }
            }
            Message::SaveFilePicked(Ok(Some(path))) => {
                if let Some(range) = self.pending_save_range.take() {
                    // An explicit .hex/.ihex extension selects Intel HEX;
                    // windows-pickers only returns the path, not the filter.
                    let source = match self.buffer_view {
                        BufferView::Read => BufferSource::Read,
                        BufferView::Write => BufferSource::Write,
                    };
                    self.service.send(Command::SaveFile {
                        path,
                        range,
                        source,
                    });
                }
            }
            Message::CopyReadToWrite => {
                if self.buffer.is_none() || self.busy {
                    return;
                }
                self.service.send(Command::CopyReadToWrite);
            }
            Message::SelectBufferView(view) => self.select_buffer_view(view),
            Message::SaveFilePicked(Ok(None)) => {
                self.pending_save_range = None;
                self.push_log("已取消保存文件".into());
            }
            Message::SaveFilePicked(Err(err)) => {
                self.pending_save_range = None;
                self.local_error("文件对话框失败", &err);
            }
            Message::RequestWrite => {
                if self.busy
                    || !self.connected
                    || self.selected_chip.is_none()
                    || self.buffer.is_none()
                {
                    return;
                }
                match self.parsed_range() {
                    Ok(range) => {
                        self.focus_buffer_view(BufferView::Write);
                        let verify = self.verify_enabled;
                        let differential = self.differential_write;
                        let skip_blank = self.skip_blank_write;
                        self.pending_confirm = Some(PendingConfirm {
                            action: ConfirmAction::Write,
                            range,
                            verify,
                            preserve_outside: true,
                            differential,
                            skip_blank,
                        });
                        self.service.send(Command::ConfirmRequest {
                            action: ConfirmAction::Write,
                            range,
                            preserve_outside: true,
                            verify,
                            differential,
                            skip_blank,
                        });
                    }
                    Err(err) => self.local_error("范围无效", &err),
                }
            }
            Message::RequestErase => {
                if self.busy || !self.connected || self.selected_chip.is_none() {
                    return;
                }
                match self.parsed_range() {
                    Ok(range) => {
                        // Erase is literal: no default readback verification.
                        let verify = false;
                        let preserve_outside = false;
                        self.pending_confirm = Some(PendingConfirm {
                            action: ConfirmAction::Erase,
                            range,
                            verify,
                            preserve_outside,
                            differential: false,
                            skip_blank: false,
                        });
                        self.service.send(Command::ConfirmRequest {
                            action: ConfirmAction::Erase,
                            range,
                            preserve_outside,
                            verify,
                            differential: false,
                            skip_blank: false,
                        });
                    }
                    Err(err) => self.local_error("范围无效", &err),
                }
            }
            Message::ConfirmClosed(result) => {
                let Some(confirm) = self.confirm.take() else {
                    return;
                };
                if result == ContentDialogResult::Primary {
                    match confirm.action {
                        ConfirmAction::Write => {
                            self.start_busy(match (confirm.differential, confirm.skip_blank) {
                                (true, true) => "跳空+差分写入",
                                (true, false) => "差分写入",
                                (false, true) => "跳空写入",
                                (false, false) => "写入",
                            });
                            self.service.send(Command::Write {
                                range: confirm.range,
                                verify: confirm.verify,
                                differential: confirm.differential,
                                skip_blank: confirm.skip_blank,
                                fast_verify: self.can_fast_verify() && confirm.verify,
                            });
                        }
                        ConfirmAction::Erase => {
                            self.start_busy("擦除");
                            self.service.send(Command::Erase {
                                range: confirm.range,
                                verify: confirm.verify,
                                preserve_outside: confirm.preserve_outside,
                            });
                        }
                    }
                } else {
                    self.push_log("已取消操作".into());
                }
            }
            Message::VerifyChanged(value) => self.verify_enabled = value.unwrap_or(false),
            Message::DifferentialChanged(value) => self.differential_write = value.unwrap_or(false),
            Message::SkipBlankChanged(value) => self.skip_blank_write = value.unwrap_or(false),
            Message::SelectHexTab(tab) => self.select_hex_tab(tab),
            Message::RefreshSecurity => self.refresh_security(),
            Message::WriteSecurityRegister => self.request_write_security_register(),
            Message::EraseSecurityRegister => self.request_erase_security_register(),
            Message::HexSelectByte {
                offset,
                extend,
                view,
                origin_window_x,
                origin_window_y,
                press_window_x,
                press_window_y,
                row_start,
                cell_width,
            } => {
                let (window_offset_x, window_offset_y) = cursor_window_dip(self.window_hwnd)
                    .map_or((0.0, 0.0), |(x, y)| {
                        (press_window_x - x, press_window_y - y)
                    });
                self.hex_select_byte(
                    offset,
                    extend,
                    view,
                    Some(HexDragState {
                        row_start,
                        cell_width,
                        origin_window_x,
                        origin_window_y,
                        window_offset_x,
                        window_offset_y,
                        view,
                    }),
                );
                self.hex_drag_timer = self
                    .hex_dragging
                    .then(|| context.set_timeout(Duration::from_millis(16), Message::HexDragTick));
                let _ = self.hex_focus.request_focus();
            }
            Message::HexDragTick => self.handle_hex_drag_tick(context),
            Message::WindowHandleReady(handle) => {
                self.window_hwnd = handle;
                apply_window_icon(handle);
            }
            Message::HexRightClick { offset, view } => self.hex_right_click(offset, view),
            Message::HexKey(event) => {
                let control = event.modifiers.contains(InputModifiers::CONTROL);
                match event.key {
                    VirtualKey::A if control => self.hex_select_all(),
                    VirtualKey::C if control => self.hex_copy(),
                    VirtualKey::V if control => self.hex_paste(false),
                    VirtualKey::LEFT
                    | VirtualKey::RIGHT
                    | VirtualKey::UP
                    | VirtualKey::DOWN
                    | VirtualKey::HOME
                    | VirtualKey::END
                    | VirtualKey::PAGE_UP
                    | VirtualKey::PAGE_DOWN => {
                        self.hex_navigate(event.key, event.modifiers);
                    }
                    VirtualKey::ESCAPE => self.hex_pending_nibble = None,
                    _ => {}
                }
            }
            Message::HexChar(character) => self.hex_handle_char(character),
            Message::HexContextAction(action) => match action.as_str() {
                "fill" => self.open_fill_dialog(),
                "insert_paste" => self.hex_paste(true),
                "select_all" => self.hex_select_all(),
                _ => {}
            },
            Message::FillOffsetChanged(text) => self.fill_field_changed(FillField::Offset, text),
            Message::FillLengthChanged(text) => self.fill_field_changed(FillField::Length, text),
            Message::FillStartChanged(text) => self.fill_field_changed(FillField::Start, text),
            Message::FillEndChanged(text) => self.fill_field_changed(FillField::End, text),
            Message::FillValueChanged(text) => self.fill_field_changed(FillField::Value, text),
            Message::ToggleFillRangeMode => self.toggle_fill_range_mode(),
            Message::FillDialogClosed(result) => self.fill_dialog_closed(result),
            Message::CancelOperation => {
                if self.firmware_updating {
                    self.push_log("XTW-5 固件更新进行中，不能取消；请等待完成".into());
                    return;
                }
                if self.busy {
                    self.service.cancel();
                    self.cancel_requested = true;
                    self.progress_text = "正在取消…".into();
                    self.progress_eta_ms = None;
                    self.progress_rate_bytes_per_sec = None;
                }
            }
            Message::ReadSfdp => {
                if self.busy || !self.connected || self.selected_chip.is_none() {
                    return;
                }
                self.start_busy("读取 SFDP");
                self.service.send(Command::ReadSfdp);
            }
            Message::ScanBadBlocks => {
                if self.busy || !self.connected || self.selected_chip.is_none() {
                    return;
                }
                self.start_busy("扫描坏块");
                self.service.send(Command::ScanBadBlocks);
            }
            Message::ToggleAutoPanel => {
                if !self.busy {
                    self.auto_panel_open = !self.auto_panel_open;
                }
            }
            Message::AutoIdChanged(value) => self.auto_id_check = value.unwrap_or(false),
            Message::AutoEraseChanged(value) => self.auto_erase = value.unwrap_or(false),
            Message::AutoBlankChanged(value) => self.auto_blank_check = value.unwrap_or(false),
            Message::AutoWriteChanged(value) => self.auto_write = value.unwrap_or(false),
            Message::AutoVerifyChanged(value) => self.auto_verify = value.unwrap_or(false),
            Message::RunAuto => self.run_auto(),
            Message::Benchmark => {
                if self.busy || !self.connected || self.selected_chip.is_none() {
                    return;
                }
                self.start_busy("测速");
                self.service.send(Command::Benchmark);
            }
            Message::LogScroll(metrics) => self.handle_log_scroll(metrics),
            Message::DetailScroll(metrics) => self.handle_detail_scroll(metrics),
            Message::HexScroll => self.handle_hex_scroll_request(context),
            Message::HexScrollTick => self.handle_hex_scroll_tick(context),
            Message::ScrollLogsToBottom => self.scroll_logs_to_bottom(),
            Message::ScrollDetailsToBottom => self.scroll_details_to_bottom(),
            Message::ColorSchemeChanged(scheme) => {
                self.dark = scheme == ColorScheme::Dark;
            }
            Message::WindowSizeChanged(size) => {
                let previous_mode = self.hex_layout_mode();
                self.window_width = size.width;
                if previous_mode != self.hex_layout_mode() {
                    self.hex_window_start_row = 0;
                    self.clamp_hex_window();
                }
            }
            Message::TransportChanged(None)
            | Message::ProfileChanged(None)
            | Message::DeviceChanged(None)
            | Message::FamilyChanged(None)
            | Message::ChipPicked(None)
            | Message::CandidatePicked(None) => {}
            Message::DismissInfo => self.info = None,
            Message::ToggleAlwaysOnTop => self.always_on_top = !self.always_on_top,
            Message::ToggleLanguage => {
                let next = self.language.toggled();
                self.language = next;
                i18n::set(next);
            }
        }
    }

    fn view(&self, _input: &(), context: &mut ViewContext<Self>) -> View {
        context.window_visuals(
            WindowVisuals::new()
                .client_size(1100.0, 680.0)
                .theme(WindowTheme::System)
                .backdrop(SystemBackdrop::Mica)
                .always_on_top(self.always_on_top)
                .constraints(WindowConstraints {
                    min_width: Some(980.0),
                    min_height: Some(580.0),
                    ..Default::default()
                }),
        );

        let scheme_callback = context.callback(Message::ColorSchemeChanged);
        context.on_color_scheme(scheme_callback);
        let size_callback = context.callback(Message::WindowSizeChanged);
        context.on_window_size(size_callback);
        let dark = self.dark;
        let compact_en = self.language == Language::En;
        let sidebar_width = if self.language == Language::En {
            316.0
        } else {
            292.0
        };
        let sidebar_inner_width = sidebar_width - 32.0;
        let detail_label_width = if self.language == Language::En {
            108.0
        } else {
            78.0
        };

        let idle = !self.busy;
        let has_chip = self.selected_chip.is_some();
        let has_buffer = self.buffer.is_some();
        let chip_supported = self
            .selected_chip
            .as_ref()
            .is_some_and(|chip| chip.supported);
        let chip_writable = self
            .selected_chip
            .as_ref()
            .is_some_and(|chip| chip.writable);
        let can_op = self.connected && has_chip && idle;
        let can_read = can_op && chip_supported;
        let can_modify = can_read && chip_writable;

        // ---- Error InfoBar ----
        let info_bar = match &self.info {
            Some(info) => InfoBar::new()
                .title(i18n::string(&info.title))
                .message(i18n::translated_block(&info.message))
                .severity(info.severity)
                .is_open(true)
                .is_closable(true)
                .on_closed(context.message(Message::DismissInfo)),
            None => InfoBar::new().is_open(false).is_closable(true),
        };

        // ---- Top command strip ----
        // Layout logic: stable responsibility bands instead of width-driven
        // wrapping, so controls never jump rows when the window resizes.
        //   Band 1 (always):
        //     [图案检查]                (right)
        //     [自动探测] │ 接口▼ 板型▼ 设备▼ │ 连接 断开 刷新
        //   Band 2 (XTW-5 only): device parameters
        //     XTW-5 参数  通道▼ │ 速率▼ 自动训练 │ 读取翻倍 写入翻倍 │ VCC▼
        // Parameter selectors follow the operation flow (probe → interface →
        // profile → device); session actions stay anchored at the far right.
        let profile_names: Vec<String> = profiles_for_transport(self.transport_index)
            .iter()
            .map(|p| i18n::tr(profile_display_name(p.id)).to_string())
            .collect();
        let mut device_items = vec![i18n::tr("自动选择").to_string()];
        device_items.extend(self.devices.iter().map(|device| i18n::string(device)));

        let probe_button = action_button(
            "自动探测",
            ButtonTone::Green,
            dark,
            idle,
            context.message(Message::AutoProbe),
        )
        .height(25.0)
        .min_height(25.0)
        .padding(Thickness::xy(12.0, 2.0))
        .tooltip(i18n::tr(
            "依次探测 CH341A WinUSB / libusb / WCH 与 XTW-5 并连接一次；无实机时回退到 Mock 模拟器",
        ));
        let transport_items: Vec<String> = vec![
            i18n::tr("Mock 模拟器").to_string(),
            "CH341A (WinUSB)".to_string(),
            "CH341A (libusb)".to_string(),
            i18n::tr("CH341A (WCH 驱动)").to_string(),
            "XTW-5 (WinUSB)".to_string(),
        ];
        let transport_group = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(TOP_BAR_CONTROL_SPACING)
            .children((
                top_bar_label("接口"),
                dropdown_button(
                    context,
                    "接口",
                    &transport_items,
                    Some(self.transport_index),
                    idle,
                    None,
                    |index| Message::TransportChanged(Some(index)),
                ),
            ));
        let profile_group = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(TOP_BAR_CONTROL_SPACING)
            .children((
                top_bar_label("板型"),
                dropdown_button(
                    context,
                    "板型",
                    &profile_names,
                    Some(self.profile_index),
                    idle,
                    None,
                    |index| Message::ProfileChanged(Some(index)),
                ),
            ));
        let device_selector_group = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(TOP_BAR_CONTROL_SPACING)
            .children((
                top_bar_label("设备"),
                dropdown_button(
                    context,
                    "设备",
                    &device_items,
                    self.device_index,
                    idle && self.transport_index != 0,
                    None,
                    |index| Message::DeviceChanged(Some(index)),
                ),
            ));
        let connection_params = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(TOP_BAR_GROUP_SPACING)
            .children((transport_group, profile_group, device_selector_group));
        let session_group = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(TOP_BAR_CONTROL_SPACING)
            .children((
                Button::new()
                    .content(i18n::tr("连接"))
                    .style(ButtonStyle::Accent)
                    .height(25.0)
                    .min_height(25.0)
                    .padding(Thickness::xy(14.0, 2.0))
                    .is_enabled(idle && !self.connected)
                    .on_click(context.message(Message::Connect)),
                action_button(
                    "断开",
                    ButtonTone::Red,
                    dark,
                    idle && self.connected,
                    context.message(Message::Disconnect),
                )
                .height(25.0)
                .min_height(25.0)
                .padding(Thickness::xy(14.0, 2.0)),
                action_button(
                    "刷新",
                    ButtonTone::Green,
                    dark,
                    idle && self.transport_index != 0,
                    context.message(Message::RefreshDevices),
                )
                .height(25.0)
                .min_height(25.0)
                .padding(Thickness::xy(14.0, 2.0)),
            ));
        let band1_right = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(TOP_BAR_GROUP_SPACING)
            .keyed_children([
                keyed("top-probe", probe_button),
                keyed("top-sep-probe", bar_separator(dark)),
                keyed("top-params", connection_params),
                keyed("top-sep-session", bar_separator(dark)),
                keyed("top-session", session_group),
            ]);
        // SPI speed / boost / VCC controls belong to the XTW-5 transport only;
        // they form their own band grouped by function: clock (channel, rate,
        // train) | boost switches | voltage override.
        let is_xtw5 = self.transport_index == 4;
        let xtw_params: Option<View> = is_xtw5.then(|| {
            let mut speed_items = vec!["Auto train".to_string()];
            speed_items.extend(SpiSpeed::ALL.iter().map(|speed| speed.label().to_string()));
            let channel_items: Vec<String> = SpiChannelSetting::SELECTOR_LABELS
                .iter()
                .map(|label| i18n::string(label))
                .collect();
            let channel_group = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(TOP_BAR_CONTROL_SPACING)
                .children((
                    top_bar_label(if compact_en { "Ch" } else { "通道" }),
                    dropdown_button(
                        context,
                        "XTWSPI通道",
                        &channel_items,
                        Some(self.channel_index.min(2)),
                        idle && (!self.connected || self.channel_supported),
                        Some(i18n::tr(
                            "XTW-5 双 SPI 通道：自动按 0x31 检测标志选择；通道 0 (SPI1) 最高 36 MHz 并支持读写翻倍；通道 1 (SPI2) 固定最高 18 MHz，不支持翻倍",
                        )),
                        |index| Message::ChannelChanged(Some(index)),
                    ),
                ));
            let rate_group = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(TOP_BAR_CONTROL_SPACING)
                .children((
                    top_bar_label("速率"),
                    dropdown_button(
                        context,
                        "速率",
                        &speed_items,
                        Some(self.spi_speed_selector_index()),
                        idle,
                        Some(i18n::tr("XTW-5 SPI 速率（通道 1/SPI2 固定最高 18 MHz）")),
                        |index| Message::SpiSpeedChanged(Some(index)),
                    ),
                    action_button(
                        if compact_en { "Train" } else { "自动训练" },
                        ButtonTone::Green,
                        dark,
                        idle,
                        context.message(Message::TrainXtwSpi),
                    )
                    .height(25.0)
                    .min_height(25.0)
                    .padding(Thickness::xy(12.0, 2.0))
                    .automation_name("XTWSPI训练")
                    .tooltip(i18n::tr("对 XTW-5 执行 SPI 速率自动训练")),
                ));
            let boost_group = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(TOP_BAR_CONTROL_SPACING)
                .children((
                    CheckBox::new()
                        .content(
                            TextBlock::new()
                                .text(i18n::tr(if compact_en { "Read ×2" } else { "读取翻倍" }))
                                .font_size(if compact_en { 11.5 } else { 14.0 }),
                        )
                        .min_width(0.0)
                        .height(25.0)
                        .min_height(25.0)
                        .padding(Thickness::new(8.0, 0.0, 0.0, 0.0))
                        .vertical_content_alignment(VerticalAlignment::Center)
                        .is_checked(self.read_boost_enabled)
                        .is_enabled(
                            idle && !self.spi_auto_train
                                && self.xtw_channel_allows_boost()
                                && (!self.connected || self.read_boost_supported),
                        )
                        .on_is_checked_changed(context.callback(Message::ReadBoostChanged))
                        .vertical_alignment(VerticalAlignment::Center)
                        .tooltip(i18n::tr(if !self.xtw_channel_allows_boost() {
                            "当前为通道 1 (SPI2)，固定最高 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）"
                        } else {
                            "将 SPI1 读取数据阶段时钟升一档（18 MHz 时数据阶段 36 MHz，接近硬件采样时序极限）"
                        })),
                    CheckBox::new()
                        .content(
                            TextBlock::new()
                                .text(i18n::tr(if compact_en { "Write ×2" } else { "写入翻倍" }))
                                .font_size(if compact_en { 11.5 } else { 14.0 }),
                        )
                        .min_width(0.0)
                        .height(25.0)
                        .min_height(25.0)
                        .padding(Thickness::new(8.0, 0.0, 0.0, 0.0))
                        .vertical_content_alignment(VerticalAlignment::Center)
                        .is_checked(self.write_boost_enabled)
                        .is_enabled(
                            idle && !self.spi_auto_train
                                && self.xtw_channel_allows_boost()
                                && (!self.connected || self.write_boost_supported),
                        )
                        .on_is_checked_changed(context.callback(Message::WriteBoostChanged))
                        .vertical_alignment(VerticalAlignment::Center)
                        .tooltip(i18n::tr(if !self.xtw_channel_allows_boost() {
                            "当前为通道 1 (SPI2)，固定最高 18 MHz，不支持写入翻倍（仅通道 0/SPI1 支持）"
                        } else {
                            "将 SPI1 写入数据阶段时钟升一档（仅通道 0/SPI1 支持；通道 1/SPI2 固定最高 18 MHz）"
                        })),
                ));
            let vcc_items: Vec<String> = vec![
                i18n::tr("自动").to_string(),
                "1.8 V".to_string(),
                "3.3 V".to_string(),
            ];
            let vcc_group = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(TOP_BAR_CONTROL_SPACING)
                .children((
                    top_bar_label("VCC"),
                    dropdown_button(
                        context,
                        "VCC",
                        &vcc_items,
                        Some(self.spi_vcc_index),
                        idle && (!self.connected || self.vcc_override_supported),
                        Some(i18n::tr(
                            "通过 0x39 配置覆盖 XTW-5 SPI VCC 电压代码（自动 = 跟随芯片元数据）",
                        )),
                        |index| Message::SpiVccChanged(Some(index)),
                    ),
                ));
            let xtw_band = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(TOP_BAR_GROUP_SPACING)
                .children((
                    TextBlock::new()
                        .text(i18n::tr("XTW-5 参数"))
                        .font_size(TOP_BAR_FONT_SIZE)
                        .vertical_alignment(VerticalAlignment::Center),
                    bar_separator(dark),
                    channel_group,
                    bar_separator(dark),
                    rate_group,
                    bar_separator(dark),
                    boost_group,
                    bar_separator(dark),
                    vcc_group,
                ));
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .children((xtw_band
                    .vertical_alignment(VerticalAlignment::Center)
                    .horizontal_alignment(HorizontalAlignment::Right)
                    .grid_column(1),))
                .into()
        });
        let band1 = Grid::new()
            .columns([GridLength::STAR, GridLength::Auto])
            .children((band1_right
                .vertical_alignment(VerticalAlignment::Center)
                .horizontal_alignment(HorizontalAlignment::Right)
                .grid_column(1),));
        let menu_bar_content: View = match xtw_params {
            Some(params) => StackPanel::new()
                .spacing(6.0)
                .children((band1, params))
                .into(),
            None => band1.into(),
        };
        let menu_bar = bar_card(menu_bar_content);

        // ---- Icon toolbar ----
        let toolbar_children: Vec<View> = vec![
            tool_button(
                Symbol::OpenFile,
                "打开",
                has_buffer && idle,
                context.message(Message::PickLoadFile),
            )
            .into(),
            colored_tool_button(
                Symbol::Save,
                "保存",
                ButtonTone::Yellow,
                dark,
                has_buffer && idle,
                context.message(Message::PickSaveFile),
            )
            .into(),
            tool_separator(dark).into(),
            colored_tool_button(
                Symbol::Play,
                "自动",
                ButtonTone::Green,
                dark,
                idle && (!has_chip || chip_supported),
                context.message(Message::ToggleAutoPanel),
            )
            .into(),
            tool_button(
                Symbol::Download,
                "读出",
                can_read,
                context.message(Message::Read),
            )
            .into(),
            tool_button(
                Symbol::Find,
                "查空",
                can_read,
                context.message(Message::BlankCheck),
            )
            .into(),
            {
                // Right-click on 校验 opens the pattern check (the standalone
                // top-bar button was removed to keep the strip clean).
                let pattern_menu = Menu::new(
                    [MenuItem::item("pattern", i18n::tr("图案检查"))],
                    context.callback(|key: Key| {
                        if key.as_str() == Some("pattern") {
                            Message::OpenPatternCheck
                        } else {
                            Message::DismissInfo
                        }
                    }),
                );
                Border::new()
                    .content(
                        tool_button(
                            Symbol::Accept,
                            "校验",
                            can_read && has_buffer,
                            context.message(Message::Verify),
                        )
                        .tooltip(i18n::tr("左键执行校验；右键打开图案检查")),
                    )
                    .menu(pattern_menu)
            }
            .into(),
            tool_button(
                Symbol::Upload,
                "写入",
                can_modify && has_buffer,
                context.message(Message::RequestWrite),
            )
            .into(),
            tinted_tool_button(
                Symbol::Delete,
                "擦除",
                ButtonTone::Red,
                dark,
                can_modify,
                context.message(Message::RequestErase),
            )
            .into(),
            colored_tool_button(
                Symbol::Stop,
                "停止",
                ButtonTone::Red,
                dark,
                self.busy && !self.cancel_requested && !self.firmware_updating,
                context.message(Message::CancelOperation),
            )
            .into(),
            tool_separator(dark).into(),
            Button::new()
                .automation_name("量产复制方向")
                .content(
                    TextBlock::new()
                        .text(self.xtw_copy_direction_label())
                        .font_size(11.5),
                )
                .height(34.0)
                .min_width(0.0)
                .padding(Thickness::xy(8.0, 2.0))
                .vertical_alignment(VerticalAlignment::Center)
                .is_enabled(idle && self.transport_index == 4)
                .on_click(context.message(Message::ToggleXtwCopyDirection))
                .tooltip(i18n::tr("量产（片内复制）方向：点击切换 SPI1→SPI2 / SPI2→SPI1")),
            tool_button(
                Symbol::Copy,
                "量产复制",
                can_modify && self.transport_index == 4 && self.channel_supported,
                context.message(Message::RunXtwCopy),
            )
            .automation_name("量产片内复制")
            .tooltip(i18n::tr(
                "量产（片内复制）：按方向按钮所示的 SPI 通道方向整片复制（目标 RMW 差分写入并校验）",
            )),
            tool_separator(dark).into(),
            tool_button(
                Symbol::Document,
                "SFDP",
                can_read,
                context.message(Message::ReadSfdp),
            )
            .into(),
            tool_button(
                Symbol::List,
                "坏块",
                can_read,
                context.message(Message::ScanBadBlocks),
            )
            .into(),
            tool_separator(dark).into(),
            tinted_tool_button(
                Symbol::Upload,
                "固件更新",
                ButtonTone::Red,
                dark,
                idle && self.transport_index == 4,
                context.message(Message::PickXtwFirmware),
            )
            .automation_name("XTW固件更新")
            .tooltip(i18n::tr("XTW-5 固件更新：选择 .iap 固件包并通过 BOOT 协议刷写（仅 XTW-5 可用）")),
        ];
        let toolbar = bar_card(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(2.0)
                .children(toolbar_children),
        );

        // ---- Left sidebar: chip selection ----
        let family_options = [
            i18n::tr("全部类型"),
            "SPI NOR",
            "I2C EEPROM",
            "Microwire EEPROM",
            "SPI NAND",
        ];
        let chip_items: Vec<String> = self
            .chips
            .iter()
            .map(|c| i18n::string(&c.summary))
            .collect();
        let candidate_items: Vec<String> = self
            .detection_candidates
            .iter()
            .map(|c| i18n::string(&c.summary))
            .collect();
        let search_on_enter = context.sender();
        let mut chip_children: Vec<View> = vec![
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .children((
                    section_title("芯片型号")
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0),
                    compact_action_button(
                        "芯片检测",
                        ButtonTone::Green,
                        dark,
                        self.connected && idle,
                        context.message(Message::DetectChip),
                    )
                    .grid_column(1)
                    .tooltip(i18n::tr("读取 JEDEC ID（0x9F）并自动匹配芯片型号")),
                ))
                .into(),
            group_label("类型", dark).into(),
            ComboBox::new()
                .items_source(family_options)
                .selected_index(self.family_index)
                .width(sidebar_inner_width)
                .is_enabled(idle)
                .on_selection_changed(context.callback(Message::FamilyChanged))
                .into(),
            group_label("厂商 / 型号", dark).into(),
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(4.0)
                .children((
                    Border::new()
                        .content(
                            TextBox::new()
                                .placeholder_text(i18n::tr("型号 / 厂商 / 系列"))
                                .text(self.chip_query.clone())
                                .width(sidebar_inner_width - 64.0)
                                .is_enabled(idle)
                                .on_text_changed(context.callback(|v: Rc<str>| {
                                    Message::ChipQueryChanged(v.to_string())
                                })),
                        )
                        .on_preview_key_down(RoutedCallback::new(move |event: KeyEventInfo| {
                            if event.key == VirtualKey::ENTER {
                                if idle {
                                    let _ = search_on_enter.send(Message::SearchChips);
                                }
                                true
                            } else {
                                false
                            }
                        })),
                    Button::new()
                        .content(i18n::tr("查找"))
                        .is_enabled(idle)
                        .on_click(context.message(Message::SearchChips)),
                ))
                .into(),
            group_label("芯片名称", dark).into(),
            ComboBox::new()
                .placeholder_text(i18n::string(&format!(
                    "选择芯片（显示 {} / 共 {}）",
                    self.chips.len(),
                    self.chips_total
                )))
                .items_source(chip_items)
                .selected_index(self.chip_index)
                .is_drop_down_open(self.chip_dropdown_open)
                .width(sidebar_inner_width)
                .is_enabled(idle && !self.chips.is_empty())
                .on_selection_changed(context.callback(Message::ChipPicked))
                .element_ref(&self.chip_combo)
                .into(),
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(4.0)
                .children((
                    Button::new()
                        .content(i18n::tr("检测 NOR"))
                        .padding(Thickness::xy(6.0, 2.0))
                        .is_enabled(self.connected && idle)
                        .on_click(context.message(Message::DetectNor)),
                    Button::new()
                        .content(i18n::tr("检测 NAND"))
                        .padding(Thickness::xy(6.0, 2.0))
                        .is_enabled(self.connected && idle)
                        .on_click(context.message(Message::DetectNand)),
                    Button::new()
                        .content(i18n::tr("探测 I2C"))
                        .padding(Thickness::xy(6.0, 2.0))
                        .is_enabled(self.connected && idle)
                        .on_click(context.message(Message::ProbeI2c)),
                ))
                .into(),
        ];
        if !self.detection_summary.is_empty() {
            chip_children.push(self.detection_summary_view(dark).into());
        }
        if self.detection_candidates.len() > 1 {
            chip_children.push(
                ComboBox::new()
                    .placeholder_text(i18n::string(&format!(
                        "检测候选（{} 个，请选择）",
                        self.detection_candidates.len()
                    )))
                    .items_source(candidate_items)
                    .selected_index(self.candidate_index)
                    .width(sidebar_inner_width)
                    .is_enabled(idle)
                    .on_selection_changed(context.callback(Message::CandidatePicked))
                    .into(),
            );
        }

        // ---- Left sidebar: chip information ----
        let mut info_children: Vec<View> = vec![section_title("芯片信息").into()];
        match &self.selected_chip {
            Some(chip) => {
                let mut detail_rows: Vec<View> = Vec::new();
                let expanded = self.source_details_open;
                for raw_line in chip.detail.lines() {
                    let canonical_line = if let Some(value) = raw_line.strip_prefix("系列:") {
                        format!("类型:{value}")
                    } else {
                        raw_line.to_string()
                    };
                    let (raw_label, _) = canonical_line
                        .split_once(':')
                        .map(|(label, value)| (label.trim(), value.trim()))
                        .unwrap_or(("", canonical_line.as_str()));
                    let localized_line = i18n::string(&canonical_line);
                    let (label, value) = localized_line
                        .split_once(':')
                        .map(|(label, value)| (label.trim(), value.trim()))
                        .unwrap_or((localized_line.as_str(), ""));
                    detail_rows.push(
                        Grid::new()
                            .columns([GridLength::Pixel(detail_label_width), GridLength::STAR])
                            .column_spacing(2.0)
                            .children((
                                TextBlock::new()
                                    .text(label)
                                    .font_size(11.0)
                                    .line_height(14.5)
                                    .foreground(muted_color(dark))
                                    .text_wrapping(TextWrapping::Wrap)
                                    .grid_column(0),
                                TextBlock::new()
                                    .text(value)
                                    .font_size(11.0)
                                    .line_height(14.5)
                                    .foreground(ink_color(dark))
                                    .text_wrapping(TextWrapping::Wrap)
                                    .is_text_selection_enabled(true)
                                    .grid_column(1),
                            ))
                            .into(),
                    );
                    if raw_label == "来源" && !chip.source_details.is_empty() {
                        detail_rows.push(
                            Button::new()
                                .style(ButtonStyle::Subtle)
                                .automation_name("来源详情")
                                .content(
                                    TextBlock::new()
                                        .text(i18n::tr(if expanded {
                                            "▾ 来源详情（点击收起）"
                                        } else {
                                            "▸ 来源详情（点击展开）"
                                        }))
                                        .font_size(10.5)
                                        .line_height(14.0)
                                        .foreground(muted_color(dark)),
                                )
                                .padding(Thickness::xy(2.0, 0.0))
                                .height(22.0)
                                .min_height(0.0)
                                .horizontal_alignment(HorizontalAlignment::Left)
                                .on_click(context.message(Message::ToggleSourceDetails))
                                .into(),
                        );
                        if expanded {
                            let source_rows: Vec<View> = chip
                                .source_details
                                .iter()
                                .map(|line| {
                                    TextBlock::new()
                                        .text(i18n::string(line))
                                        .font_size(10.5)
                                        .line_height(14.0)
                                        .foreground(ink_color(dark))
                                        .text_wrapping(TextWrapping::Wrap)
                                        .is_text_selection_enabled(true)
                                        .into()
                                })
                                .collect();
                            detail_rows.push(
                                Border::new()
                                    .padding(Thickness::xy(5.0, 4.0))
                                    .background(hex_tab_bar_bg(dark))
                                    .corner_radius(4.0)
                                    .content(StackPanel::new().spacing(2.0).children(source_rows))
                                    .into(),
                            );
                        }
                    }
                }
                info_children.push(StackPanel::new().spacing(1.0).children(detail_rows).into());
            }
            None => info_children.push(small_text("尚未选择芯片").into()),
        }

        // ---- Left sidebar: SFDP, NAND and operation options ----
        let option_children: Vec<View> = vec![
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .children((
                    section_title("操作选项")
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0),
                    compact_action_button(
                        "测速",
                        ButtonTone::Green,
                        dark,
                        can_op,
                        context.message(Message::Benchmark),
                    )
                    .grid_column(1)
                    .tooltip(i18n::tr("对芯片执行只读吞吐测试并显示速率")),
                ))
                .into(),
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .children((
                    CheckBox::new()
                        .content(i18n::tr("写后校验"))
                        .min_width(0.0)
                        .is_checked(self.verify_enabled)
                        .is_enabled(idle)
                        .on_is_checked_changed(context.callback(Message::VerifyChanged))
                        .vertical_alignment(VerticalAlignment::Center),
                    CheckBox::new()
                        .content(i18n::tr("差分写入"))
                        .automation_name("差分写入")
                        .min_width(0.0)
                        .is_checked(self.differential_write)
                        .is_enabled(idle)
                        .on_is_checked_changed(context.callback(Message::DifferentialChanged))
                        .vertical_alignment(VerticalAlignment::Center),
                    CheckBox::new()
                        .content(i18n::tr("跳空"))
                        .automation_name("跳空")
                        .min_width(0.0)
                        .is_checked(self.skip_blank_write)
                        .is_enabled(idle)
                        .on_is_checked_changed(context.callback(Message::SkipBlankChanged))
                        .vertical_alignment(VerticalAlignment::Center)
                        .tooltip(i18n::tr(
                            "跳空写入：从写入缓冲判定并跳过全 FF 页，直接写入其余页（不读改写）。与差分写入同时勾选时不会自动查空，仍按跳空写入执行并在日志提示；请先自行确认芯片为空（查空/擦除），否则请关闭跳空以使用差分 RMW。",
                        )),
                ))
                .into(),
        ];
        let left_children: Vec<View> = vec![
            card(StackPanel::new().spacing(2.0).children(chip_children)).into(),
            card(StackPanel::new().spacing(2.0).children(info_children)).into(),
            card(StackPanel::new().spacing(2.0).children(option_children)).into(),
        ];
        let left_panel = ScrollViewer::new()
            .width(sidebar_width)
            .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
            .content(
                StackPanel::new()
                    .spacing(6.0)
                    .children(left_children)
                    .margin(scroll_content_margin()),
            );

        // ---- Right column: range bar, hex view, log/details ----
        let selection_text = match self.hex_selection {
            Some(selection) => {
                let data_len = self.active_view_len();
                let start = selection.start().min(data_len);
                let end = selection.end_exclusive().min(data_len);
                let len = end.saturating_sub(start);
                let active = self.active_view();
                let scope = match self.hex_tab {
                    HexTab::Security(index) => self
                        .selected_chip
                        .as_ref()
                        .and_then(|chip| chip.security_registers.get(index))
                        .map(|reg| format!(" · 安全寄存器 {}", reg.number))
                        .unwrap_or_default(),
                    HexTab::Spare => " · spare".to_string(),
                    HexTab::Main => String::new(),
                };
                let crc_text = if len > 0 && len <= 4096 {
                    let side_crc = |side: &BufferSideSnapshot| -> Option<u32> {
                        let data = match self.hex_tab {
                            HexTab::Spare => &side.spare,
                            HexTab::Main | HexTab::Security(_) => &side.data,
                        };
                        if start < data.len() {
                            Some(crc32(&data[start..end.min(data.len())]))
                        } else {
                            None
                        }
                    };
                    if self.dual_buffer_layout()
                        && let Some(snapshot) = self.buffer.as_ref()
                    {
                        match (side_crc(&snapshot.read), side_crc(&snapshot.write)) {
                            (Some(read), Some(write)) => i18n::string(&format!(
                                " · 读取 CRC32=0x{read:08X} · 写入 CRC32=0x{write:08X}"
                            )),
                            (Some(read), None) => {
                                i18n::string(&format!(" · 读取 CRC32=0x{read:08X}"))
                            }
                            (None, Some(write)) => {
                                i18n::string(&format!(" · 写入 CRC32=0x{write:08X}"))
                            }
                            (None, None) => String::new(),
                        }
                    } else {
                        active
                            .as_ref()
                            .and_then(|data| {
                                if start < data.len() {
                                    Some(crc32(&data[start..end.min(data.len())]))
                                } else {
                                    None
                                }
                            })
                            .map(|crc| format!(" · CRC32=0x{crc:08X}"))
                            .unwrap_or_default()
                    }
                } else {
                    String::new()
                };
                let pending_text = self
                    .hex_pending_nibble
                    .map(|(_, high)| format!(" · 高半字节 {high:X}_"))
                    .unwrap_or_default();
                i18n::string(&format!(
                    "选区 0x{start:X}..0x{end:X} · {len} 字节{scope}{crc_text}{pending_text}"
                ))
            }
            None => {
                i18n::tr("点击字节选择 · Shift+点击扩展 · Ctrl+A 全选 · 直接输入十六进制字节覆写")
                    .to_string()
            }
        };
        let dual_buffers = self.dual_buffer_layout();
        let mut range_columns: Vec<GridLength> = vec![
            GridLength::Auto,
            GridLength::Auto,
            GridLength::Auto,
            GridLength::Auto,
            GridLength::Auto,
            GridLength::STAR,
        ];
        let (first_box, second_box, mode_label, mode_tip) = match self.range_mode {
            RangeInputMode::OffsetLength => (
                TextBox::new()
                    .text(self.offset_text.clone())
                    .width(100.0)
                    .height(24.0)
                    .min_height(24.0)
                    .padding(Thickness::new(8.0, 0.0, 8.0, 0.0))
                    .font_size(12.0)
                    .automation_name("偏移")
                    .is_enabled(idle)
                    .on_text_changed(
                        context.callback(|v: Rc<str>| Message::OffsetChanged(v.to_string())),
                    ),
                TextBox::new()
                    .text(self.length_text.clone())
                    .width(100.0)
                    .height(24.0)
                    .min_height(24.0)
                    .padding(Thickness::new(8.0, 0.0, 8.0, 0.0))
                    .font_size(12.0)
                    .automation_name("长度")
                    .is_enabled(idle)
                    .on_text_changed(
                        context.callback(|v: Rc<str>| Message::LengthChanged(v.to_string())),
                    ),
                "偏移 / 长度 ⇄",
                "当前按 偏移 / 长度 输入（左框=偏移，右框=长度）；点击切换为 起点 / 终点",
            ),
            RangeInputMode::StartEnd => (
                TextBox::new()
                    .text(self.start_text.clone())
                    .width(100.0)
                    .height(24.0)
                    .min_height(24.0)
                    .padding(Thickness::new(8.0, 0.0, 8.0, 0.0))
                    .font_size(12.0)
                    .automation_name("起点")
                    .is_enabled(idle)
                    .on_text_changed(
                        context.callback(|v: Rc<str>| Message::StartChanged(v.to_string())),
                    ),
                TextBox::new()
                    .text(self.end_text.clone())
                    .width(100.0)
                    .height(24.0)
                    .min_height(24.0)
                    .padding(Thickness::new(8.0, 0.0, 8.0, 0.0))
                    .font_size(12.0)
                    .automation_name("终点")
                    .is_enabled(idle)
                    .on_text_changed(
                        context.callback(|v: Rc<str>| Message::EndChanged(v.to_string())),
                    ),
                "起点 / 终点 ⇄",
                "当前按 起点 / 终点 输入（左框=起点，右框=终点）；终点为不包含的结束地址，长度 = 终点 - 起点；点击切换为 偏移 / 长度",
            ),
        };
        let mut range_children: Vec<View> = vec![
            Button::new()
                .automation_name("切换范围模式")
                .content(
                    TextBlock::new()
                        .text(i18n::tr(mode_label))
                        .font_size(12.0)
                        .text_trimming(TextTrimming::CharacterEllipsis),
                )
                .height(24.0)
                .padding(Thickness::xy(8.0, 2.0))
                .is_enabled(idle)
                .on_click(context.message(Message::ToggleRangeMode))
                .grid_column(0)
                .tooltip(i18n::tr(mode_tip)),
            first_box.grid_column(1).into(),
            second_box.grid_column(2).into(),
            Button::new()
                .content(TextBlock::new().text(i18n::tr("整片")).font_size(12.0))
                .height(24.0)
                .padding(Thickness::xy(10.0, 1.0))
                .is_enabled(has_chip && idle)
                .on_click(context.message(Message::SetFullRange))
                .grid_column(3)
                .into(),
            Button::new()
                .content(TextBlock::new().text(i18n::tr("跳转视图")).font_size(12.0))
                .height(24.0)
                .padding(Thickness::xy(10.0, 1.0))
                .is_enabled(has_buffer && idle)
                .on_click(context.message(Message::JumpHexView))
                .grid_column(4)
                .into(),
            TextBlock::new()
                .text(selection_text)
                .font_size(11.0)
                .foreground(muted_color(dark))
                .text_trimming(TextTrimming::CharacterEllipsis)
                .is_text_selection_enabled(true)
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(5)
                .into(),
        ];
        if !dual_buffers {
            range_columns.push(GridLength::Auto);
            let next_view = match self.buffer_view {
                BufferView::Read => BufferView::Write,
                BufferView::Write => BufferView::Read,
            };
            range_children.push(
                Button::new()
                    .automation_name("切换缓冲区")
                    .content(TextBlock::new().text(i18n::string(&format!(
                        "当前: {} ⇄",
                        self.active_buffer_label()
                    ))).font_size(12.0))
                    .height(24.0)
                    .padding(Thickness::xy(10.0, 1.0))
                    .is_enabled(has_buffer && idle)
                    .on_click(context.message(Message::SelectBufferView(next_view)))
                    .grid_column(6)
                    .into(),
            );
        }
        let range_bar = Border::new()
            .background(ThemeBrush::CardBackground)
            .border_brush(ThemeBrush::CardStroke)
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(6.0)
            .padding(Thickness::xy(6.0, 2.0))
            .content(
                Grid::new()
                    .columns(range_columns)
                    .column_spacing(6.0)
                    .children(range_children),
            );

        let output_title = i18n::string(&self.output_title);
        let output_body = i18n::translated_block(&self.output_text);
        let output_text = if self.output_text.is_empty() {
            i18n::tr("暂无输出：执行 SFDP、坏块扫描或读写操作后在此显示详情。").to_string()
        } else if self.output_title.is_empty() {
            output_body
        } else {
            format!("[{output_title}]\n{output_body}")
        };
        let footer_height: f64 = 92.0;
        let chip_models = self.chip_model_set();
        let log_paragraphs: Vec<RichTextParagraph> = if self.logs.is_empty() {
            vec![RichTextParagraph::new([RichTextInline::Run(
                RichTextRun::colored(i18n::tr("暂无日志"), muted_color(dark)),
            )])]
        } else {
            self.logs
                .iter()
                .flat_map(|(_, text)| colored_log_paragraphs(text, dark, &chip_models))
                .collect()
        };
        let detail_paragraphs = colored_log_paragraphs(&output_text, dark, &chip_models);
        let log_scroll_view = ScrollView::new()
            .height(footer_height)
            .content_orientation(ScrollingContentOrientation::Vertical)
            .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Hidden)
            .element_ref(&self.log_scroll)
            .content(
                RichTextBlock::new()
                    .paragraphs(RichText::new(log_paragraphs))
                    .font_size(11.5)
                    .text_wrapping(TextWrapping::Wrap)
                    .is_text_selection_enabled(true)
                    .margin(scroll_content_margin()),
            );
        let detail_scroll_view = ScrollView::new()
            .height(footer_height)
            .content_orientation(ScrollingContentOrientation::Vertical)
            .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Hidden)
            .element_ref(&self.detail_scroll)
            .content(
                RichTextBlock::new()
                    .paragraphs(RichText::new(detail_paragraphs))
                    .font_size(11.5)
                    .text_wrapping(TextWrapping::Wrap)
                    .is_text_selection_enabled(true)
                    .margin(scroll_content_margin()),
            );
        let logs_panel = StackPanel::new().spacing(2.0).children((
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .children((
                    TextBlock::new()
                        .text(i18n::tr("操作日志"))
                        .font_size(11.0)
                        .font_weight(FontWeight::SEMI_BOLD)
                        .foreground(muted_color(dark))
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0),
                    Button::new()
                        .style(ButtonStyle::Subtle)
                        .automation_name("日志回到底部")
                        .content(TextBlock::new().text(i18n::tr("↓ 最新")).font_size(10.0))
                        .padding(Thickness::xy(6.0, 0.0))
                        .on_click(context.message(Message::ScrollLogsToBottom))
                        .grid_column(1),
                )),
            log_scroll_view,
        ));
        let details_panel = StackPanel::new().spacing(2.0).children((
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .children((
                    TextBlock::new()
                        .text(i18n::tr("结果 / 详情"))
                        .font_size(11.0)
                        .font_weight(FontWeight::SEMI_BOLD)
                        .foreground(muted_color(dark))
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0),
                    Button::new()
                        .style(ButtonStyle::Subtle)
                        .automation_name("详情回到底部")
                        .content(TextBlock::new().text(i18n::tr("↓ 最新")).font_size(10.0))
                        .padding(Thickness::xy(6.0, 0.0))
                        .on_click(context.message(Message::ScrollDetailsToBottom))
                        .grid_column(1),
                )),
            detail_scroll_view,
        ));
        let bottom_card = card(
            Grid::new()
                .columns([GridLength::STAR, GridLength::STAR])
                .column_spacing(10.0)
                .children((logs_panel.grid_column(0), details_panel.grid_column(1))),
        );

        let right_panel = Grid::new()
            .rows([GridLength::Auto, GridLength::STAR, GridLength::Auto])
            .row_spacing(6.0)
            .children((
                range_bar.grid_row(0),
                self.view_hex_panel(context).grid_row(1),
                bottom_card.grid_row(2),
            ));

        let main_grid = Grid::new()
            .columns([GridLength::Pixel(sidebar_width), GridLength::STAR])
            .column_spacing(8.0)
            .children((left_panel.grid_column(0), right_panel.grid_column(1)));

        // ---- Bottom status bar ----
        let status_dot = TextBlock::new()
            .text(if self.connected { "●" } else { "○" })
            .font_size(12.0)
            .foreground(status_dot_color(self.connected, dark))
            .vertical_alignment(VerticalAlignment::Center);
        let status_text = if self.connected {
            i18n::string(&format!("设备在线 · {}", self.connection_summary))
        } else {
            i18n::tr("设备离线 · 点击“自动探测”或选择接口/驱动和板型后点击“连接”").to_string()
        };
        let progress_bar_width = if self.log_metrics.viewport_width > 120.0 {
            self.log_metrics.viewport_width
        } else {
            360.0
        };
        let progress_metrics = format_progress_metrics(
            self.progress,
            self.progress_elapsed_ms,
            self.progress_eta_ms,
            self.progress_rate_bytes_per_sec,
        );
        let overall_chip_size = self
            .progress_chip_size
            .or_else(|| self.selected_chip.as_ref().map(|chip| chip.size))
            .unwrap_or(0);
        let overall_offset = self
            .progress_offset
            .map(|offset| offset.min(overall_chip_size))
            .unwrap_or(0);
        let overall_pct = if overall_chip_size > 0 {
            (overall_offset as f64 * 100.0 / overall_chip_size as f64).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let mut overall_label = if overall_chip_size > 0 {
            if self.progress_offset.is_some() {
                format!("总进度 {overall_pct:.1}% · 0x{overall_offset:X} / 0x{overall_chip_size:X}")
            } else {
                format!("总进度 -- · 0x0 / 0x{overall_chip_size:X}")
            }
        } else {
            "总进度 --".to_string()
        };
        if let Some(segment) = self.progress_segment {
            overall_label.push_str(&format!(
                " · RMW段 0x{:X} - 0x{:X}",
                segment.offset,
                segment.end().unwrap_or(segment.offset)
            ));
        }
        let overall_fill_width = progress_bar_width * overall_pct / 100.0;
        let overall_track_color = if dark {
            Color::rgb(62, 66, 74)
        } else {
            Color::rgb(220, 224, 230)
        };
        let overall_fill_color = if dark {
            Color::rgb(96, 165, 250)
        } else {
            Color::rgb(0, 103, 192)
        };
        let overall_segment_color = if dark {
            Color::rgb(255, 190, 60)
        } else {
            Color::rgb(210, 120, 0)
        };
        let mut overall_overlay: Vec<View> = Vec::new();
        if overall_fill_width > 0.0 {
            overall_overlay.push(
                Border::new()
                    .width(overall_fill_width)
                    .height(8.0)
                    .corner_radius(4.0)
                    .background(overall_fill_color)
                    .canvas_left(0.0)
                    .canvas_top(0.0)
                    .into(),
            );
        }
        if overall_chip_size > 0
            && let Some(segment) = self.progress_segment
        {
            let start = (segment.offset.min(overall_chip_size) as f64 / overall_chip_size as f64
                * progress_bar_width)
                .clamp(0.0, progress_bar_width);
            let end = (segment
                .offset
                .saturating_add(segment.len)
                .min(overall_chip_size) as f64
                / overall_chip_size as f64
                * progress_bar_width)
                .clamp(0.0, progress_bar_width);
            let segment_width = (end - start).max(2.0).min(progress_bar_width - start);
            if segment_width > 0.0 {
                overall_overlay.push(
                    Rectangle::new()
                        .width(segment_width)
                        .height(8.0)
                        .fill(overall_segment_color)
                        .opacity(0.78)
                        .radius_x(2.0)
                        .radius_y(2.0)
                        .canvas_left(start)
                        .canvas_top(0.0)
                        .into(),
                );
            }
        }
        let overall_bar = Grid::new().width(progress_bar_width).height(8.0).children((
            Border::new()
                .width(progress_bar_width)
                .height(8.0)
                .corner_radius(4.0)
                .background(overall_track_color),
            Canvas::new()
                .width(progress_bar_width)
                .height(8.0)
                .is_hit_test_visible(false)
                .children(overall_overlay),
        ));
        let overall_progress_panel = StackPanel::new()
            .orientation(Orientation::Vertical)
            .spacing(3.0)
            .width(progress_bar_width)
            .children((
                TextBlock::new()
                    .text(i18n::string(&overall_label))
                    .font_size(10.0)
                    .foreground(muted_color(dark))
                    .text_trimming(TextTrimming::CharacterEllipsis)
                    .is_text_selection_enabled(false)
                    .automation_name("总进度信息"),
                overall_bar.automation_name("总进度"),
                ProgressBar::new()
                    .minimum(0.0)
                    .maximum(100.0)
                    .value(self.progress)
                    .width(progress_bar_width)
                    .automation_name("分进度"),
            ));
        let status_bar = bar_card(
            Grid::new()
                .columns([
                    GridLength::STAR,
                    GridLength::Auto,
                    GridLength::Auto,
                    GridLength::Auto,
                    GridLength::Auto,
                ])
                .column_spacing(8.0)
                .children((
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(4.0)
                        .children((
                            status_dot,
                            TextBlock::new()
                                .text(status_text)
                                .font_size(11.5)
                                .text_trimming(TextTrimming::CharacterEllipsis)
                                .is_text_selection_enabled(false)
                                .vertical_alignment(VerticalAlignment::Center),
                        ))
                        .grid_column(0),
                    overall_progress_panel.grid_column(1),
                    TextBlock::new()
                        .text(i18n::string(&progress_metrics))
                        .font_size(10.5)
                        .text_trimming(TextTrimming::CharacterEllipsis)
                        .is_text_selection_enabled(false)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(2),
                    TextBlock::new()
                        .text(i18n::string(&self.progress_text))
                        .font_size(10.5)
                        .max_width(130.0)
                        .text_trimming(TextTrimming::CharacterEllipsis)
                        .is_text_selection_enabled(false)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(3),
                    Button::new()
                        .content(i18n::tr("取消"))
                        .style(ButtonStyle::Subtle)
                        .is_enabled(self.busy && !self.cancel_requested && !self.firmware_updating)
                        .on_click(context.message(Message::CancelOperation))
                        .grid_column(4),
                )),
        );

        let any_auto = self.auto_id_check
            || self.auto_erase
            || self.auto_blank_check
            || self.auto_write
            || self.auto_verify;
        let auto_bar = bar_card(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0)
                .children((
                    TextBlock::new()
                        .text(i18n::tr(
                            "自动操作（顺序：ID 校验 → 擦除 → 查空 → 写入 → 校验）",
                        ))
                        .font_size(11.5)
                        .font_weight(FontWeight::SEMI_BOLD)
                        .vertical_alignment(VerticalAlignment::Center),
                    CheckBox::new()
                        .content(i18n::tr("ID 校验"))
                        .min_width(0.0)
                        .is_checked(self.auto_id_check)
                        .is_enabled(idle)
                        .on_is_checked_changed(context.callback(Message::AutoIdChanged)),
                    CheckBox::new()
                        .content(i18n::tr("擦除"))
                        .min_width(0.0)
                        .is_checked(self.auto_erase)
                        .is_enabled(idle)
                        .on_is_checked_changed(context.callback(Message::AutoEraseChanged)),
                    CheckBox::new()
                        .content(i18n::tr("查空"))
                        .min_width(0.0)
                        .is_checked(self.auto_blank_check)
                        .is_enabled(idle)
                        .on_is_checked_changed(context.callback(Message::AutoBlankChanged)),
                    CheckBox::new()
                        .content(i18n::tr("写入"))
                        .min_width(0.0)
                        .is_checked(self.auto_write)
                        .is_enabled(idle)
                        .on_is_checked_changed(context.callback(Message::AutoWriteChanged)),
                    CheckBox::new()
                        .content(i18n::tr("校验"))
                        .min_width(0.0)
                        .is_checked(self.auto_verify)
                        .is_enabled(idle)
                        .on_is_checked_changed(context.callback(Message::AutoVerifyChanged)),
                    Button::new()
                        .content(i18n::tr("开始自动"))
                        .style(ButtonStyle::Accent)
                        .is_enabled(can_op && any_auto)
                        .on_click(context.message(Message::RunAuto)),
                )),
        );
        let mut root_rows: Vec<GridLength> = Vec::new();
        let mut root_children: Vec<View> = Vec::new();
        let mut next_row = 0i32;
        if self.info.is_some() {
            root_rows.push(GridLength::Auto);
            root_children.push(info_bar.grid_row(next_row).into());
            next_row += 1;
        }
        root_rows.push(GridLength::Auto);
        root_children.push(menu_bar.grid_row(next_row).into());
        next_row += 1;
        root_rows.push(GridLength::Auto);
        root_children.push(toolbar.grid_row(next_row).into());
        next_row += 1;
        if self.auto_panel_open {
            root_rows.push(GridLength::Auto);
            root_children.push(auto_bar.grid_row(next_row).into());
            next_row += 1;
        }
        root_rows.push(GridLength::STAR);
        root_children.push(main_grid.grid_row(next_row).into());
        next_row += 1;
        root_rows.push(GridLength::Auto);
        root_children.push(status_bar.grid_row(next_row).into());
        let root = Grid::new()
            .rows(root_rows)
            .row_spacing(5.0)
            .margin(Thickness::new(8.0, 0.0, 8.0, 8.0))
            .children(root_children);

        let dialog_tones = dialog_button_overrides(dark);
        let with_dialog = if let Some(path) = &self.xtw_firmware_confirm {
            let message = format!(
                "将通过 XTW-5 BOOT 模式刷写固件包：\n\n{}\n\n刷写期间请勿断电或拔出 USB；完成后设备会自动重启并重新连接。\n若刷写中断或设备停留在 BOOT 模式，可再次点击“XTW固件更新”选择官方 .iap 固件包恢复。",
                path.display()
            );
            let message = i18n::string(&message);
            let dialog = ContentDialog::new()
                .is_open(true)
                .title(i18n::tr("确认 XTW-5 固件更新"))
                .primary_button_text(i18n::tr("开始刷写"))
                .close_button_text(i18n::tr("取消"))
                .default_button(ContentDialogButton::None)
                .resource_overrides(dialog_tones.clone())
                .content(
                    ScrollViewer::new()
                        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                        .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                        .max_height(220.0)
                        .content(
                            TextBlock::new()
                                .text(message)
                                .font_size(13.0)
                                .line_height(17.0)
                                .text_wrapping(TextWrapping::Wrap)
                                .is_text_selection_enabled(true)
                                .margin(scroll_content_margin()),
                        ),
                )
                .on_closed(context.callback(Message::XtwFirmwareConfirmClosed));
            root.content_dialog(dialog)
        } else if let Some(confirm) = &self.confirm {
            let title = match (confirm.action, confirm.differential, confirm.skip_blank) {
                (ConfirmAction::Write, true, true) => "确认跳空+差分写入",
                (ConfirmAction::Write, true, false) => "确认差分写入",
                (ConfirmAction::Write, false, true) => "确认跳空写入",
                (ConfirmAction::Write, false, false) => "确认写入",
                (ConfirmAction::Erase, _, _) => "确认擦除",
            };
            let primary = match (confirm.action, confirm.differential, confirm.skip_blank) {
                (ConfirmAction::Write, true, true) => "执行跳空+差分写入",
                (ConfirmAction::Write, true, false) => "执行差分写入",
                (ConfirmAction::Write, false, true) => "执行跳空写入",
                (ConfirmAction::Write, false, false) => "执行写入",
                (ConfirmAction::Erase, _, _) => "执行擦除",
            };
            let dialog = ContentDialog::new()
                .is_open(true)
                .title(i18n::tr(title))
                .primary_button_text(i18n::tr(primary))
                .close_button_text(i18n::tr("取消"))
                .default_button(ContentDialogButton::None)
                .resource_overrides(dialog_tones.clone())
                .content(
                    ScrollViewer::new()
                        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                        .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                        .max_height(220.0)
                        .content(
                            TextBlock::new()
                                .text(i18n::translated_block(&confirm.lines.join("\n")))
                                .font_size(13.0)
                                .line_height(17.0)
                                .text_wrapping(TextWrapping::Wrap)
                                .is_text_selection_enabled(true)
                                .margin(scroll_content_margin()),
                        ),
                )
                .on_closed(context.callback(Message::ConfirmClosed));
            root.content_dialog(dialog)
        } else if let Some(pattern) = &self.pattern_check_dialog {
            let target = self.pattern_check_target();
            let valid = target.is_some();
            let mut children: Vec<View> = Vec::new();
            children.push(
                small_text(format!(
                    "检查范围: 0x{:X} - 0x{:X}（{} 字节）。默认取当前选区；没有选区时取自范围输入。",
                    pattern.range.offset,
                    pattern.range.end().unwrap_or(pattern.range.offset),
                    pattern.range.len
                ))
                .foreground(muted_color(dark))
                .into(),
            );
            children.push(
                CheckBox::new()
                    .content(i18n::tr("按 DWORD（32 位小端）检查"))
                    .is_checked(pattern.dword)
                    .on_is_checked_changed(context.callback(Message::PatternDwordChanged))
                    .into(),
            );
            children.push(
                Grid::new()
                    .columns([
                        GridLength::Pixel(104.0),
                        GridLength::Pixel(110.0),
                        GridLength::STAR,
                    ])
                    .column_spacing(6.0)
                    .children((
                        compact_label("图案值 (HEX)").grid_column(0),
                        TextBox::new()
                            .text(pattern.value_text.clone())
                            .width(104.0)
                            .automation_name("图案检查值")
                            .on_text_changed(
                                context.callback(|v: Rc<str>| {
                                    Message::PatternValueChanged(v.to_string())
                                }),
                            )
                            .grid_column(1),
                        TextBlock::new()
                            .text(i18n::tr(if pattern.dword {
                                "1-8 位十六进制，例如 12345678（内存字节 78 56 34 12）"
                            } else {
                                "1-2 位十六进制，例如 FF / AA"
                            }))
                            .font_size(10.5)
                            .foreground(muted_color(dark))
                            .text_wrapping(TextWrapping::Wrap)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(2),
                    ))
                    .into(),
            );
            let summary = match target {
                Some((_, MemoryPattern::Byte(value))) => format!(
                    "将检查 0x{:X}..0x{:X}（{} 字节）内每个字节是否都为 0x{value:02X}。",
                    pattern.range.offset,
                    pattern.range.end().unwrap_or(pattern.range.offset),
                    pattern.range.len
                ),
                Some((_, MemoryPattern::Dword(value))) => {
                    let bytes = value.to_le_bytes();
                    format!(
                        "将检查 0x{:X}..0x{:X}（{} 字节）内每 4 字节是否都为小端 DWORD 0x{value:08X}（内存字节 {:02X} {:02X} {:02X} {:02X}）。",
                        pattern.range.offset,
                        pattern.range.end().unwrap_or(pattern.range.offset),
                        pattern.range.len,
                        bytes[0],
                        bytes[1],
                        bytes[2],
                        bytes[3]
                    )
                }
                None if pattern.dword && pattern.range.len % 4 != 0 => {
                    "DWORD 检查要求范围长度为 4 的倍数。".into()
                }
                None => "图案值无效：字节模式输入 1-2 位十六进制，DWORD 模式输入 1-8 位十六进制。"
                    .into(),
            };
            children.push(
                TextBlock::new()
                    .text(i18n::string(&summary))
                    .font_size(11.0)
                    .foreground(if valid {
                        muted_color(dark)
                    } else {
                        log_color(LogKind::Error, dark).unwrap_or_else(|| muted_color(dark))
                    })
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
            let dialog = ContentDialog::new()
                .is_open(true)
                .title(i18n::tr("图案检查"))
                .primary_button_text(i18n::tr("检查"))
                .close_button_text(i18n::tr("取消"))
                .default_button(ContentDialogButton::None)
                .resource_overrides(dialog_tones.clone())
                .is_primary_button_enabled(valid)
                .content(
                    StackPanel::new()
                        .spacing(8.0)
                        .children(children)
                        .width(430.0),
                )
                .on_closed(context.callback(Message::PatternDialogClosed));
            root.content_dialog(dialog)
        } else if let Some(fill) = &self.fill_dialog {
            let region_label = match fill.target {
                HexEditTarget::Buffer(BufferRegion::Main) => "写入缓冲 · 主存储区".to_string(),
                HexEditTarget::Buffer(BufferRegion::Spare) => "写入缓冲 · spare / OOB".to_string(),
                HexEditTarget::Security(index) => self
                    .selected_chip
                    .as_ref()
                    .and_then(|chip| chip.security_registers.get(index))
                    .map(|reg| format!("安全寄存器 {}", reg.number))
                    .unwrap_or_else(|| "安全寄存器".to_string()),
            };
            let target = self.fill_dialog_target();
            let valid = target.is_some();
            let (
                mode_label,
                first_label,
                second_label,
                first_text,
                second_text,
                first_msg,
                second_msg,
            ) = match fill.mode {
                RangeInputMode::OffsetLength => (
                    "偏移 / 长度 ⇄",
                    "偏移",
                    "长度",
                    fill.offset_text.clone(),
                    fill.length_text.clone(),
                    Message::FillOffsetChanged as fn(String) -> Message,
                    Message::FillLengthChanged as fn(String) -> Message,
                ),
                RangeInputMode::StartEnd => (
                    "起点 / 终点 ⇄",
                    "起始",
                    "终点",
                    fill.start_text.clone(),
                    fill.end_text.clone(),
                    Message::FillStartChanged as fn(String) -> Message,
                    Message::FillEndChanged as fn(String) -> Message,
                ),
            };
            let mut children: Vec<View> = Vec::new();
            children.push(
                small_text(format!(
                    "目标: {region_label}。范围默认取自当前选区；没有选区时取自范围输入（偏移/长度 或 起点/终点）。"
                ))
                .foreground(muted_color(dark))
                .into(),
            );
            children.push(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .automation_name("切换填充范围模式")
                    .content(TextBlock::new().text(i18n::tr(mode_label)).font_size(11.0))
                    .height(28.0)
                    .padding(Thickness::xy(8.0, 3.0))
                    .on_click(context.message(Message::ToggleFillRangeMode))
                    .into(),
            );
            children.push(
                Grid::new()
                    .columns([
                        GridLength::Pixel(52.0),
                        GridLength::Pixel(150.0),
                        GridLength::Pixel(52.0),
                        GridLength::Pixel(150.0),
                    ])
                    .column_spacing(6.0)
                    .children((
                        compact_label(first_label).grid_column(0),
                        TextBox::new()
                            .text(first_text)
                            .width(150.0)
                            .automation_name(format!("填充{first_label}"))
                            .on_text_changed(
                                context.callback(move |v: Rc<str>| first_msg(v.to_string())),
                            )
                            .grid_column(1),
                        compact_label(second_label).grid_column(2),
                        TextBox::new()
                            .text(second_text)
                            .width(150.0)
                            .automation_name(format!("填充{second_label}"))
                            .on_text_changed(
                                context.callback(move |v: Rc<str>| second_msg(v.to_string())),
                            )
                            .grid_column(3),
                    ))
                    .into(),
            );
            children.push(
                Grid::new()
                    .columns([
                        GridLength::Pixel(110.0),
                        GridLength::Pixel(90.0),
                        GridLength::STAR,
                    ])
                    .column_spacing(6.0)
                    .children((
                        compact_label("填充字节 (HEX)").grid_column(0),
                        TextBox::new()
                            .text(fill.value_text.clone())
                            .width(84.0)
                            .automation_name("填充字节")
                            .on_text_changed(
                                context.callback(|v: Rc<str>| {
                                    Message::FillValueChanged(v.to_string())
                                }),
                            )
                            .grid_column(1),
                        TextBlock::new()
                            .text(i18n::tr("单个字节，默认 FF，例如 0A"))
                            .font_size(10.5)
                            .foreground(muted_color(dark))
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(2),
                    ))
                    .into(),
            );
            let summary = match target {
                Some((_, range, value)) => format!(
                    "将把 0x{:X}..0x{:X}（{} 字节）填充为 0x{value:02X}",
                    range.offset,
                    range.end().unwrap_or(range.offset),
                    range.len
                ),
                None => {
                    "范围或填充字节无效：范围为非空且不越界，填充字节为 00..FF 的单个十六进制值。"
                        .into()
                }
            };
            children.push(
                TextBlock::new()
                    .text(i18n::string(&summary))
                    .font_size(11.0)
                    .foreground(if valid {
                        muted_color(dark)
                    } else {
                        log_color(LogKind::Error, dark).unwrap_or_else(|| muted_color(dark))
                    })
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
            let dialog = ContentDialog::new()
                .is_open(true)
                .title(i18n::tr("填充写入缓冲"))
                .primary_button_text(i18n::tr("填充"))
                .close_button_text(i18n::tr("取消"))
                .default_button(ContentDialogButton::None)
                .resource_overrides(dialog_tones.clone())
                .is_primary_button_enabled(valid)
                .content(
                    StackPanel::new()
                        .spacing(8.0)
                        .children(children)
                        .width(430.0),
                )
                .on_closed(context.callback(Message::FillDialogClosed));
            root.content_dialog(dialog)
        } else if let Some(action) = self.xtw_read_boost_risk {
            let action_line = match action {
                ReadBoostRiskAction::EnableReadBoost => {
                    "即将开启“读取翻倍”：SPI 速率 18 MHz + 读取翻倍 → 读数据阶段 36 MHz。"
                }
                ReadBoostRiskAction::SelectSpiSpeed(_) => {
                    "即将切换到 SPI 速率 18 MHz；当前已勾选“读取翻倍” → 读数据阶段 36 MHz。"
                }
            };
            let message = format!(
                "{action_line}\n\n接近硬件时序极限，实测需要通过固件校正补偿，是否接受风险？\n\n确认后主机会在读取时自动探测 36 MHz 数据采样；若检测到 1-bit 延迟，则按每 8192 B 原始数据解码 8191 B 进行对齐补偿，末尾不足部分回退到未升档读取。补偿依赖板卡与芯片时序，仍可能失败。"
            );
            let message = i18n::string(&message);
            let dialog = ContentDialog::new()
                .is_open(true)
                .title(i18n::tr("接近硬件时序极限"))
                .primary_button_text(i18n::tr("接受风险并继续"))
                .close_button_text(i18n::tr("取消"))
                .default_button(ContentDialogButton::None)
                .resource_overrides(dialog_tones.clone())
                .content(
                    ScrollViewer::new()
                        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                        .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                        .max_height(220.0)
                        .content(
                            TextBlock::new()
                                .text(message)
                                .font_size(13.0)
                                .line_height(17.0)
                                .text_wrapping(TextWrapping::Wrap)
                                .is_text_selection_enabled(true)
                                .margin(scroll_content_margin()),
                        ),
                )
                .on_closed(context.callback(Message::XtwReadBoostRiskClosed));
            root.content_dialog(dialog)
        } else {
            root.into()
        };

        let title = i18n::tr("OmniProg-rs · 通用编程器");
        context.window_title(title);
        let title_text = TextBlock::new()
            .text(title)
            .font_size(14.5)
            .font_weight(FontWeight::SEMI_BOLD)
            .vertical_alignment(VerticalAlignment::Center);
        let title_icon = Image::new()
            .source_data(EncodedImage::from_static(APP_ICON_PNG))
            .width(18.0)
            .height(18.0)
            .vertical_alignment(VerticalAlignment::Center);
        let title_content = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((title_icon, title_text));
        let title_header = Border::new()
            .padding(Thickness::new(12.0, 0.0, 0.0, 0.0))
            .content(title_content);
        let language_label = match self.language {
            Language::Zh => "EN",
            Language::En => "中文",
        };
        let language_tip = i18n::tr(match self.language {
            Language::Zh => "切换到英文",
            Language::En => "切换到中文",
        });
        let language_button = Button::new()
            .style(ButtonStyle::Subtle)
            .automation_name("切换语言")
            .content(TextBlock::new().text(language_label).font_size(12.0))
            .min_width(48.0)
            .height(CAPTION_BUTTON_HEIGHT)
            .padding(Thickness::xy(8.0, 0.0))
            .vertical_alignment(VerticalAlignment::Top)
            .on_click(context.message(Message::ToggleLanguage))
            .tooltip(language_tip);
        let pin_button = Button::new()
            .style(ButtonStyle::Accent)
            .automation_name("置顶")
            .content(TextBlock::new().text(i18n::tr("置顶")).font_size(12.0))
            .width(CAPTION_BUTTON_WIDTH)
            .height(CAPTION_BUTTON_HEIGHT)
            .padding(Thickness::xy(0.0, 0.0))
            .vertical_alignment(VerticalAlignment::Top)
            .on_click(context.message(Message::ToggleAlwaysOnTop));
        // Keep the pin button outside the TitleBar element's non-client
        // hit-test region, directly before the system caption cluster, and
        // top-aligned with the caption buttons. Leave the rightmost 138 DIP
        // clear for Minimize / Maximize / Close.
        let title_row = Grid::new()
            .columns([
                GridLength::STAR,
                GridLength::Auto,
                GridLength::Auto,
                GridLength::Auto,
            ])
            .children((
                TitleBar::new()
                    .title("")
                    .left_header(title_header)
                    .grid_column(0),
                Grid::new().children((language_button,)).grid_column(1),
                pin_button.grid_column(2),
                Border::new().width(CAPTION_BUTTONS_WIDTH).grid_column(3),
            ));
        Grid::new()
            .rows([GridLength::Auto, GridLength::STAR])
            .children((title_row, Border::new().grid_row(1).content(with_dialog)))
            .into()
    }
}

impl OmniProgApp {
    fn can_fast_verify(&self) -> bool {
        self.fast_verify_supported
            && self
                .selected_chip
                .as_ref()
                .is_some_and(|chip| chip.family == ChipFamily::SpiNor)
    }

    fn spi_speed_selector_index(&self) -> usize {
        if self.spi_auto_train {
            0
        } else {
            self.spi_speed_index.min(SpiSpeed::ALL.len() - 1) + 1
        }
    }

    fn spi_vcc_from_index(index: usize) -> Option<SpiVcc> {
        if index == 0 {
            None
        } else {
            SpiVcc::ALL.get(index - 1).copied()
        }
    }

    fn spi_vcc_index_of(vcc: Option<SpiVcc>) -> usize {
        vcc.and_then(|value| SpiVcc::ALL.iter().position(|item| *item == value))
            .map(|index| index + 1)
            .unwrap_or(0)
    }

    fn select_xtw_auto_train(&mut self) {
        if self.transport_index != 4 || self.busy {
            return;
        }
        if self.connected {
            let Some(chip) = self.selected_chip.as_ref() else {
                self.push_log("XTW-5 Auto train 需要先选择 SPI NOR 芯片".into());
                return;
            };
            if chip.family != ChipFamily::SpiNor {
                self.push_log("XTW-5 Auto train 仅支持 SPI NOR 芯片".into());
                return;
            }
        } else if self
            .selected_chip
            .as_ref()
            .is_some_and(|chip| chip.family != ChipFamily::SpiNor)
        {
            self.push_log("XTW-5 Auto train 仅支持 SPI NOR 芯片".into());
            return;
        }
        self.spi_auto_train = true;
        self.read_boost_enabled = false;
        self.read_boost_applied = false;
        self.write_boost_enabled = false;
        self.write_boost_applied = false;
        if self.connected {
            if self.read_boost_supported {
                self.service
                    .send(Command::SetXtwReadBoost { enabled: false });
            }
            if self.write_boost_supported {
                self.service
                    .send(Command::SetXtwWriteBoost { enabled: false });
            }
            self.start_xtw_spi_training();
        } else {
            self.push_log(
                "已切换到 XTW-5 Auto train，连接并选择 SPI NOR 芯片后自动开始训练".into(),
            );
        }
    }

    fn start_xtw_spi_training(&mut self) {
        if self.busy || self.transport_index != 4 || !self.connected || self.firmware_updating {
            return;
        }
        let Some(chip) = self.selected_chip.as_ref() else {
            return;
        };
        if chip.family != ChipFamily::SpiNor {
            if self.spi_auto_train {
                self.spi_auto_train = false;
                self.push_log("XTW-5 Auto train 仅支持 SPI NOR 芯片，已退出 Auto train".into());
            }
            return;
        }
        self.start_busy("SPI自动训练");
        self.service.send(Command::TrainXtwSpi);
    }

    fn maybe_start_auto_train(&mut self) {
        if self.spi_auto_train {
            self.start_xtw_spi_training();
        }
    }

    fn apply_xtw_spi_speed_selection(&mut self, index: usize) {
        self.spi_speed_index = index;
        self.spi_speed_dirty = true;
        let speed = SpiSpeed::ALL[index];
        if self.connected && !self.busy {
            self.service.send(Command::SetSpiSpeed { speed });
        } else if !self.connected {
            self.push_log(format!(
                "已选择 XTW-5 SPI 速率 {}，连接后应用",
                speed.label()
            ));
        }
    }

    fn apply_xtw_read_boost_selection(&mut self, enabled: bool) {
        if enabled && !self.xtw_channel_allows_boost() {
            self.read_boost_enabled = false;
            self.read_boost_applied = false;
            self.push_log(
                "当前为 XTW-5 通道 1（SPI2），固定最高 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）"
                    .into(),
            );
            return;
        }
        self.read_boost_enabled = enabled;
        if self.connected {
            self.service.send(Command::SetXtwReadBoost { enabled });
        } else {
            self.push_log(format!(
                "已选择 XTW-5 读取翻倍{}，连接后应用",
                if enabled { "开启" } else { "关闭" }
            ));
        }
    }

    fn xtw_channel_allows_boost(&self) -> bool {
        if self.connected && self.channel_supported {
            self.channel_active != Some(1)
        } else {
            self.channel_index != 2
        }
    }

    fn is_xtw_36mhz_read_combo(&self, speed_index: usize, read_boost_enabled: bool) -> bool {
        self.transport_index == 4
            && read_boost_enabled
            && self.xtw_channel_allows_boost()
            && SpiSpeed::ALL.get(speed_index).copied() == Some(SpiSpeed::Mhz18)
    }

    fn hex_tab_button(
        label: String,
        active: bool,
        automation: String,
        callback: impl IntoUnitCallback,
    ) -> Button {
        Button::new()
            .style(if active {
                ButtonStyle::Accent
            } else {
                ButtonStyle::Subtle
            })
            .automation_name(automation)
            .content(TextBlock::new().text(i18n::string(&label)).font_size(11.5))
            .height(28.0)
            .padding(Thickness::xy(10.0, 2.0))
            .on_click(callback)
    }

    fn hex_focus_wrapper(&self, context: &mut ViewContext<Self>, content: View) -> Border {
        let key_sender = context.sender();
        let on_key = RoutedCallback::new(move |event: KeyEventInfo| {
            let control = event.modifiers.contains(InputModifiers::CONTROL);
            let handled = match event.key {
                VirtualKey::A | VirtualKey::C | VirtualKey::V if control => true,
                VirtualKey::LEFT
                | VirtualKey::RIGHT
                | VirtualKey::UP
                | VirtualKey::DOWN
                | VirtualKey::HOME
                | VirtualKey::END
                | VirtualKey::PAGE_UP
                | VirtualKey::PAGE_DOWN
                | VirtualKey::ESCAPE => true,
                _ => false,
            };
            if handled {
                let _ = key_sender.send(Message::HexKey(event));
            }
            handled
        });
        let char_sender = context.sender();
        let on_char = RoutedCallback::new(move |event: CharacterEventInfo| {
            let is_hex =
                char::from_u32(event.character as u32).is_some_and(|ch| ch.is_ascii_hexdigit());
            if is_hex {
                let _ = char_sender.send(Message::HexChar(event.character));
            }
            is_hex
        });
        let menu_sender = context.sender();
        let menu = Menu::new(
            [
                MenuItem::item("fill", i18n::tr("填充...")),
                MenuItem::item("insert_paste", i18n::tr("插入粘贴")),
                MenuItem::separator("sep"),
                MenuItem::item("select_all", i18n::tr("全选")),
            ],
            move |key: Key| {
                let action = key.as_str().unwrap_or_default().to_string();
                let _ = menu_sender.send(Message::HexContextAction(action));
            },
        );
        let focusable: View = Border::new()
            .element_ref(&self.hex_focus)
            .is_tab_stop(true)
            .allow_focus_on_interaction(true)
            .on_preview_key_down(on_key)
            .on_character_received(on_char)
            .content(content)
            .menu(menu);
        Border::new().content(focusable)
    }

    fn hex_body_view(
        &self,
        context: &mut ViewContext<Self>,
        data: Arc<Vec<u8>>,
        data_rev: u64,
        start_row: usize,
        total_rows: usize,
    ) -> Border {
        let dark = self.dark;
        let sender = context.sender();
        let selection = self.hex_selection;
        let pending_nibble = self.hex_pending_nibble;
        let click_view = self.buffer_view;
        let window_rows = total_rows.saturating_sub(start_row).min(HEX_WINDOW_ROWS);
        let source_rev = hex_source_revision(
            data_rev,
            dark,
            self.hex_layout_mode(),
            start_row,
            total_rows,
            selection.map(|selection| (selection.anchor, selection.focus)),
            pending_nibble,
            Arc::as_ptr(&data) as usize as u64,
            0,
        );
        let row_data = Arc::clone(&data);
        let source = VirtualSource::new(
            source_rev,
            window_rows,
            move |index| (start_row + index) as u64,
            move |index| {
                let row = start_row + index;
                let row_start = row * HEX_ROW_BYTES;
                let (first_selected_row, last_selected_row) = selection
                    .map(HexSelection::row_bounds)
                    .unwrap_or((usize::MAX, usize::MAX));
                let is_selected = row >= first_selected_row && row <= last_selected_row;
                let ascii = hex_ascii_line(&row_data, row_start);
                let marker = if is_selected { "▶" } else { " " };
                let row_grid = Grid::new()
                    .columns([
                        GridLength::Pixel(HEX_ADDR_WIDTH),
                        GridLength::Pixel(HEX_CELL_WIDTH * HEX_ROW_BYTES as f64),
                        GridLength::STAR,
                    ])
                    .height(HEX_ROW_HEIGHT)
                    .children((
                        TextBlock::new()
                            .text(format!("{marker}{row_start:08X}"))
                            .font_family(HEX_FONT)
                            .font_size(11.5)
                            .line_height(17.0)
                            .foreground(hex_blue(dark))
                            .padding(Thickness::xy(2.0, 0.0))
                            .grid_column(0),
                        hex_row_bytes_panel(
                            &row_data,
                            row_start,
                            HEX_CELL_WIDTH,
                            0,
                            hex_ink(dark),
                            hex_ink(dark),
                            selection,
                            pending_nibble,
                            dark,
                            sender.clone(),
                            click_view,
                        )
                        .grid_column(1),
                        TextBlock::new()
                            .text(ascii)
                            .font_family(HEX_FONT)
                            .font_size(12.0)
                            .line_height(17.0)
                            .foreground(hex_blue(dark))
                            .padding(Thickness::xy(5.0, 0.0))
                            .grid_column(2),
                    ));
                Border::new()
                    .height(HEX_ROW_HEIGHT)
                    .horizontal_alignment(HorizontalAlignment::Stretch)
                    .background(if is_selected {
                        hex_row_selected_bg(dark)
                    } else {
                        hex_bg(dark)
                    })
                    .content(row_grid)
            },
        );
        let repeater = ItemsRepeater::new()
            .virtual_source(source)
            .vertical_alignment(VerticalAlignment::Top)
            .margin(Thickness::new(
                0.0,
                start_row as f64 * HEX_ROW_HEIGHT,
                0.0,
                0.0,
            ));
        let scroll = ScrollView::new()
            .element_ref(&self.hex_scroll)
            .content_orientation(ScrollingContentOrientation::Vertical)
            .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Hidden)
            .content(
                Grid::new()
                    .height(total_rows as f64 * HEX_ROW_HEIGHT)
                    .margin(scroll_content_margin())
                    .children((repeater,)),
            );
        let key = format!("hex-{data_rev:X}");
        let body: View = Grid::new().keyed_children([keyed(key, scroll)]).into();
        self.hex_focus_wrapper(context, body)
    }

    fn hex_body_view_dual(
        &self,
        context: &mut ViewContext<Self>,
        read_data: Arc<Vec<u8>>,
        write_data: Arc<Vec<u8>>,
        data_rev: u64,
        start_row: usize,
        total_rows: usize,
    ) -> Border {
        let dark = self.dark;
        let show_ascii = self.dual_buffer_ascii();
        let sender = context.sender();
        let selection = self.hex_selection;
        let pending_nibble = self.hex_pending_nibble;
        let window_rows = total_rows.saturating_sub(start_row).min(HEX_WINDOW_ROWS);
        let source_rev = hex_source_revision(
            data_rev,
            dark,
            self.hex_layout_mode(),
            start_row,
            total_rows,
            selection.map(|selection| (selection.anchor, selection.focus)),
            pending_nibble,
            Arc::as_ptr(&read_data) as usize as u64,
            Arc::as_ptr(&write_data) as usize as u64,
        );
        let read_row_data = Arc::clone(&read_data);
        let write_row_data = Arc::clone(&write_data);
        let cell_width = if show_ascii {
            HEX_CELL_WIDTH
        } else {
            HEX_COMPACT_CELL_WIDTH
        };
        let bytes_width = cell_width * HEX_ROW_BYTES as f64;
        let ink = hex_ink(dark);
        let read_diff = diff_read_accent(dark);
        let write_diff = diff_write_accent(dark);
        let source = VirtualSource::new(
            source_rev,
            window_rows,
            move |index| (start_row + index) as u64,
            move |index| {
                let row = start_row + index;
                let row_start = row * HEX_ROW_BYTES;
                let (first_selected_row, last_selected_row) = selection
                    .map(HexSelection::row_bounds)
                    .unwrap_or((usize::MAX, usize::MAX));
                let is_selected = row >= first_selected_row && row <= last_selected_row;
                let mut diff_mask = 0u16;
                for column in 0..HEX_ROW_BYTES {
                    let byte_index = row_start + column;
                    if read_row_data.get(byte_index) != write_row_data.get(byte_index) {
                        diff_mask |= 1u16 << column;
                    }
                }
                let marker = if is_selected { "▶" } else { " " };
                let address = format!("{marker}{row_start:08X}");
                let (columns, mut children) = if show_ascii {
                    (
                        vec![
                            GridLength::Pixel(HEX_ADDR_WIDTH),
                            GridLength::Pixel(bytes_width),
                            GridLength::Pixel(HEX_ASCII_WIDTH),
                            GridLength::STAR,
                            GridLength::Pixel(HEX_ADDR_WIDTH),
                            GridLength::Pixel(bytes_width),
                            GridLength::Pixel(HEX_ASCII_WIDTH),
                        ],
                        Vec::new(),
                    )
                } else {
                    (
                        vec![
                            GridLength::Pixel(HEX_COMPACT_ADDR_WIDTH),
                            GridLength::Pixel(bytes_width),
                            GridLength::STAR,
                            GridLength::Pixel(bytes_width),
                        ],
                        Vec::new(),
                    )
                };
                if show_ascii {
                    children.push(
                        TextBlock::new()
                            .text(address.clone())
                            .font_family(HEX_FONT)
                            .font_size(11.5)
                            .line_height(17.0)
                            .foreground(hex_blue(dark))
                            .padding(Thickness::xy(2.0, 0.0))
                            .grid_column(0)
                            .into(),
                    );
                    children.push(
                        hex_row_bytes_panel(
                            &read_row_data,
                            row_start,
                            cell_width,
                            diff_mask,
                            ink,
                            read_diff,
                            selection,
                            pending_nibble,
                            dark,
                            sender.clone(),
                            BufferView::Read,
                        )
                        .grid_column(1)
                        .into(),
                    );
                    children.push(
                        TextBlock::new()
                            .text(hex_ascii_line(&read_row_data, row_start))
                            .font_family(HEX_FONT)
                            .font_size(12.0)
                            .line_height(17.0)
                            .foreground(hex_blue(dark))
                            .padding(Thickness::xy(4.0, 0.0))
                            .grid_column(2)
                            .into(),
                    );
                    children.push(
                        TextBlock::new()
                            .text(address)
                            .font_family(HEX_FONT)
                            .font_size(11.5)
                            .line_height(17.0)
                            .foreground(hex_blue(dark))
                            .padding(Thickness::xy(2.0, 0.0))
                            .grid_column(4)
                            .into(),
                    );
                    children.push(
                        hex_row_bytes_panel(
                            &write_row_data,
                            row_start,
                            cell_width,
                            diff_mask,
                            ink,
                            write_diff,
                            selection,
                            pending_nibble,
                            dark,
                            sender.clone(),
                            BufferView::Write,
                        )
                        .grid_column(5)
                        .into(),
                    );
                    children.push(
                        TextBlock::new()
                            .text(hex_ascii_line(&write_row_data, row_start))
                            .font_family(HEX_FONT)
                            .font_size(12.0)
                            .line_height(17.0)
                            .foreground(hex_blue(dark))
                            .padding(Thickness::xy(4.0, 0.0))
                            .grid_column(6)
                            .into(),
                    );
                } else {
                    children.push(
                        TextBlock::new()
                            .text(address)
                            .font_family(HEX_FONT)
                            .font_size(11.5)
                            .line_height(17.0)
                            .foreground(hex_blue(dark))
                            .padding(Thickness::xy(2.0, 0.0))
                            .grid_column(0)
                            .into(),
                    );
                    children.push(
                        hex_row_bytes_panel(
                            &read_row_data,
                            row_start,
                            cell_width,
                            diff_mask,
                            ink,
                            read_diff,
                            selection,
                            pending_nibble,
                            dark,
                            sender.clone(),
                            BufferView::Read,
                        )
                        .grid_column(1)
                        .into(),
                    );
                    children.push(
                        hex_row_bytes_panel(
                            &write_row_data,
                            row_start,
                            cell_width,
                            diff_mask,
                            ink,
                            write_diff,
                            selection,
                            pending_nibble,
                            dark,
                            sender.clone(),
                            BufferView::Write,
                        )
                        .grid_column(3)
                        .into(),
                    );
                }
                let row_grid = Grid::new()
                    .columns(columns)
                    .height(HEX_ROW_HEIGHT)
                    .children({
                        children.push(
                            hex_dual_separator(dark)
                                .grid_column(if show_ascii { 3 } else { 2 })
                                .into(),
                        );
                        children
                    });
                Border::new()
                    .height(HEX_ROW_HEIGHT)
                    .horizontal_alignment(HorizontalAlignment::Stretch)
                    .background(if is_selected {
                        hex_row_selected_bg(dark)
                    } else {
                        hex_bg(dark)
                    })
                    .content(row_grid)
            },
        );
        let repeater = ItemsRepeater::new()
            .virtual_source(source)
            .vertical_alignment(VerticalAlignment::Top)
            .margin(Thickness::new(
                0.0,
                start_row as f64 * HEX_ROW_HEIGHT,
                0.0,
                0.0,
            ));
        let scroll = ScrollView::new()
            .element_ref(&self.hex_scroll)
            .content_orientation(ScrollingContentOrientation::Vertical)
            .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Hidden)
            .content(
                Grid::new()
                    .height(total_rows as f64 * HEX_ROW_HEIGHT)
                    .margin(scroll_content_margin())
                    .children((repeater,)),
            );
        let key = format!(
            "hex-dual-{}-{data_rev:X}",
            if show_ascii { "wide" } else { "compact" }
        );
        let body: View = Grid::new().keyed_children([keyed(key, scroll)]).into();
        self.hex_focus_wrapper(context, body)
    }

    fn view_security_hex(
        &self,
        context: &mut ViewContext<Self>,
        header: Grid,
        tabs: Border,
        register: SecurityRegisterSpec,
        index: usize,
        dark: bool,
    ) -> Border {
        if let Some(tab_data) = self.security_data.get(index).and_then(|slot| slot.as_ref()) {
            let data = Arc::clone(&tab_data.data);
            let total_rows = data.len().div_ceil(HEX_ROW_BYTES);
            let start_row = self.hex_window_start_row.min(total_rows.saturating_sub(1));
            self.set_hex_scroll_bounds(start_row, total_rows);
            let visible_rows = total_rows.saturating_sub(start_row).min(HEX_WINDOW_ROWS);
            let data_crc = crc32(data.as_slice());
            let modified_label = if tab_data.modified {
                " · 已修改（未写入）"
            } else {
                ""
            };
            let info_line = format!(
                "安全寄存器 {} · 地址 0x{:04X} · {} B · CRC32=0x{:08X} · 耗时 {} ms{} · 窗口行 0x{:X}..0x{:X} / 0x{:X}",
                register.number,
                register.address,
                register.size,
                data_crc,
                tab_data.elapsed_ms,
                modified_label,
                start_row,
                start_row + visible_rows,
                total_rows,
            );
            let info = hex_info_bar(
                TextBlock::new()
                    .text(i18n::string(&info_line))
                    .font_size(10.5)
                    .foreground(muted_color(dark))
                    .text_trimming(TextTrimming::CharacterEllipsis)
                    .is_text_selection_enabled(false),
                dark,
            );
            let body: View = if total_rows == 0 {
                hex_placeholder("安全寄存器为空", dark).grid_row(2).into()
            } else {
                let data_rev = tab_data
                    .revision
                    .wrapping_mul(31)
                    .wrapping_add(tab_data.elapsed_ms)
                    .wrapping_add(0xA500)
                    .wrapping_add((index as u64).wrapping_mul(0x101));
                self.hex_body_view(context, data, data_rev, start_row, total_rows)
                    .grid_row(2)
                    .into()
            };
            return hex_frame(header, info, body, dark, tabs);
        }
        self.set_hex_scroll_bounds(0, 0);
        let info_line = format!(
            "安全寄存器 {} · 地址 0x{:04X} · {} B · 尚未读取",
            register.number, register.address, register.size
        );
        let info = hex_info_bar(
            TextBlock::new()
                .text(i18n::string(&info_line))
                .font_size(10.5)
                .foreground(muted_color(dark))
                .text_trimming(TextTrimming::CharacterEllipsis)
                .is_text_selection_enabled(false),
            dark,
        );
        let message = if self.security_loading == Some(index) {
            format!("正在读取安全寄存器 {}…", register.number)
        } else if !self.connected {
            "尚未连接编程器：连接后点击上方“读取”".to_string()
        } else {
            format!("尚未读取安全寄存器 {}：点击上方“读取”", register.number)
        };
        let body: View = hex_placeholder(message, dark).grid_row(2).into();
        hex_frame(header, info, body, dark, tabs)
    }

    fn view_hex_panel(&self, context: &mut ViewContext<Self>) -> Border {
        self.set_hex_scroll_bounds(0, 0);
        let dark = self.dark;
        let idle = !self.busy;
        let dual_buffers = self.dual_buffer_layout();
        let show_ascii = self.dual_buffer_ascii();
        let header = if dual_buffers {
            hex_dual_grid_header(dark, show_ascii)
        } else {
            hex_grid_header(dark)
        };

        let mut tab_buttons: Vec<View> = Vec::new();
        tab_buttons.push(
            Self::hex_tab_button(
                "主存储区".to_string(),
                self.hex_tab == HexTab::Main,
                "主存储区".to_string(),
                context.message(Message::SelectHexTab(HexTab::Main)),
            )
            .into(),
        );
        if self.has_spare_view() {
            tab_buttons.push(
                Self::hex_tab_button(
                    "spare 区".to_string(),
                    self.hex_tab == HexTab::Spare,
                    "spare 区".to_string(),
                    context.message(Message::SelectHexTab(HexTab::Spare)),
                )
                .into(),
            );
        }
        if let Some(chip) = &self.selected_chip {
            for (index, register) in chip.security_registers.iter().enumerate() {
                tab_buttons.push(
                    Self::hex_tab_button(
                        format!("安全寄存器 {}", register.number),
                        self.hex_tab == HexTab::Security(index),
                        format!("安全寄存器 {}", register.number),
                        context.message(Message::SelectHexTab(HexTab::Security(index))),
                    )
                    .into(),
                );
            }
        }
        let mut tab_row_children: Vec<View> = vec![
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(3.0)
                .children(tab_buttons)
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(0)
                .into(),
        ];
        if let HexTab::Security(index) = self.hex_tab
            && index < self.security_register_count()
        {
            let loaded = self
                .security_data
                .get(index)
                .and_then(|slot| slot.as_ref())
                .is_some();
            let erase_supported = self
                .selected_chip
                .as_ref()
                .is_some_and(|chip| chip.security_erase_supported);
            let mut actions: Vec<View> = Vec::new();
            actions.push(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .automation_name("读取安全寄存器")
                    .content(
                        TextBlock::new()
                            .text(i18n::tr(if loaded { "刷新" } else { "读取" }))
                            .font_size(11.5),
                    )
                    .height(26.0)
                    .padding(Thickness::xy(8.0, 2.0))
                    .is_enabled(self.connected && idle)
                    .on_click(context.message(Message::RefreshSecurity))
                    .vertical_alignment(VerticalAlignment::Center)
                    .into(),
            );
            actions.push(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .automation_name("写入安全寄存器")
                    .content(TextBlock::new().text(i18n::tr("写入")).font_size(11.5))
                    .height(26.0)
                    .padding(Thickness::xy(8.0, 2.0))
                    .is_enabled(self.connected && idle && loaded)
                    .on_click(context.message(Message::WriteSecurityRegister))
                    .vertical_alignment(VerticalAlignment::Center)
                    .into(),
            );
            actions.push(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .automation_name("擦除安全寄存器")
                    .content(TextBlock::new().text(i18n::tr("擦除")).font_size(11.5))
                    .height(26.0)
                    .padding(Thickness::xy(8.0, 2.0))
                    .is_enabled(self.connected && idle && loaded && erase_supported)
                    .on_click(context.message(Message::EraseSecurityRegister))
                    .vertical_alignment(VerticalAlignment::Center)
                    .into(),
            );
            tab_row_children.push(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(3.0)
                    .children(actions)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1)
                    .into(),
            );
        } else {
            tab_row_children.push(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .resource_overrides(
                        ResourceOverrides::new().set("ButtonBackground", Color::transparent()),
                    )
                    .automation_name("从读出缓冲复制")
                    .content(TextBlock::new().text(i18n::tr("读出 → 写入")).font_size(11.5))
                    .height(28.0)
                    .padding(Thickness::xy(10.0, 2.0))
                    .is_enabled(self.buffer.is_some() && idle)
                    .on_click(context.message(Message::CopyReadToWrite))
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1)
                    .into(),
            );
        }
        let tabs = Border::new()
            .padding(Thickness::xy(6.0, 3.0))
            .background(hex_tab_bar_bg(dark))
            .content(
                Grid::new()
                    .columns([GridLength::STAR, GridLength::Auto])
                    .children(tab_row_children),
            );

        if let HexTab::Security(index) = self.hex_tab
            && let Some(register) = self
                .selected_chip
                .as_ref()
                .and_then(|chip| chip.security_registers.get(index))
                .cloned()
        {
            return self.view_security_hex(context, header, tabs, register, index, dark);
        }

        let snapshot = match &self.buffer {
            Some(snapshot) => snapshot,
            None => {
                let info = hex_info_bar(
                    TextBlock::new()
                        .text(i18n::tr(
                            "尚无缓冲区：连接并选择芯片后点击“读出”，或加载文件到写入缓冲。",
                        ))
                        .font_size(10.5)
                        .foreground(muted_color(dark))
                        .text_trimming(TextTrimming::CharacterEllipsis)
                        .is_text_selection_enabled(false),
                    dark,
                );
                let body: View = hex_placeholder("缓冲区为空", dark).grid_row(2).into();
                return hex_frame(header, info, body, dark, tabs);
            }
        };
        if dual_buffers {
            let spare_view = matches!(self.hex_tab, HexTab::Spare)
                && (!snapshot.read.spare.is_empty() || !snapshot.write.spare.is_empty());
            let (read_data, write_data, view_label, read_crc, write_crc) = if spare_view {
                (
                    Arc::clone(&snapshot.read.spare),
                    Arc::clone(&snapshot.write.spare),
                    "spare / OOB",
                    snapshot.read.spare_crc32,
                    snapshot.write.spare_crc32,
                )
            } else {
                (
                    Arc::clone(&snapshot.read.data),
                    Arc::clone(&snapshot.write.data),
                    "main",
                    snapshot.read.crc32,
                    snapshot.write.crc32,
                )
            };
            let total_rows = read_data
                .len()
                .max(write_data.len())
                .div_ceil(HEX_ROW_BYTES);
            let start_row = self.hex_window_start_row.min(total_rows.saturating_sub(1));
            self.set_hex_scroll_bounds(start_row, total_rows);
            let visible_rows = total_rows.saturating_sub(start_row).min(HEX_WINDOW_ROWS);
            let info_line = format!(
                "双列同步 · 左=读出缓冲(只读) / 右=写入缓冲(可编辑) · {} · {} · 读 CRC32=0x{:08X} · 写 CRC32=0x{:08X} · 主区差异 {} B/{} 段(橙读/绿写) · 行 0x{:X}..0x{:X}/0x{:X}",
                fmt_size(snapshot.chip_size),
                view_label,
                read_crc,
                write_crc,
                snapshot.diff_bytes,
                snapshot.diff_ranges.len(),
                start_row,
                start_row + visible_rows,
                total_rows,
            );
            let info = hex_info_bar(
                TextBlock::new()
                    .text(i18n::string(&info_line))
                    .font_size(10.5)
                    .foreground(muted_color(dark))
                    .text_trimming(TextTrimming::CharacterEllipsis)
                    .is_text_selection_enabled(false),
                dark,
            );
            let body: View = if total_rows == 0 {
                hex_placeholder("缓冲区为空", dark).grid_row(2).into()
            } else {
                let data_rev = snapshot
                    .revision
                    .wrapping_mul(31)
                    .wrapping_add(if spare_view { 0x9E37 } else { 0 });
                self.hex_body_view_dual(
                    context, read_data, write_data, data_rev, start_row, total_rows,
                )
                .grid_row(2)
                .into()
            };
            return hex_frame(header, info, body, dark, tabs);
        }

        let side = match self.buffer_view {
            BufferView::Read => &snapshot.read,
            BufferView::Write => &snapshot.write,
        };

        let spare_view = matches!(self.hex_tab, HexTab::Spare) && !side.spare.is_empty();
        let (data, view_label, view_crc) = if spare_view {
            (Arc::clone(&side.spare), "spare / OOB", side.spare_crc32)
        } else {
            (Arc::clone(&side.data), "main", side.crc32)
        };
        let total_rows = data.len().div_ceil(HEX_ROW_BYTES);
        let start_row = self.hex_window_start_row.min(total_rows.saturating_sub(1));
        self.set_hex_scroll_bounds(start_row, total_rows);
        let visible_rows = total_rows.saturating_sub(start_row).min(HEX_WINDOW_ROWS);
        let info_line = format!(
            "{} · {} · {} · {} · CRC32=0x{:08X} · 段 {} · 差异 {} B/{} 段 · spare {} B · 行 0x{:X}..0x{:X}/0x{:X}",
            side.source,
            fmt_size(snapshot.chip_size),
            self.active_buffer_label(),
            view_label,
            view_crc,
            side.segments.len(),
            snapshot.diff_bytes,
            snapshot.diff_ranges.len(),
            snapshot.spare_size,
            start_row,
            start_row + visible_rows,
            total_rows,
        );
        let info = hex_info_bar(
            TextBlock::new()
                .text(i18n::string(&info_line))
                .font_size(10.5)
                .foreground(muted_color(dark))
                .text_trimming(TextTrimming::CharacterEllipsis)
                .is_text_selection_enabled(false),
            dark,
        );

        let body: View = if total_rows == 0 {
            hex_placeholder("缓冲区为空", dark).grid_row(2).into()
        } else {
            let data_rev = snapshot
                .revision
                .wrapping_mul(31)
                .wrapping_add(if spare_view { 0x9E37 } else { 0 });
            self.hex_body_view(context, data, data_rev, start_row, total_rows)
                .grid_row(2)
                .into()
        };

        hex_frame(header, info, body, dark, tabs)
    }
}

fn ensure_chip_in_list(chips: &mut Vec<ChipRow>, selected: &ChipRow) -> usize {
    if let Some(index) = chips.iter().position(|row| row.id == selected.id) {
        chips[index] = selected.clone();
        index
    } else {
        chips.insert(0, selected.clone());
        0
    }
}

fn hex_placeholder(text: impl Into<String>, dark: bool) -> Border {
    let text = i18n::string(&text.into());
    Border::new().padding(Thickness::uniform(12.0)).content(
        TextBlock::new()
            .text(text)
            .font_size(12.0)
            .foreground(muted_color(dark)),
    )
}

fn push_hex_byte_text(text: &mut String, byte: Option<u8>) {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    match byte {
        Some(byte) => {
            text.push(DIGITS[(byte >> 4) as usize] as char);
            text.push(DIGITS[(byte & 0x0F) as usize] as char);
        }
        None => text.push_str("  "),
    }
}

#[cfg(test)]
fn hex_bytes_line(data: &[u8], row_start: usize) -> String {
    let mut text = String::with_capacity(HEX_ROW_BYTES * 3);
    for column in 0..HEX_ROW_BYTES {
        if column > 0 {
            text.push(' ');
        }
        push_hex_byte_text(&mut text, data.get(row_start + column).copied());
    }
    text
}

fn hex_ascii_line(data: &[u8], row_start: usize) -> String {
    let mut ascii = String::with_capacity(HEX_ROW_BYTES);
    for column in 0..HEX_ROW_BYTES {
        match data.get(row_start + column) {
            Some(byte) if (0x20..=0x7E).contains(byte) => ascii.push(*byte as char),
            Some(_) => ascii.push('.'),
            None => ascii.push(' '),
        }
    }
    ascii
}

/// Column-offset header built from per-byte cells sized exactly like the data
/// row cells (`cell_width`), so every offset label sits precisely above its
/// byte column instead of drifting with font advance widths.
fn hex_byte_header_cells(dark: bool, cell_width: f64) -> Grid {
    let mut cells: Vec<View> = Vec::with_capacity(HEX_ROW_BYTES);
    for column in 0..HEX_ROW_BYTES {
        let mut text = String::with_capacity(2);
        push_hex_byte_text(&mut text, Some(column as u8));
        cells.push(
            TextBlock::new()
                .text(text)
                .font_family(HEX_FONT)
                .font_size(12.0)
                .font_weight(FontWeight::SEMI_BOLD)
                .line_height(17.0)
                .foreground(hex_blue(dark))
                .width(cell_width)
                .text_wrapping(TextWrapping::NoWrap)
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(column as i32)
                .into(),
        );
    }
    Grid::new()
        .columns(vec![GridLength::Pixel(cell_width); HEX_ROW_BYTES])
        .width(cell_width * HEX_ROW_BYTES as f64)
        .margin(Thickness::new(4.0, 0.0, 0.0, 0.0))
        .children(cells)
}

fn hex_pointer_offset(row_start: usize, info: &PointerEventInfo, cell_width: f64) -> usize {
    const BYTES_PAD_LEFT: f64 = 4.0;
    let column = (((info.x - BYTES_PAD_LEFT) / cell_width).floor() as isize)
        .clamp(0, HEX_ROW_BYTES as isize - 1) as usize;
    let base_row = (row_start / HEX_ROW_BYTES) as isize;
    let row_delta = (info.y / HEX_ROW_HEIGHT).floor() as isize;
    let row = (base_row + row_delta).max(0) as usize;
    row * HEX_ROW_BYTES + column
}

fn left_button_down() -> bool {
    // SAFETY: GetAsyncKeyState has no pointer preconditions.
    (unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON)) } as u16 & 0x8000) != 0
}

/// Sets the top-level window's large/small icons from the embedded icon
/// resource so the taskbar, Alt+Tab and window switcher show the app logo.
fn apply_window_icon(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let hwnd = hwnd as HWND;
    // SAFETY: hwnd is the live top-level window; the module resource ID is
    // compiled into this executable, and LR_SHARED lets Windows manage the
    // returned HICON handles.
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        if module.is_null() {
            return;
        }
        let name: *const u16 = std::ptr::without_provenance(APP_ICON_RESOURCE_ID as usize);
        let big = LoadImageW(
            module,
            name,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXICON),
            GetSystemMetrics(SM_CYICON),
            LR_DEFAULTCOLOR | LR_SHARED,
        );
        if !big.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, big as isize);
        }
        let small = LoadImageW(
            module,
            name,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR | LR_SHARED,
        );
        if !small.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small as isize);
        }
    }
}

/// Returns the cursor in root-content DIPs for the given top-level window.
fn cursor_window_dip(hwnd: isize) -> Option<(f64, f64)> {
    if hwnd == 0 {
        return None;
    }
    let hwnd = hwnd as HWND;
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: both calls initialize/produce valid coordinates for the window.
    if unsafe { GetCursorPos(&mut point) } == 0 || unsafe { ScreenToClient(hwnd, &mut point) } == 0
    {
        return None;
    }
    // SAFETY: hwnd is the live top-level window captured at startup.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let scale = if dpi == 0 { 1.0 } else { f64::from(dpi) / 96.0 };
    Some((f64::from(point.x) / scale, f64::from(point.y) / scale))
}

/// Maps a window-space pointer position to an absolute byte offset using the
/// row bytes panel origin captured at press time.
fn hex_window_drag_offset(
    row_start: usize,
    cell_width: f64,
    origin_window_x: f64,
    origin_window_y: f64,
    window_x: f64,
    window_y: f64,
) -> usize {
    const BYTES_PAD_LEFT: f64 = 4.0;
    let column = (((window_x - origin_window_x - BYTES_PAD_LEFT) / cell_width).floor() as isize)
        .clamp(0, HEX_ROW_BYTES as isize - 1) as usize;
    let base_row = (row_start / HEX_ROW_BYTES) as isize;
    let row_delta = ((window_y - origin_window_y) / HEX_ROW_HEIGHT).floor() as isize;
    let row = (base_row + row_delta).max(0) as usize;
    row * HEX_ROW_BYTES + column
}

#[allow(clippy::too_many_arguments)]
fn hex_row_bytes_panel(
    data: &[u8],
    row_start: usize,
    cell_width: f64,
    diff_mask: u16,
    normal_color: Color,
    diff_color: Color,
    selection: Option<HexSelection>,
    pending_nibble: Option<(usize, u8)>,
    dark: bool,
    sender: LocalSender<Message>,
    view: BufferView,
) -> Border {
    let selection_bg = hex_selection_bg(dark);
    let cursor_bg = hex_cursor_bg(dark);
    let mut cells: Vec<View> = Vec::with_capacity(HEX_ROW_BYTES);
    for column in 0..HEX_ROW_BYTES {
        let offset = row_start + column;
        let raw = data.get(offset).copied();
        let display = match pending_nibble {
            Some((pending_offset, high)) if pending_offset == offset => {
                Some((high << 4) | (raw.unwrap_or(0) & 0x0F))
            }
            _ => raw,
        };
        let is_diff = diff_mask & (1u16 << column) != 0;
        let color = if is_diff { diff_color } else { normal_color };
        let selected = selection.is_some_and(|selection| selection.contains(offset));
        let cursor = selection.is_some_and(|selection| selection.focus == offset);
        let mut cell = Border::new()
            .width(cell_width)
            .height(17.0)
            .vertical_alignment(VerticalAlignment::Center);
        if cursor {
            cell = cell.background(cursor_bg);
        } else if selected {
            cell = cell.background(selection_bg);
        }
        let mut text = String::with_capacity(2);
        push_hex_byte_text(&mut text, display);
        cells.push(
            cell.content(
                TextBlock::new()
                    .text(text)
                    .font_family(HEX_FONT)
                    .font_size(12.0)
                    .line_height(17.0)
                    .foreground(color)
                    .text_wrapping(TextWrapping::NoWrap),
            )
            .into(),
        );
    }
    let bytes_width = cell_width * HEX_ROW_BYTES as f64;
    let down_sender = sender;
    let on_pressed = Callback::new(move |info: PointerEventInfo| {
        let offset = hex_pointer_offset(row_start, &info, cell_width);
        if info.is_right_button_pressed {
            let _ = down_sender.send(Message::HexRightClick { offset, view });
        } else if info.is_left_button_pressed {
            let _ = down_sender.send(Message::HexSelectByte {
                offset,
                extend: info.modifiers.contains(InputModifiers::SHIFT),
                view,
                origin_window_x: info.window_x - info.x,
                origin_window_y: info.window_y - info.y,
                press_window_x: info.window_x,
                press_window_y: info.window_y,
                row_start,
                cell_width,
            });
        }
    });
    Border::new()
        .width(bytes_width)
        .height(HEX_ROW_HEIGHT)
        .on_pointer_pressed(on_pressed)
        .content(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(0.0)
                .margin(Thickness::new(4.0, 0.0, 0.0, 0.0))
                .children(cells),
        )
}

fn hex_header_label(text: &str, dark: bool) -> TextBlock {
    TextBlock::new()
        .text(i18n::tr(text))
        .font_size(11.0)
        .font_weight(FontWeight::SEMI_BOLD)
        .foreground(hex_blue(dark))
        .vertical_alignment(VerticalAlignment::Center)
}

/// Vertical divider between the dual-buffer read and write panes.
fn hex_dual_separator(dark: bool) -> Border {
    Border::new()
        .width(1.0)
        .background(if dark {
            Color::rgb(70, 73, 80)
        } else {
            Color::rgb(205, 208, 214)
        })
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Stretch)
}

fn hex_grid_header(dark: bool) -> Grid {
    Grid::new()
        .columns([
            GridLength::Pixel(HEX_ADDR_WIDTH),
            GridLength::Pixel(HEX_CELL_WIDTH * HEX_ROW_BYTES as f64),
            GridLength::STAR,
        ])
        .height(24.0)
        .margin(scroll_content_margin())
        .background(hex_header_bg(dark))
        .children((
            hex_header_label("地址", dark)
                .padding(Thickness::xy(6.0, 0.0))
                .grid_column(0),
            hex_byte_header_cells(dark, HEX_CELL_WIDTH).grid_column(1),
            hex_header_label("ASCII", dark)
                .padding(Thickness::xy(5.0, 0.0))
                .grid_column(2),
        ))
}

fn hex_dual_grid_header(dark: bool, show_ascii: bool) -> Grid {
    let cell_width = if show_ascii {
        HEX_CELL_WIDTH
    } else {
        HEX_COMPACT_CELL_WIDTH
    };
    let bytes_width = cell_width * HEX_ROW_BYTES as f64;
    let columns = if show_ascii {
        vec![
            GridLength::Pixel(HEX_ADDR_WIDTH),
            GridLength::Pixel(bytes_width),
            GridLength::Pixel(HEX_ASCII_WIDTH),
            GridLength::STAR,
            GridLength::Pixel(HEX_ADDR_WIDTH),
            GridLength::Pixel(bytes_width),
            GridLength::Pixel(HEX_ASCII_WIDTH),
        ]
    } else {
        vec![
            GridLength::Pixel(HEX_COMPACT_ADDR_WIDTH),
            GridLength::Pixel(bytes_width),
            GridLength::STAR,
            GridLength::Pixel(bytes_width),
        ]
    };
    let (left_column, left_span, right_column, right_span) = if show_ascii {
        (0, 3, 4, 3)
    } else {
        (1, 1, 3, 1)
    };
    let mut children: Vec<View> = Vec::new();
    children.push(
        TextBlock::new()
            .text(i18n::tr(if show_ascii {
                "读出缓冲 · 只读（来自芯片）"
            } else {
                "读出缓冲 · 只读"
            }))
            .font_size(11.5)
            .font_weight(FontWeight::SEMI_BOLD)
            .foreground(diff_read_accent(dark))
            .padding(Thickness::xy(6.0, 2.0))
            .vertical_alignment(VerticalAlignment::Center)
            .grid_row(0)
            .grid_column(left_column)
            .grid_column_span(left_span)
            .into(),
    );
    children.push(
        TextBlock::new()
            .text(i18n::tr(if show_ascii {
                "写入缓冲 · 可编辑（待写入）"
            } else {
                "写入缓冲 · 可编辑"
            }))
            .font_size(11.5)
            .font_weight(FontWeight::SEMI_BOLD)
            .foreground(diff_write_accent(dark))
            .padding(Thickness::xy(6.0, 2.0))
            .vertical_alignment(VerticalAlignment::Center)
            .grid_row(0)
            .grid_column(right_column)
            .grid_column_span(right_span)
            .into(),
    );
    children.push(
        hex_header_label("地址", dark)
            .padding(Thickness::xy(6.0, 0.0))
            .grid_row(1)
            .grid_column(0)
            .into(),
    );
    children.push(
        hex_byte_header_cells(dark, cell_width)
            .grid_row(1)
            .grid_column(1)
            .into(),
    );
    if show_ascii {
        children.push(
            hex_header_label("ASCII", dark)
                .padding(Thickness::xy(4.0, 0.0))
                .grid_row(1)
                .grid_column(2)
                .into(),
        );
        children.push(
            hex_header_label("地址", dark)
                .padding(Thickness::xy(6.0, 0.0))
                .grid_row(1)
                .grid_column(4)
                .into(),
        );
    }
    children.push(
        hex_byte_header_cells(dark, cell_width)
            .grid_row(1)
            .grid_column(if show_ascii { 5 } else { 3 })
            .into(),
    );
    children.push(hex_dual_separator(dark).grid_row_span(2).grid_column(if show_ascii { 3 } else { 2 }).into());
    if show_ascii {
        children.push(
            hex_header_label("ASCII", dark)
                .padding(Thickness::xy(4.0, 0.0))
                .grid_row(1)
                .grid_column(6)
                .into(),
        );
    }
    Grid::new()
        .columns(columns)
        .rows([GridLength::Pixel(22.0), GridLength::Pixel(24.0)])
        .margin(scroll_content_margin())
        .background(hex_header_bg(dark))
        .children(children)
}

fn scroll_content_margin() -> Thickness {
    Thickness::new(0.0, 0.0, SCROLLBAR_GUTTER, 0.0)
}

fn progress_phase_label(phase: &str) -> String {
    match phase {
        "detecting" => "检测中",
        "reading" => "读取中",
        "reading backup" => "读取备份中",
        "erasing" => "擦除中",
        "programming" => "写入中",
        "verifying" => "校验中",
        "checking blank" => "查空中",
        "waiting for chip" => "等待芯片",
        "reading SFDP" => "读取 SFDP",
        "reading ONFI" => "读取 ONFI",
        "copying" => "复制中",
        "writing firmware" => "写入固件中",
        "verifying firmware" => "校验固件中",
        "waiting for programmer" => "等待设备",
        other => other,
    }
    .to_string()
}

fn format_progress_duration(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        format!("{} 分 {:.1} s", ms / 60_000, (ms % 60_000) as f64 / 1000.0)
    }
}

fn format_rate_bytes_per_sec(rate: Option<f64>) -> String {
    let Some(rate) = rate.filter(|rate| rate.is_finite() && *rate > 0.0) else {
        return "--".to_string();
    };
    const UNITS: [(&str, f64); 4] = [
        ("GiB/s", 1024.0 * 1024.0 * 1024.0),
        ("MiB/s", 1024.0 * 1024.0),
        ("KiB/s", 1024.0),
        ("B/s", 1.0),
    ];
    for (unit, scale) in UNITS {
        if rate >= scale || unit == "B/s" {
            let value = rate / scale;
            return if value >= 100.0 {
                format!("{value:.0} {unit}")
            } else if value >= 10.0 {
                format!("{value:.1} {unit}")
            } else {
                format!("{value:.2} {unit}")
            };
        }
    }
    "--".to_string()
}

fn format_progress_metrics(
    progress: f64,
    elapsed_ms: u64,
    eta_ms: Option<u64>,
    rate_bytes_per_sec: Option<f64>,
) -> String {
    let pct = progress.clamp(0.0, 100.0).round();
    let eta = eta_ms
        .map(format_progress_duration)
        .unwrap_or_else(|| "--".to_string());
    format!(
        "{pct:.0}% · 已用时间 {} · 预计时间 {} · 瞬时速率 {}",
        format_progress_duration(elapsed_ms),
        eta,
        format_rate_bytes_per_sec(rate_bytes_per_sec)
    )
}

fn section_title(text: &str) -> TextBlock {
    TextBlock::new()
        .text(i18n::tr(text))
        .font_size(14.0)
        .font_weight(FontWeight::SEMI_BOLD)
}

fn group_label(text: &str, dark: bool) -> TextBlock {
    TextBlock::new()
        .text(i18n::tr(text))
        .font_size(11.0)
        .foreground(muted_color(dark))
}

fn small_text(text: impl AsRef<str>) -> TextBlock {
    TextBlock::new()
        .text(i18n::string(text.as_ref()))
        .font_size(11.0)
        .line_height(15.0)
        .text_wrapping(TextWrapping::Wrap)
        .is_text_selection_enabled(true)
}

fn card(content: impl Into<View>) -> Border {
    Border::new()
        .background(ThemeBrush::CardBackground)
        .border_brush(ThemeBrush::CardStroke)
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(6.0)
        .padding(Thickness::uniform(7.0))
        .content(content)
}

/// Estimated display width of the widest item at `font_size` (CJK glyphs are
/// near-square, Latin/digits a bit over half the em).
fn fit_text_width(items: &[String], font_size: f64) -> f64 {
    let wide = font_size * 1.05;
    let narrow = font_size * 0.585;
    items
        .iter()
        .map(|item| {
            item.chars()
                .map(|ch| if (ch as u32) >= 0x2E80 { wide } else { narrow })
                .sum::<f64>()
        })
        .fold(0.0_f64, f64::max)
}

/// Width for a unified dropdown button: widest candidate plus label/chevron
/// chrome, so switching candidates never resizes the button.
fn dropdown_fit_width(items: &[String], font_size: f64) -> f64 {
    (fit_text_width(items, font_size) + 38.0).max(80.0)
}

/// Unified top-bar dropdown: a compact 25-DIP button, exactly the same height
/// as every other top-bar control (so rows align strictly), opening a native
/// menu flyout with the candidate items. Native flyouts provide light-dismiss,
/// keyboard navigation and auto-close on pick. This replaces stock ComboBoxes,
/// whose template chrome ignores explicit Height/MaxHeight and breaks row
/// alignment.
fn dropdown_button(
    context: &mut ViewContext<OmniProgApp>,
    automation: &str,
    items: &[String],
    selected: Option<usize>,
    enabled: bool,
    tooltip: Option<&str>,
    on_pick: impl Fn(usize) -> Message + 'static,
) -> View {
    let label = selected
        .and_then(|index| items.get(index))
        .cloned()
        .unwrap_or_default();
    let menu = Menu::new(
        items
            .iter()
            .enumerate()
            .map(|(index, item)| MenuItem::item(index.to_string(), item.as_str())),
        context.callback(move |key: Key| {
            let index = key
                .as_str()
                .and_then(|key| key.parse::<usize>().ok())
                .unwrap_or(usize::MAX);
            on_pick(index)
        }),
    );
    let button = Button::new()
        .automation_name(automation)
        .height(25.0)
        .min_height(25.0)
        .width(dropdown_fit_width(items, TOP_BAR_FONT_SIZE))
        .padding(Thickness::xy(10.0, 2.0))
        .content(
            Grid::new()
                .columns([GridLength::STAR, GridLength::Pixel(14.0)])
                .children((
                    TextBlock::new()
                        .text(label)
                        .font_size(TOP_BAR_FONT_SIZE)
                        .text_trimming(TextTrimming::CharacterEllipsis)
                        .vertical_alignment(VerticalAlignment::Center),
                    FontIcon::new()
                        .glyph("\u{E70D}")
                        .font_size(10.0)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(1),
                )),
        )
        .is_enabled(enabled);
    match tooltip {
        Some(tooltip) => button.tooltip(tooltip).menu(menu),
        None => View::from(button).menu(menu),
    }
}

fn top_bar_label(text: &str) -> TextBlock {
    TextBlock::new()
        .text(i18n::tr(text))
        .font_size(TOP_BAR_FONT_SIZE)
        .vertical_alignment(VerticalAlignment::Center)
}

fn compact_label(text: &str) -> TextBlock {
    TextBlock::new()
        .text(i18n::tr(text))
        .font_size(12.5)
        .vertical_alignment(VerticalAlignment::Center)
}

fn bar_card(content: impl Into<View>) -> Border {
    Border::new()
        .background(ThemeBrush::CardBackground)
        .border_brush(ThemeBrush::CardStroke)
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(6.0)
        .padding(Thickness::xy(6.0, 4.0))
        .content(content)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ButtonTone {
    Green,
    Red,
    Yellow,
}

#[derive(Clone, Copy)]
struct TonePalette {
    background: Color,
    hover: Color,
    pressed: Color,
    disabled_background: Color,
    foreground: Color,
    disabled_foreground: Color,
    border: Color,
    border_hover: Color,
    border_pressed: Color,
    border_disabled: Color,
}

impl ButtonTone {
    fn palette(self, dark: bool) -> TonePalette {
        match (self, dark) {
            (Self::Green, true) => TonePalette {
                background: Color::rgb(24, 132, 56),
                hover: Color::rgb(32, 150, 66),
                pressed: Color::rgb(16, 110, 44),
                disabled_background: Color::rgb(30, 84, 40),
                foreground: Color::rgb(255, 255, 255),
                disabled_foreground: Color::rgb(150, 200, 158),
                border: Color::rgb(18, 108, 45),
                border_hover: Color::rgb(40, 164, 78),
                border_pressed: Color::rgb(12, 90, 34),
                border_disabled: Color::rgb(40, 100, 50),
            },
            (Self::Green, false) => TonePalette {
                background: Color::rgb(16, 124, 16),
                hover: Color::rgb(24, 140, 24),
                pressed: Color::rgb(12, 104, 12),
                disabled_background: Color::rgb(150, 182, 150),
                foreground: Color::rgb(255, 255, 255),
                disabled_foreground: Color::rgb(245, 250, 245),
                border: Color::rgb(13, 102, 13),
                border_hover: Color::rgb(24, 140, 24),
                border_pressed: Color::rgb(10, 86, 10),
                border_disabled: Color::rgb(134, 166, 134),
            },
            (Self::Red, true) => TonePalette {
                background: Color::rgb(196, 43, 28),
                hover: Color::rgb(214, 58, 42),
                pressed: Color::rgb(164, 32, 20),
                disabled_background: Color::rgb(120, 34, 24),
                foreground: Color::rgb(255, 255, 255),
                disabled_foreground: Color::rgb(222, 166, 158),
                border: Color::rgb(160, 34, 22),
                border_hover: Color::rgb(226, 82, 66),
                border_pressed: Color::rgb(132, 24, 14),
                border_disabled: Color::rgb(140, 44, 32),
            },
            (Self::Red, false) => TonePalette {
                background: Color::rgb(196, 43, 28),
                hover: Color::rgb(214, 58, 42),
                pressed: Color::rgb(164, 32, 20),
                disabled_background: Color::rgb(214, 122, 112),
                foreground: Color::rgb(255, 255, 255),
                disabled_foreground: Color::rgb(255, 246, 244),
                border: Color::rgb(160, 34, 22),
                border_hover: Color::rgb(226, 82, 66),
                border_pressed: Color::rgb(132, 24, 14),
                border_disabled: Color::rgb(196, 106, 96),
            },
            (Self::Yellow, true) => TonePalette {
                background: Color::rgb(224, 152, 8),
                hover: Color::rgb(238, 168, 30),
                pressed: Color::rgb(196, 130, 4),
                disabled_background: Color::rgb(134, 92, 12),
                foreground: Color::rgb(60, 44, 0),
                disabled_foreground: Color::rgb(226, 198, 128),
                border: Color::rgb(190, 128, 6),
                border_hover: Color::rgb(238, 168, 30),
                border_pressed: Color::rgb(168, 110, 0),
                border_disabled: Color::rgb(150, 106, 16),
            },
            (Self::Yellow, false) => TonePalette {
                background: Color::rgb(255, 184, 0),
                hover: Color::rgb(255, 195, 38),
                pressed: Color::rgb(219, 152, 0),
                disabled_background: Color::rgb(226, 172, 52),
                foreground: Color::rgb(60, 44, 0),
                disabled_foreground: Color::rgb(90, 66, 4),
                border: Color::rgb(214, 152, 0),
                border_hover: Color::rgb(255, 195, 38),
                border_pressed: Color::rgb(184, 128, 0),
                border_disabled: Color::rgb(206, 152, 42),
            },
        }
    }

    fn text_color(self, dark: bool) -> Color {
        match (self, dark) {
            (Self::Green, true) => Color::rgb(108, 203, 95),
            (Self::Green, false) => Color::rgb(16, 124, 16),
            (Self::Red, true) => Color::rgb(255, 110, 110),
            (Self::Red, false) => Color::rgb(196, 43, 28),
            (Self::Yellow, true) => Color::rgb(255, 199, 82),
            (Self::Yellow, false) => Color::rgb(158, 104, 0),
        }
    }

    fn disabled_text_color(self, dark: bool) -> Color {
        match (self, dark) {
            (Self::Green, true) => Color::rgb(128, 170, 132),
            (Self::Green, false) => Color::rgb(100, 130, 100),
            (Self::Red, true) => Color::rgb(180, 118, 118),
            (Self::Red, false) => Color::rgb(165, 100, 94),
            (Self::Yellow, true) => Color::rgb(170, 144, 96),
            (Self::Yellow, false) => Color::rgb(160, 130, 82),
        }
    }

    fn resource_overrides(self, dark: bool) -> ResourceOverrides {
        let palette = self.palette(dark);
        ResourceOverrides::new()
            .set("ButtonBackground", palette.background)
            .set("ButtonBackgroundPointerOver", palette.hover)
            .set("ButtonBackgroundPressed", palette.pressed)
            .set("ButtonBackgroundDisabled", palette.disabled_background)
            .set("ButtonForeground", palette.foreground)
            .set("ButtonForegroundPointerOver", palette.foreground)
            .set("ButtonForegroundPressed", palette.foreground)
            .set("ButtonForegroundDisabled", palette.disabled_foreground)
            .set("ButtonBorderBrush", palette.border)
            .set("ButtonBorderBrushPointerOver", palette.border_hover)
            .set("ButtonBorderBrushPressed", palette.border_pressed)
            .set("ButtonBorderBrushDisabled", palette.border_disabled)
    }
}

/// Uniform ContentDialog button tones: the confirm (primary) button renders in
/// the green action tone and the cancel (close) button in the red danger tone,
/// matching the main action buttons. Dialogs set `DefaultButton::None` because
/// WinUI's default-button accent style otherwise overrides the close style.
fn dialog_button_overrides(dark: bool) -> ResourceOverrides {
    let green = ButtonTone::Green.palette(dark);
    let red = ButtonTone::Red.palette(dark);
    let mut overrides = ResourceOverrides::new();
    for (prefix, palette) in [
        ("ContentDialogPrimaryButton", green),
        ("ContentDialogCloseButton", red),
    ] {
        overrides = overrides
            .set(format!("{prefix}Background"), palette.background)
            .set(format!("{prefix}BackgroundPointerOver"), palette.hover)
            .set(format!("{prefix}BackgroundPressed"), palette.pressed)
            .set(
                format!("{prefix}BackgroundDisabled"),
                palette.disabled_background,
            )
            .set(format!("{prefix}Foreground"), palette.foreground)
            .set(format!("{prefix}ForegroundPointerOver"), palette.foreground)
            .set(format!("{prefix}ForegroundPressed"), palette.foreground)
            .set(
                format!("{prefix}ForegroundDisabled"),
                palette.disabled_foreground,
            )
            .set(format!("{prefix}BorderBrush"), palette.border)
            .set(format!("{prefix}BorderBrushPointerOver"), palette.border_hover)
            .set(format!("{prefix}BorderBrushPressed"), palette.border_pressed)
            .set(
                format!("{prefix}BorderBrushDisabled"),
                palette.border_disabled,
            );
    }
    overrides
}

fn action_button(
    label: &str,
    tone: ButtonTone,
    dark: bool,
    enabled: bool,
    callback: impl IntoUnitCallback,
) -> Button {
    let palette = tone.palette(dark);
    let background = if enabled {
        palette.background
    } else {
        palette.disabled_background
    };
    let foreground = if enabled {
        palette.foreground
    } else {
        palette.disabled_foreground
    };
    // Resource overrides keep the tone's solid fill across hover/pressed/disabled
    // visual states; a bare `background` would be replaced by default theme
    // resources in the disabled state, leaving only tinted text.
    Button::new()
        .automation_name(label)
        .resource_overrides(tone.resource_overrides(dark))
        .background(background)
        .content(
            TextBlock::new()
                .text(i18n::tr(label))
                .foreground(foreground),
        )
        .is_enabled(enabled)
        .on_click(callback)
}

fn compact_action_button(
    label: &str,
    tone: ButtonTone,
    dark: bool,
    enabled: bool,
    callback: impl IntoUnitCallback,
) -> Button {
    let palette = tone.palette(dark);
    let foreground = if enabled {
        palette.foreground
    } else {
        palette.disabled_foreground
    };
    Button::new()
        .automation_name(label)
        .resource_overrides(tone.resource_overrides(dark))
        .content(
            TextBlock::new()
                .text(i18n::tr(label))
                .font_size(11.5)
                .foreground(foreground),
        )
        .height(26.0)
        .min_height(0.0)
        .padding(Thickness::xy(8.0, 1.0))
        .is_enabled(enabled)
        .on_click(callback)
}

fn tool_button(
    symbol: Symbol,
    label: &str,
    enabled: bool,
    callback: impl IntoUnitCallback,
) -> Button {
    tool_button_base(symbol, label, enabled, callback, None, None)
}

fn colored_tool_button(
    symbol: Symbol,
    label: &str,
    tone: ButtonTone,
    dark: bool,
    enabled: bool,
    callback: impl IntoUnitCallback,
) -> Button {
    let palette = tone.palette(dark);
    let foreground = if enabled {
        palette.foreground
    } else {
        palette.disabled_foreground
    };
    tool_button_base(
        symbol,
        label,
        enabled,
        callback,
        Some(tone.resource_overrides(dark)),
        Some(foreground),
    )
}

/// Toolbar button with a tinted icon and label but no filled background.
fn tinted_tool_button(
    symbol: Symbol,
    label: &str,
    tone: ButtonTone,
    dark: bool,
    enabled: bool,
    callback: impl IntoUnitCallback,
) -> Button {
    let foreground = if enabled {
        tone.text_color(dark)
    } else {
        tone.disabled_text_color(dark)
    };
    tool_button_base(symbol, label, enabled, callback, None, Some(foreground))
}

fn tool_button_base(
    symbol: Symbol,
    label: &str,
    enabled: bool,
    callback: impl IntoUnitCallback,
    overrides: Option<ResourceOverrides>,
    foreground: Option<Color>,
) -> Button {
    let mut icon = SymbolIcon::new()
        .symbol(symbol)
        .horizontal_alignment(HorizontalAlignment::Center);
    let mut text = TextBlock::new()
        .text(i18n::tr(label))
        .font_size(11.0)
        .horizontal_alignment(HorizontalAlignment::Center);
    if let Some(color) = foreground {
        icon = icon.foreground(color);
        text = text.foreground(color);
    }
    let mut button = Button::new()
        .automation_name(label)
        .width(60.0)
        .height(50.0)
        .padding(Thickness::xy(4.0, 3.0))
        .is_enabled(enabled)
        .on_click(callback);
    if let Some(overrides) = overrides {
        button = button.resource_overrides(overrides);
    } else {
        button = button.style(ButtonStyle::Subtle);
    }
    button.content(
        StackPanel::new()
            .spacing(1.0)
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .children((icon, text)),
    )
}

/// Thin vertical divider for the compact 25-DIP top-bar bands.
fn bar_separator(dark: bool) -> Border {
    Border::new()
        .width(1.0)
        .height(16.0)
        .background(if dark {
            Color::rgb(70, 73, 80)
        } else {
            Color::rgb(205, 208, 214)
        })
        .margin(Thickness::xy(2.0, 0.0))
        .vertical_alignment(VerticalAlignment::Center)
}

fn tool_separator(dark: bool) -> Border {
    Border::new()
        .width(1.0)
        .height(32.0)
        .background(if dark {
            Color::rgb(70, 73, 80)
        } else {
            Color::rgb(205, 208, 214)
        })
        .margin(Thickness::xy(5.0, 0.0))
        .vertical_alignment(VerticalAlignment::Center)
}

fn transport_backend(index: usize) -> Option<DriverBackend> {
    match index {
        1 => Some(DriverBackend::WinUsb),
        2 => Some(DriverBackend::Libusb),
        3 => Some(DriverBackend::Wch),
        4 => Some(DriverBackend::Xtw5),
        _ => None,
    }
}

fn profiles_for_transport(transport_index: usize) -> &'static [omniprog_core::ProgrammerProfile] {
    if transport_index == 4 {
        XTW5_PROFILES
    } else {
        CH341A_PROFILES
    }
}

fn profile_display_name(id: &str) -> &'static str {
    match id {
        "ch341a_3v3" => "CH341A 3.3V 配置",
        "ch341a_5v" => "CH341A 5V 配置",
        "ch341a_1v8_adapter" => "CH341A 1.8V 适配器",
        "xtw5" => "XTW-5",
        _ => "未知板型",
    }
}

fn muted_color(dark: bool) -> Color {
    if dark {
        Color::rgb(170, 170, 170)
    } else {
        Color::rgb(90, 90, 90)
    }
}

fn ink_color(dark: bool) -> Color {
    if dark {
        Color::rgb(235, 235, 235)
    } else {
        Color::rgb(20, 20, 20)
    }
}

fn status_dot_color(connected: bool, dark: bool) -> Color {
    if connected {
        if dark {
            Color::rgb(108, 203, 95)
        } else {
            Color::rgb(16, 124, 16)
        }
    } else if dark {
        Color::rgb(160, 160, 160)
    } else {
        Color::rgb(145, 145, 145)
    }
}

fn hex_blue(dark: bool) -> Color {
    if dark {
        Color::rgb(122, 167, 255)
    } else {
        Color::rgb(0, 51, 170)
    }
}

fn hex_ink(dark: bool) -> Color {
    ink_color(dark)
}

fn hex_bg(dark: bool) -> Color {
    if dark {
        Color::rgb(27, 29, 33)
    } else {
        Color::rgb(255, 255, 255)
    }
}

fn hex_row_selected_bg(dark: bool) -> Color {
    if dark {
        Color::rgb(51, 47, 35)
    } else {
        Color::rgb(247, 242, 218)
    }
}

fn hex_selection_bg(dark: bool) -> Color {
    if dark {
        Color::rgb(45, 72, 105)
    } else {
        Color::rgb(204, 228, 255)
    }
}

fn hex_cursor_bg(dark: bool) -> Color {
    if dark {
        Color::rgb(64, 104, 154)
    } else {
        Color::rgb(153, 204, 255)
    }
}

/// Byte differs between read and write buffers: read-side highlight (amber).
fn diff_read_accent(dark: bool) -> Color {
    if dark {
        Color::rgb(255, 190, 102)
    } else {
        Color::rgb(156, 78, 0)
    }
}

/// Byte differs between read and write buffers: write-side highlight (green).
fn diff_write_accent(dark: bool) -> Color {
    if dark {
        Color::rgb(130, 220, 140)
    } else {
        Color::rgb(16, 124, 16)
    }
}

fn hex_header_bg(dark: bool) -> Color {
    if dark {
        Color::rgb(43, 46, 53)
    } else {
        Color::rgb(237, 241, 247)
    }
}

fn hex_tab_bar_bg(dark: bool) -> Color {
    if dark {
        Color::rgb(36, 38, 44)
    } else {
        Color::rgb(244, 246, 250)
    }
}

fn hex_info_bar(text: TextBlock, dark: bool) -> Border {
    Border::new()
        .background(if dark {
            Color::rgb(37, 39, 44)
        } else {
            Color::rgb(247, 249, 252)
        })
        .border_brush(if dark {
            Color::rgb(58, 61, 68)
        } else {
            Color::rgb(222, 226, 232)
        })
        .border_thickness(Thickness::new(0.0, 1.0, 0.0, 0.0))
        .padding(Thickness::xy(8.0, 2.0))
        .content(text)
}

fn hex_frame(
    header: Grid,
    info: Border,
    body: impl Into<View>,
    dark: bool,
    tabs: Border,
) -> Border {
    Border::new()
        .background(hex_bg(dark))
        .border_brush(if dark {
            Color::rgb(60, 63, 70)
        } else {
            Color::rgb(204, 208, 214)
        })
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(4.0)
        .content(
            Grid::new()
                .rows([
                    GridLength::Auto,
                    GridLength::Auto,
                    GridLength::STAR,
                    GridLength::Auto,
                ])
                .children((
                    tabs.grid_row(0),
                    header.grid_row(1),
                    body.into(),
                    info.grid_row(3),
                )),
        )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogKind {
    Normal,
    Success,
    Error,
}

fn classify_log(text: &str) -> LogKind {
    const ERROR_MARKERS: &[&str] = &[
        "失败",
        "错误",
        "取消",
        "无效",
        "不支持",
        "不可用",
        "尚未",
        "未连接",
        "拒绝",
        "超时",
        "无法",
        "不匹配",
        "中止",
        "unsupported",
        "未发现 CH341A",
        "未发现设备",
    ];
    const SUCCESS_MARKERS: &[&str] = &["完成", "成功", "通过", "已保存"];
    if ERROR_MARKERS.iter().any(|marker| text.contains(marker)) {
        LogKind::Error
    } else if SUCCESS_MARKERS.iter().any(|marker| text.contains(marker)) {
        LogKind::Success
    } else {
        LogKind::Normal
    }
}

fn log_color(kind: LogKind, dark: bool) -> Option<Color> {
    match kind {
        LogKind::Normal => None,
        LogKind::Success => Some(if dark {
            Color::rgb(108, 203, 95)
        } else {
            Color::rgb(16, 124, 16)
        }),
        LogKind::Error => Some(if dark {
            Color::rgb(255, 110, 110)
        } else {
            Color::rgb(196, 43, 28)
        }),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogTokenKind {
    Normal,
    Capacity,
    Duration,
    Hex,
    /// A chip model name from the database, highlighted yellow.
    ChipModel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LogToken {
    kind: LogTokenKind,
    text: String,
}

fn log_token_color(kind: LogTokenKind, base: Color, dark: bool) -> Color {
    match kind {
        LogTokenKind::Normal => base,
        LogTokenKind::Capacity | LogTokenKind::Duration => hex_blue(dark),
        LogTokenKind::Hex | LogTokenKind::ChipModel => {
            if dark {
                Color::rgb(255, 214, 102)
            } else {
                Color::rgb(154, 103, 0)
            }
        }
    }
}

fn push_log_token(out: &mut Vec<LogToken>, kind: LogTokenKind, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.kind == kind
    {
        last.text.push_str(text);
    } else {
        out.push(LogToken {
            kind,
            text: text.to_string(),
        });
    }
}

fn log_tokens(text: &str) -> Vec<LogToken> {
    let bytes = text.as_bytes();
    let mut spans: Vec<(usize, usize, LogTokenKind)> = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let matched = match_hex_token(text, index)
            .map(|end| (end, LogTokenKind::Hex))
            .or_else(|| match_capacity_token(text, index).map(|end| (end, LogTokenKind::Capacity)))
            .or_else(|| match_duration_token(text, index).map(|end| (end, LogTokenKind::Duration)));
        if let Some((end, kind)) = matched {
            // Include the preceding space in the colored segment so WinUI's
            // TextBlock whitespace trimming does not collapse segment gaps.
            let prev_end = spans.last().map(|(_, end, _)| *end).unwrap_or(0);
            let start = if index > prev_end && bytes[index - 1] == b' ' {
                index - 1
            } else {
                index
            };
            spans.push((start, end, kind));
            index = end;
            continue;
        }
        let ch = text[index..].chars().next().expect("character boundary");
        index += ch.len_utf8();
    }
    let mut out = Vec::new();
    let mut cursor = 0;
    for (start, end, kind) in spans {
        if start < cursor {
            continue;
        }
        if start > cursor {
            push_log_token(&mut out, LogTokenKind::Normal, &text[cursor..start]);
        }
        push_log_token(&mut out, kind, &text[start..end]);
        cursor = end;
    }
    if cursor < text.len() {
        push_log_token(&mut out, LogTokenKind::Normal, &text[cursor..]);
    }
    if out.is_empty() {
        push_log_token(&mut out, LogTokenKind::Normal, text);
    }
    out
}

/// Extracts every model/alias name from a candidate-row summary
/// ("{name} / {alias} · family · size · voltage") into the highlight set.
fn push_summary_model_names(summary: &str, models: &mut std::collections::HashSet<String>) {
    let Some(first_segment) = summary.split(" · ").next() else {
        return;
    };
    for part in first_segment.split(" / ") {
        let mut name = part.trim();
        // Grouped summaries append the alias count: "W25Q64BV 等6款".
        if let Some((base, rest)) = name.rsplit_once(" 等")
            && rest.ends_with('款')
        {
            name = base.trim();
        }
        if !name.is_empty() {
            models.insert(name.to_ascii_uppercase());
        }
    }
}

/// Splits `Normal` log tokens at word boundaries and marks database chip model
/// names (e.g. W25Q64BV) with the `ChipModel` token kind for yellow coloring.
fn expand_chip_models(
    tokens: Vec<LogToken>,
    models: &std::collections::HashSet<String>,
) -> Vec<LogToken> {
    if models.is_empty() {
        return tokens;
    }
    let mut out: Vec<LogToken> = Vec::new();
    for token in tokens {
        if token.kind != LogTokenKind::Normal {
            push_log_token(&mut out, token.kind, &token.text);
            continue;
        }
        let mut separator = String::new();
        let mut word = String::new();
        for ch in token.text.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                word.push(ch);
            } else {
                let is_model = !word.is_empty() && models.contains(&word.to_ascii_uppercase());
                if is_model {
                    // Attach the preceding separator to the colored run so
                    // WinUI's whitespace trimming does not collapse the gap.
                    let mut text = std::mem::take(&mut separator);
                    text.push_str(&word);
                    push_log_token(&mut out, LogTokenKind::ChipModel, &text);
                } else if !word.is_empty() {
                    push_log_token(&mut out, LogTokenKind::Normal, &separator);
                    push_log_token(&mut out, LogTokenKind::Normal, &word);
                } else {
                    push_log_token(&mut out, LogTokenKind::Normal, &separator);
                }
                separator.clear();
                word.clear();
                separator.push(ch);
            }
        }
        let is_model = !word.is_empty() && models.contains(&word.to_ascii_uppercase());
        if is_model {
            let mut text = std::mem::take(&mut separator);
            text.push_str(&word);
            push_log_token(&mut out, LogTokenKind::ChipModel, &text);
        } else if !word.is_empty() {
            push_log_token(&mut out, LogTokenKind::Normal, &separator);
            push_log_token(&mut out, LogTokenKind::Normal, &word);
        } else if !separator.is_empty() {
            push_log_token(&mut out, LogTokenKind::Normal, &separator);
        }
    }
    out
}

fn colored_log_paragraphs(
    text: &str,
    dark: bool,
    models: &std::collections::HashSet<String>,
) -> Vec<RichTextParagraph> {
    let canonical_lines: Vec<&str> = text.split('\n').collect();
    let translated = i18n::translated_block(text);
    let display_lines: Vec<&str> = translated.split('\n').collect();
    canonical_lines
        .iter()
        .enumerate()
        .map(|(index, canonical_line)| {
            let line = display_lines.get(index).copied().unwrap_or(canonical_line);
            let kind = classify_log(canonical_line);
            let base_color = log_color(kind, dark).unwrap_or_else(|| ink_color(dark));
            let inlines: Vec<RichTextInline> = expand_chip_models(log_tokens(line), models)
                .into_iter()
                .map(|token| {
                    RichTextInline::Run(RichTextRun::colored(
                        token.text,
                        log_token_color(token.kind, base_color, dark),
                    ))
                })
                .collect();
            RichTextParagraph::new(inlines)
        })
        .collect()
}

fn match_duration_token(text: &str, index: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if !bytes.get(index)?.is_ascii_digit() {
        return None;
    }
    if let Some(prev) = text[..index].chars().next_back()
        && (prev.is_ascii_alphanumeric() || prev == '_' || prev == '.')
    {
        return None;
    }
    let mut pos = index;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos + 1 < bytes.len() && bytes[pos] == b'.' && bytes[pos + 1].is_ascii_digit() {
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
    }
    while pos < bytes.len() && bytes[pos] == b' ' {
        pos += 1;
    }
    for unit in ["ms", "µs", "μs", "us", "ns", "s"] {
        if text[pos..].starts_with(unit) {
            let end = pos + unit.len();
            if let Some(next) = text[end..].chars().next()
                && (next.is_ascii_alphanumeric() || next == '_')
            {
                continue;
            }
            return Some(end);
        }
    }
    None
}

fn prev_is_word_char(text: &str, index: usize) -> bool {
    text[..index]
        .chars()
        .next_back()
        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn match_hex_token(text: &str, index: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if prev_is_word_char(text, index) {
        return None;
    }
    if bytes.get(index) == Some(&b'0') && matches!(bytes.get(index + 1), Some(b'x' | b'X')) {
        let mut end = index + 2;
        while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
            end += 1;
        }
        if end > index + 2 {
            return Some(end);
        }
    }
    let mut pos = index;
    let mut groups = 0;
    let mut last_end = index;
    loop {
        if pos + 2 > bytes.len()
            || !bytes[pos].is_ascii_hexdigit()
            || !bytes[pos + 1].is_ascii_hexdigit()
        {
            break;
        }
        let end = pos + 2;
        if end < bytes.len() {
            let next = bytes[end];
            if next.is_ascii_alphanumeric() || next == b'_' {
                break;
            }
        }
        groups += 1;
        last_end = end;
        if bytes.get(end) == Some(&b' ') {
            pos = end + 1;
        } else {
            break;
        }
    }
    (groups >= 2).then_some(last_end)
}

fn match_capacity_token(text: &str, index: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if !bytes.get(index)?.is_ascii_digit() {
        return None;
    }
    if let Some(prev) = text[..index].chars().next_back()
        && (prev.is_ascii_alphanumeric() || prev == '_' || prev == '.')
    {
        return None;
    }
    let mut pos = index;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos + 1 < bytes.len() && bytes[pos] == b'.' && bytes[pos + 1].is_ascii_digit() {
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
    }
    while pos < bytes.len() && bytes[pos] == b' ' {
        pos += 1;
    }
    for unit in ["GiB", "MiB", "KiB", "字节", "B"] {
        if text[pos..].starts_with(unit) {
            let end = pos + unit.len();
            if let Some(next) = text[end..].chars().next()
                && (next.is_ascii_alphanumeric() || next == '_')
            {
                continue;
            }
            return Some(end);
        }
    }
    None
}

fn parse_range_inputs(
    mode: RangeInputMode,
    first: &str,
    second: &str,
) -> Result<ByteRange, String> {
    match mode {
        RangeInputMode::OffsetLength => {
            let offset = parse_num(first)?;
            let length = parse_num(second)?;
            if length == 0 {
                return Err("长度不能为 0".to_string());
            }
            let range = ByteRange::new(offset, length);
            range.end().ok_or_else(|| "偏移 + 长度溢出".to_string())?;
            Ok(range)
        }
        RangeInputMode::StartEnd => {
            let start = parse_num(first)?;
            let end = parse_num(second)?;
            if end <= start {
                return Err("终点必须大于起点".to_string());
            }
            Ok(ByteRange::new(start, end - start))
        }
    }
}

fn parse_pattern_value(dword: bool, text: &str) -> Result<MemoryPattern, String> {
    let trimmed = text.trim();
    let value = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if value.is_empty() || !value.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(if dword {
            "图案值必须为 1-8 位十六进制 DWORD（如 12345678）".to_string()
        } else {
            "图案值必须为 1-2 位十六进制字节（如 FF 或 AA）".to_string()
        });
    }
    if dword {
        if value.len() > 8 {
            return Err("DWORD 图案值不能超过 8 位十六进制".to_string());
        }
        u32::from_str_radix(value, 16)
            .map(MemoryPattern::Dword)
            .map_err(|_| "DWORD 图案值无效".to_string())
    } else {
        if value.len() > 2 {
            return Err("字节图案值必须为 1-2 位十六进制".to_string());
        }
        u8::from_str_radix(value, 16)
            .map(MemoryPattern::Byte)
            .map_err(|_| "字节图案值无效".to_string())
    }
}

fn parse_fill_byte(text: &str) -> Result<u8, String> {
    let trimmed = text.trim();
    let value = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if value.is_empty() {
        return Err("填充字节为空".to_string());
    }
    if value.len() > 2 || !value.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err("填充字节必须为单个十六进制字节（如 FF 或 0A）".to_string());
    }
    u8::from_str_radix(value, 16).map_err(|_| "填充字节无效".to_string())
}

fn parse_num(text: &str) -> Result<u64, String> {
    let s = text.trim().replace('_', "");
    if s.is_empty() {
        return Err("数值为空".to_string());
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
    .map_err(|_| format!("无效数值: {text}"))?;
    value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("数值溢出: {text}"))
}

fn main() {
    App::run_component::<OmniProgApp>(()).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_byte_header_text() -> String {
        let mut text = String::with_capacity(HEX_ROW_BYTES * 3);
        for column in 0..HEX_ROW_BYTES {
            if column > 0 {
                text.push(' ');
            }
            push_hex_byte_text(&mut text, Some(column as u8));
        }
        text
    }

    #[test]
    fn chip_selection_updates_or_inserts_row_in_candidate_list() {
        let row = |id: usize| ChipRow {
            id,
            family: ChipFamily::SpiNor,
            size: 0,
            supported: true,
            writable: true,
            detail: String::new(),
            source_details: Vec::new(),
            summary: format!("chip-{id}"),
            security_registers: Vec::new(),
            security_erase_supported: false,
        };
        let mut chips = vec![row(1), row(2)];
        assert_eq!(ensure_chip_in_list(&mut chips, &row(3)), 0);
        assert_eq!(
            chips.iter().map(|row| row.id).collect::<Vec<_>>(),
            [3, 1, 2]
        );
        assert_eq!(ensure_chip_in_list(&mut chips, &row(2)), 2);
        assert_eq!(chips.len(), 3);
    }

    #[test]
    fn log_success_only_for_clear_completions() {
        assert_eq!(
            classify_log("读取完成: 0x0 - 0x800000, 209 ms, 读 8.00 MiB"),
            LogKind::Success
        );
        assert_eq!(
            classify_log("ID 校验通过: SPI NOR ID EF 40 17"),
            LogKind::Success
        );
        assert_eq!(classify_log("自动操作完成"), LogKind::Success);
        assert_eq!(
            classify_log("已保存备份到 C:\\backup（2 个文件）"),
            LogKind::Success
        );
        assert_eq!(classify_log("已连接 CH341A (WinUSB)"), LogKind::Normal);
        assert_eq!(classify_log("发现 2 台 CH341A 设备"), LogKind::Normal);
        assert_eq!(
            classify_log("已选择 W25Q64BV · 容量 8.00 MiB"),
            LogKind::Normal
        );
        assert_eq!(classify_log("已断开编程器"), LogKind::Normal);
        assert_eq!(classify_log("未发现坏块"), LogKind::Normal);
        assert_eq!(classify_log("读取失败: timeout"), LogKind::Error);
    }

    #[test]
    fn log_tokens_highlight_capacities_and_hex_values() {
        let text = "读取完成: 0x0 - 0x800000, 209 ms, 读 8.00 MiB / 写 0 B / 擦 0 B";
        let tokens = log_tokens(text);
        assert_eq!(
            tokens.iter().map(|t| t.text.as_str()).collect::<String>(),
            text
        );
        let colored: Vec<_> = tokens
            .iter()
            .filter(|t| t.kind != LogTokenKind::Normal)
            .map(|t| (t.kind, t.text.as_str()))
            .collect();
        assert_eq!(
            colored,
            vec![
                (LogTokenKind::Hex, " 0x0"),
                (LogTokenKind::Hex, " 0x800000"),
                (LogTokenKind::Duration, " 209 ms"),
                (LogTokenKind::Capacity, " 8.00 MiB"),
                (LogTokenKind::Capacity, " 0 B"),
                (LogTokenKind::Capacity, " 0 B"),
            ]
        );

        let id = log_tokens("检测 SPI NOR: ID EF 40 17，候选 1 个");
        assert!(
            id.iter()
                .any(|t| t.kind == LogTokenKind::Hex && t.text == " EF 40 17")
        );
        assert_eq!(
            id.iter().map(|t| t.text.as_str()).collect::<String>(),
            "检测 SPI NOR: ID EF 40 17，候选 1 个"
        );

        let bytes = log_tokens("已加载 dump.bin：8.00 MiB，8388608 字节，1 段");
        assert!(
            bytes
                .iter()
                .any(|t| t.kind == LogTokenKind::Capacity && t.text == "8.00 MiB")
        );
        assert!(
            bytes
                .iter()
                .any(|t| t.kind == LogTokenKind::Capacity && t.text == "8388608 字节")
        );
    }

    #[test]
    fn range_inputs_support_offset_length_and_start_end() {
        assert_eq!(
            parse_range_inputs(RangeInputMode::OffsetLength, "0x80", "0x10"),
            Ok(ByteRange::new(0x80, 0x10))
        );
        assert_eq!(
            parse_range_inputs(RangeInputMode::StartEnd, "0x80", "0x90"),
            Ok(ByteRange::new(0x80, 0x10))
        );
        assert_eq!(
            parse_range_inputs(RangeInputMode::StartEnd, "0", "1MiB"),
            Ok(ByteRange::new(0, 0x10_0000))
        );
        assert_eq!(
            parse_range_inputs(RangeInputMode::OffsetLength, "0x80", "0"),
            Err("长度不能为 0".to_string())
        );
        assert_eq!(
            parse_range_inputs(RangeInputMode::OffsetLength, "0xFFFFFFFFFFFFFFFF", "1"),
            Err("偏移 + 长度溢出".to_string())
        );
        assert_eq!(
            parse_range_inputs(RangeInputMode::StartEnd, "0x90", "0x80"),
            Err("终点必须大于起点".to_string())
        );
        assert_eq!(
            parse_range_inputs(RangeInputMode::StartEnd, "0x90", "0x90"),
            Err("终点必须大于起点".to_string())
        );
    }

    fn scroll_metrics(vertical_offset: f64, viewport_height: f64) -> ScrollViewMetrics {
        ScrollViewMetrics {
            vertical_offset,
            viewport_height,
            ..Default::default()
        }
    }

    #[test]
    fn hex_scroll_bounds_shift_only_when_viewport_leaves_window() {
        let bounds = HexWindowBounds::new(0, 10_000);
        assert_eq!(bounds.window_rows, HEX_WINDOW_ROWS);
        assert!(!bounds.needs_shift(scroll_metrics(0.0, 360.0)));
        // Rows 100..121 are inside the window starting at row 0.
        assert!(!bounds.needs_shift(scroll_metrics(100.0 * HEX_ROW_HEIGHT, 360.0)));
        // Rows 500..521 cross the end of the 512-row window.
        assert!(bounds.needs_shift(scroll_metrics(500.0 * HEX_ROW_HEIGHT, 360.0)));

        let shifted = HexWindowBounds::new(400, 10_000);
        assert!(shifted.needs_shift(scroll_metrics(399.0 * HEX_ROW_HEIGHT, 360.0)));
        assert!(!shifted.needs_shift(scroll_metrics(400.0 * HEX_ROW_HEIGHT, 360.0)));
        assert!(!shifted.needs_shift(scroll_metrics(888.0 * HEX_ROW_HEIGHT, 360.0)));
        assert!(shifted.needs_shift(scroll_metrics(893.0 * HEX_ROW_HEIGHT, 360.0)));

        // Near the tail the viewport is clamped to the last row.
        let tail = HexWindowBounds::new(9_488, 10_000);
        assert!(!tail.needs_shift(scroll_metrics(9_980.0 * HEX_ROW_HEIGHT, 360.0)));
        assert!(tail.needs_shift(scroll_metrics(9_400.0 * HEX_ROW_HEIGHT, 360.0)));

        // A buffer no larger than one window never scrolls its source.
        let small = HexWindowBounds::new(0, 100);
        assert!(!small.needs_shift(scroll_metrics(0.0, 360.0)));
        assert!(!small.needs_shift(scroll_metrics(10_000.0, 360.0)));
        assert!(!HexWindowBounds::new(0, 0).needs_shift(scroll_metrics(0.0, 360.0)));
    }

    #[test]
    fn hex_row_formatting_matches_fixed_columns() {
        let data = [0x00, 0x0F, 0x20, 0x7E, 0x7F, 0xFF];
        let expected_hex = format!("00 0F 20 7E 7F FF{}", " ".repeat(30));
        assert_eq!(hex_bytes_line(&data, 0), expected_hex);
        let expected_ascii = format!(".. ~..{}", " ".repeat(10));
        assert_eq!(hex_ascii_line(&data, 0), expected_ascii);
        assert_eq!(
            hex_byte_header_text(),
            "00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F"
        );
    }

    #[test]
    fn hex_selection_normalizes_bounds_and_pointer_mapping() {
        let selection = HexSelection {
            anchor: 0x2A,
            focus: 0x21,
        };
        assert_eq!(selection.start(), 0x21);
        assert_eq!(selection.end_inclusive(), 0x2A);
        assert_eq!(selection.end_exclusive(), 0x2B);
        assert_eq!(selection.len(), 10);
        assert_eq!(selection.range(), ByteRange::new(0x21, 10));
        assert!(selection.contains(0x25));
        assert!(!selection.contains(0x20));
        assert_eq!(selection.row_bounds(), (2, 2));

        let mut info = PointerEventInfo {
            x: 4.0 + HEX_CELL_WIDTH * 3.5,
            y: 2.0,
            ..Default::default()
        };
        assert_eq!(hex_pointer_offset(0x20, &info, HEX_CELL_WIDTH), 0x23);
        info.y = HEX_ROW_HEIGHT * 2.0 + 1.0;
        assert_eq!(hex_pointer_offset(0x20, &info, HEX_CELL_WIDTH), 0x43);
        info.x = -20.0;
        info.y = -100.0;
        assert_eq!(hex_pointer_offset(0x20, &info, HEX_CELL_WIDTH), 0);
        info.x = 10_000.0;
        assert_eq!(hex_pointer_offset(0x20, &info, HEX_CELL_WIDTH), 0x0F);

        let origin_x = 100.0;
        let origin_y = 200.0;
        assert_eq!(
            hex_window_drag_offset(
                0x20,
                HEX_CELL_WIDTH,
                origin_x,
                origin_y,
                origin_x + 4.0 + HEX_CELL_WIDTH * 3.5,
                origin_y + 2.0,
            ),
            0x23
        );
        assert_eq!(
            hex_window_drag_offset(
                0x20,
                HEX_CELL_WIDTH,
                origin_x,
                origin_y,
                origin_x + 4.0 + HEX_CELL_WIDTH * 7.25,
                origin_y + HEX_ROW_HEIGHT * 2.0 + 1.0,
            ),
            0x47
        );
        assert_eq!(
            hex_window_drag_offset(
                0x20,
                HEX_CELL_WIDTH,
                origin_x,
                origin_y,
                origin_x - 50.0,
                origin_y - 50.0,
            ),
            0
        );
    }

    #[test]
    fn fill_byte_accepts_single_hex_byte_only() {
        assert_eq!(parse_fill_byte("FF"), Ok(0xFF));
        assert_eq!(parse_fill_byte("0A"), Ok(0x0A));
        assert_eq!(parse_fill_byte("0x0a"), Ok(0x0A));
        assert_eq!(parse_fill_byte("F"), Ok(0x0F));
        assert!(parse_fill_byte("").is_err());
        assert!(parse_fill_byte("100").is_err());
        assert!(parse_fill_byte("GG").is_err());
        assert!(parse_fill_byte("-1").is_err());
    }

    #[test]
    fn transport_profiles_include_xtw5_for_xtw5_backend() {
        let profiles = profiles_for_transport(4);
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].id, "xtw5");
        assert_eq!(profile_display_name(profiles[0].id), "XTW-5");
        assert!(
            profiles_for_transport(1)
                .iter()
                .all(|profile| profile.id.starts_with("ch341a"))
        );
        assert!(
            profiles_for_transport(0)
                .iter()
                .all(|profile| profile.id.starts_with("ch341a"))
        );
    }

    #[test]
    fn hex_source_revision_tracks_all_visual_inputs() {
        let base = hex_source_revision(1, false, 0, 0, 100, None, None, 0x1000, 0);
        assert_eq!(
            base,
            hex_source_revision(1, false, 0, 0, 100, None, None, 0x1000, 0)
        );
        assert_ne!(
            base,
            hex_source_revision(2, false, 0, 0, 100, None, None, 0x1000, 0)
        );
        assert_ne!(
            base,
            hex_source_revision(1, true, 0, 0, 100, None, None, 0x1000, 0)
        );
        assert_ne!(
            base,
            hex_source_revision(1, false, 1, 0, 100, None, None, 0x1000, 0)
        );
        assert_ne!(
            base,
            hex_source_revision(1, false, 0, 1, 100, None, None, 0x1000, 0)
        );
        assert_ne!(
            base,
            hex_source_revision(1, false, 0, 0, 101, None, None, 0x1000, 0)
        );
        assert_ne!(
            base,
            hex_source_revision(1, false, 0, 0, 100, Some((0, 0)), None, 0x1000, 0)
        );
        assert_ne!(
            base,
            hex_source_revision(1, false, 0, 0, 100, None, Some((3, 0xA)), 0x1000, 0)
        );
        assert_ne!(
            base,
            hex_source_revision(1, false, 0, 0, 100, None, None, 0x2000, 0)
        );
        assert_ne!(
            base,
            hex_source_revision(1, false, 0, 0, 100, None, None, 0x1000, 0x2000)
        );
    }
}
