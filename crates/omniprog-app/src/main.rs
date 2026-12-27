// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Pure-Rust WinUI 3 front-end built on `windows-reactor` 0.101.
//!
//! The UI thread only renders state and forwards messages. All device, file
//! and protocol work is executed by the `service` worker thread.

mod clipboard;
mod i18n;
mod service;
mod windows_shell;

use i18n::Language;
use omniprog_core::image::{ImageFile, read_image_file};
use omniprog_core::model::ChipFamily;
use omniprog_core::range::ByteRange;
use omniprog_core::security::SecurityRegisterSpec;
use omniprog_core::{
    FillPattern, MemoryPattern, PAUSE_ACK_TIMEOUT, SocketMode, SocketState, SpiChannelSetting,
    SpiMode, SpiSpeed, SpiVcc, Voltage, crc32, fill_pattern_bytes, fmt_size,
};
use omniprog_transport::{DriverBackend, profiles_for_backend};
use service::{
    AutoProbeDevice, BufferRegion, BufferSideSnapshot, BufferSnapshot, BufferSource, ChipRow,
    Command, ConfirmAction, Event, EventSink, FuseKind, PROGRAMMER_TAB_COUNT, ServiceHandle,
    WriteNotice, backend_transport_index,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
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
/// Reference photo from the NeoProgrammer adapter folder and the clean-room
/// schematic shown together in the CH341A 1.8 V adapter warning dialog.
const CH341A_1V8_ADAPTER_ORIGINAL: &[u8] =
    include_bytes!("../../../assets/ch341a-1v8-adapter-original.jpg");
const CH341A_1V8_ADAPTER_PNG: &[u8] = include_bytes!("../../../assets/ch341a-1v8-adapter.png");
const EZP_SPEED_LABELS: [&str; 8] = [
    "12MHz", "6MHz", "3MHz", "1.5MHz", "750KHz", "375Khz", "185KHz", "95KHz",
];

fn ezp_speed_selector_index(spi_auto_train: bool, speed_index: usize) -> usize {
    if spi_auto_train {
        0
    } else {
        speed_index.min(EZP_SPEED_LABELS.len() - 1) + 1
    }
}

fn ezp_speed_index_from_selector(ui_index: usize) -> Option<usize> {
    if ui_index == 0 {
        None
    } else {
        Some((ui_index - 1).min(EZP_SPEED_LABELS.len() - 1))
    }
}
/// EZP2025 batch burn-on-insert polling cadence (vendor Timer1 polls presence).
const BATCH_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Poll cadence while waiting for the worker to acknowledge a pause request.
const PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Give the worker's chip-selection/buffer events time to reach the UI before
/// starting the auto sequence after a batch insertion.
const BATCH_AUTO_START_DELAY: Duration = Duration::from_millis(200);
const LOAD_FILE_EXTENSIONS: [&str; 12] = [
    "bin", "rom", "img", "hex", "ihex", "eep", "cap", "srec", "s19", "s28", "s37", "mot",
];
/// Lets a new buffer render settle (and bind the current `ScrollView`)
/// before applying a deferred HEX jump or scroll restore.
const HEX_JUMP_DELAY: Duration = Duration::from_millis(20);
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
/// Fixed-width programmer tab strip in the left part of top-bar band 1.
const PROGRAMMER_TAB_WIDTH: f64 = 27.0;
const PROGRAMMER_TAB_SPACING: f64 = 3.0;
// 4 x 27 + 3 x 3 DIP boxes plus 5 DIP slack for 150% layout rounding.
const PROGRAMMER_TAB_STRIP_WIDTH: f64 = 122.0;
/// Font family for the compact range inputs so their Latin digits match the
/// surrounding Chinese labels instead of TextBox's default Segoe UI metrics.
const RANGE_INPUT_FONT: &str = "Microsoft YaHei UI";
/// Chip candidate popup rows: 23-DIP rows with 13.5-DIP text, tighter than the
/// stock ComboBox item density the other sidebar ComboBoxes keep.
const CHIP_ROW_HEIGHT: f64 = 23.0;
const CHIP_ROW_FONT_SIZE: f64 = 13.5;
/// Height cap of the candidate list (7 rows). The popup is a windowed flyout
/// (not clipped to the window) placed below the button, so WinUI only falls
/// back to opening above when the monitor work area below the button is
/// smaller than the popup. Even with the minimum window height and the taller
/// XTW-5 top bar the candidate field sits ~390 DIP below the window top, and
/// the window cannot be dragged past the work area bottom, leaving > 190 DIP
/// below it: the cap keeps the popup (plus presenter chrome) under that, so
/// the below placement always fits and the query box is never covered.
const CHIP_VISIBLE_ROWS: usize = 7;
const CHIP_LIST_MAX_HEIGHT: f64 = CHIP_ROW_HEIGHT * CHIP_VISIBLE_ROWS as f64;
/// Candidate rows realized at once around the viewport. The popup keeps the
/// full scroll extent with spacer panels so all database matches appear in the
/// scrollbar without creating thousands of WinUI row controls.
const CHIP_LIST_WINDOW_ROWS: usize = 32;
const CHIP_LIST_WINDOW_PREFETCH: usize = 6;
/// WinUI's FlyoutPresenter caps the popup at 456 DIP and adds 16 DIP of
/// content padding plus a 1 DIP border per side. The flyout content cancels
/// that padding with a negative margin, so the rendered list width must stay
/// below 452 DIP; the popup is `list_width + 2` DIP. Shorter lists shrink to
/// their longest row, and this cap avoids the presenter's horizontal scrollbar
/// (which would otherwise overlap/clip the last row of a short list).
const CHIP_LIST_MAX_WIDTH: f64 = 452.0;
/// Defensive floor for empty/tiny candidate lists; normal chip summaries are
/// wider than this.
const CHIP_LIST_MIN_WIDTH: f64 = 140.0;
const CHIP_ROW_RIGHT_PADDING: f64 = 10.0;
/// Covers rounded glyph overhang and the Button border so the longest row
/// does not trigger an ellipsis when the list is sized to its text.
const CHIP_LIST_TEXT_SLACK: f64 = 2.0;
/// Segoe UI advances in DIP for ASCII U+0020..U+007E at the 13.5-DIP row font,
/// measured with the same DirectWrite-compatible metrics the row TextBlock
/// uses. Used to size the candidate popup to its longest visible row.
const CHIP_ROW_ASCII_WIDTHS: [f64; 95] = [
    3.70, 3.84, 5.29, 7.98, 7.28, 11.05, 10.80, 3.10, 4.07, 4.07, 5.63, 9.24, 2.93, 5.40, 2.93,
    5.26, 7.28, 7.28, 7.28, 7.28, 7.28, 7.28, 7.28, 7.28, 7.28, 7.28, 2.93, 2.93, 9.24, 9.24, 9.24,
    6.05, 12.89, 8.71, 7.74, 8.36, 9.47, 6.83, 6.59, 9.26, 9.58, 3.59, 4.82, 7.83, 6.35, 12.12,
    10.10, 10.18, 7.56, 10.18, 8.07, 7.17, 7.07, 9.27, 8.38, 12.61, 7.96, 7.46, 7.70, 4.07, 5.12,
    4.07, 9.24, 5.60, 3.62, 6.87, 7.94, 6.24, 7.95, 7.06, 4.23, 7.95, 7.64, 3.27, 3.27, 6.71, 3.27,
    11.63, 7.64, 7.91, 7.94, 7.95, 4.69, 5.73, 4.57, 7.64, 6.47, 9.76, 6.20, 6.53, 6.10, 4.07,
    3.23, 4.07, 9.24,
];

fn chip_row_text_width(text: &str) -> f64 {
    text.chars()
        .map(|ch| {
            let code = ch as u32;
            if (32..=126).contains(&code) {
                CHIP_ROW_ASCII_WIDTHS[(code - 32) as usize]
            } else if ch == '\u{00B7}' {
                2.93
            } else if ch == '\u{2192}' {
                11.65
            } else {
                // CJK and full-width fallback glyphs occupy one em at this size.
                CHIP_ROW_FONT_SIZE
            }
        })
        .sum()
}

fn chip_candidate_list_width(chips: &[ChipRow]) -> f64 {
    let text_width = chips
        .iter()
        .map(|row| chip_row_text_width(&i18n::string(&row.summary)))
        .fold(0.0_f64, f64::max);
    let scrollbar = if chips.len() > CHIP_VISIBLE_ROWS {
        SCROLLBAR_GUTTER
    } else {
        0.0
    };
    (text_width + CHIP_ROW_RIGHT_PADDING + CHIP_LIST_TEXT_SLACK + scrollbar)
        .clamp(CHIP_LIST_MIN_WIDTH, CHIP_LIST_MAX_WIDTH)
}
/// Sidebar chip dropdown height: the compact selector density used elsewhere in
/// the app (26-DIP sidebar action buttons, 25-DIP top-bar dropdowns), not the
/// ~40-DIP stock WinUI ComboBox box.
const CHIP_DROPDOWN_HEIGHT: f64 = 26.0;
/// Live search starts at this many characters and waits for a pause before
/// querying, so fast typing does not spam searches.
const LIVE_CHIP_SEARCH_MIN_CHARS: usize = 3;
const LIVE_CHIP_SEARCH_DEBOUNCE: Duration = Duration::from_millis(180);
/// Lets Reactor render the list (and bind the row reference) before that row
/// receives keyboard focus.
const CHIP_LIST_FOCUS_DELAY: Duration = Duration::from_millis(20);
const LOG_CAP: usize = 300;
/// Return every matching chip. The candidate list is row-windowed, so only a
/// small slice of row controls exists even when the database has thousands of
/// entries; the service-side search across all chips costs a few milliseconds.
const CHIP_PAGE_LIMIT: usize = usize::MAX;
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

/// What the next `Event::Chips` is for. Requests and results travel in order,
/// so a live search result can never be mistaken for the result of 查找/Enter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChipSearchIntent {
    /// Startup list or type-filter change: update items only.
    Passive,
    /// 查找 button / Enter: auto-select a sole match, otherwise open the list
    /// with keyboard focus in it.
    Manual,
    /// Live typing (>= 3 characters): refresh and open the list below the
    /// field, keeping keyboard focus in the query box and never auto-selecting.
    Live,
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
    SerialNumber,
    Erase,
    BlankCheck,
    Write,
    Verify,
    FuseLock,
}

impl AutoStep {
    fn label(self) -> &'static str {
        match self {
            Self::IdCheck => "ID 校验",
            Self::SerialNumber => "序列号",
            Self::Erase => "擦除",
            Self::BlankCheck => "查空",
            Self::Write => "写入",
            Self::Verify => "校验",
            Self::FuseLock => "熔丝/加密位",
        }
    }
}

type FuseLockData = (Option<Vec<u8>>, Option<Vec<u8>>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FillMode {
    Byte,
    Word,
    Random,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtActionKind {
    WriteSn,
    ReadFuse,
    WriteFuse,
    ReadLock,
    WriteLock,
    ReadChipId,
}

impl ExtActionKind {
    fn label(self) -> &'static str {
        match self {
            Self::WriteSn => "写入序列号",
            Self::ReadFuse => "读取熔丝",
            Self::WriteFuse => "写入熔丝",
            Self::ReadLock => "读取加密位",
            Self::WriteLock => "写入加密位",
            Self::ReadChipId => "读取芯片 ID",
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
    fill_mode: FillMode,
    offset_text: String,
    length_text: String,
    start_text: String,
    end_text: String,
    value_text: String,
    word_text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveRangeField {
    Offset,
    Length,
    Start,
    End,
}

#[derive(Clone, Debug)]
struct SaveRangeDialogState {
    source: BufferSource,
    mode: RangeInputMode,
    offset_text: String,
    length_text: String,
    start_text: String,
    end_text: String,
    full_length_ff: bool,
}

#[derive(Clone, Debug)]
struct LoadAtOffsetDialogState {
    path: PathBuf,
    file_name: String,
    data_bytes: u64,
    span_len: u64,
    segment_count: usize,
    addressed: bool,
    offset_text: String,
    insert: bool,
}

#[derive(Clone, Debug)]
struct PatternCheckDialogState {
    mode: RangeInputMode,
    offset_text: String,
    length_text: String,
    start_text: String,
    end_text: String,
    dword: bool,
    value_text: String,
}

#[derive(Clone, Debug)]
struct PatternFillDialogState {
    mode: RangeInputMode,
    offset_text: String,
    length_text: String,
    start_text: String,
    end_text: String,
    pattern_text: String,
}

#[derive(Clone, Debug)]
struct BufferShrinkState {
    chip_name: String,
    old_size: u64,
    new_size: u64,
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

/// Window bounds for the row-windowed chip candidate list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ChipWindowBounds {
    start_row: usize,
    window_rows: usize,
    total_rows: usize,
}

impl ChipWindowBounds {
    fn new(start_row: usize, total_rows: usize) -> Self {
        Self {
            start_row,
            window_rows: total_rows.min(CHIP_LIST_WINDOW_ROWS),
            total_rows,
        }
    }

    fn needs_shift(self, metrics: ScrollViewMetrics) -> bool {
        if self.total_rows == 0 || self.window_rows == 0 {
            return false;
        }
        let (first_visible, visible_end) = chip_visible_row_span(metrics);
        let first_visible = first_visible.min(self.total_rows - 1);
        let visible_end = visible_end.min(self.total_rows);
        first_visible < self.start_row
            || visible_end > self.start_row.saturating_add(self.window_rows)
    }
}

/// Shared between the native candidate ScrollView observer and the component.
/// Most scroll events stay inside the realized row window and must not wake the
/// component (which re-renders the whole app view).
#[derive(Default)]
struct ChipScrollBridge {
    bounds: ChipWindowBounds,
    last_first_row: usize,
    pending: bool,
}

fn chip_visible_row_span(metrics: ScrollViewMetrics) -> (usize, usize) {
    let first_visible = (metrics.vertical_offset / CHIP_ROW_HEIGHT).floor().max(0.0) as usize;
    let viewport_rows = ((metrics.viewport_height / CHIP_ROW_HEIGHT).ceil() as usize).max(1);
    (
        first_visible,
        first_visible
            .saturating_add(viewport_rows)
            .saturating_add(1),
    )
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
    // Programmer tabs
    TabSelected(usize),
    // Connection
    TransportChanged(Option<usize>),
    ProfileChanged(Option<usize>),
    SpiSpeedChanged(Option<usize>),
    SpiModeChanged(Option<usize>),
    ProgrammerSpeedChanged(Option<usize>),
    ChannelChanged(Option<usize>),
    Xtw3ModeChanged(Option<usize>),
    RefreshXtw3Sockets,
    RefreshXtw5Channels,
    SpiVccChanged(Option<usize>),
    TrainSpi,
    ReadBoostChanged(Option<bool>),
    WriteBoostChanged(Option<bool>),
    PickXtwFirmware,
    XtwFirmwarePicked(Result<Option<PathBuf>, String>),
    XtwFirmwareConfirmClosed(ContentDialogResult),
    Xtw3FirmwareConfirmClosed(ContentDialogResult),
    ReadBoostRiskClosed(ContentDialogResult),
    SpiMode3WarningClosed(ContentDialogResult),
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
    /// The chip-name dropdown button was clicked (its flyout opens natively).
    ChipDropdownClicked,
    /// The candidate flyout closed: light dismiss, pick, toggle, or programmatic hide.
    ChipListClosed,
    /// Keyboard navigation while the candidate list is open.
    ChipListKey(VirtualKey),
    /// Enter in the query box or candidate list: pick the highlighted row when
    /// the list is open, otherwise run the 查找 flow.
    ChipEnter,
    /// Debounce elapsed for live search from the query box.
    LiveChipSearch,
    /// Focus the highlighted candidate row after the list has rendered.
    FocusChipRow,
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
    ApplyDeferredHexJump,
    Read,
    BlankCheck,
    OpenPatternCheck,
    PatternRangeFieldChanged(FillField, String),
    TogglePatternRangeMode,
    PatternDwordChanged(Option<bool>),
    PatternValueChanged(String),
    PatternDialogClosed(ContentDialogResult),
    OpenPatternFill,
    PatternFillFieldChanged(FillField, String),
    TogglePatternFillMode,
    PatternFillDialogClosed(ContentDialogResult),
    Ch341a1v8WarningClosed(ContentDialogResult),
    Verify,
    PickLoadFile,
    LoadFilePicked(Result<Option<PathBuf>, String>),
    PickLoadFileAtOffset,
    LoadFileAtOffsetPicked(Result<Option<PathBuf>, String>),
    LoadAtOffsetChanged(String),
    LoadAtOffsetModeChanged(bool),
    LoadAtOffsetDialogClosed(ContentDialogResult),
    PickSaveFile,
    SaveFilePicked(Result<Option<PathBuf>, String>),
    OpenSaveRangeDialog,
    SaveRangeFieldChanged(SaveRangeField, String),
    SaveRangeSourceChanged(BufferSource),
    ToggleSaveRangeMode,
    SaveRangeFullLengthChanged(Option<bool>),
    SaveRangeDialogClosed(ContentDialogResult),
    CopyReadToWrite,
    SelectBufferView(BufferView),
    RequestWrite,
    RequestErase,
    RequestEraseSkipBlank,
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
    FillModeChanged(FillMode),
    FillWordChanged(String),
    ToggleFillRangeMode,
    FillDialogClosed(ContentDialogResult),
    OpenExtDialog,
    ExtDialogClosed,
    ExtSnOffsetChanged(String),
    ExtSnValueChanged(String),
    ExtSnModeToggled,
    ExtWriteSn,
    ExtLoadFile,
    ExtFuseLengthChanged(String),
    ExtFuseTextChanged(String),
    ExtLockTextChanged(String),
    ExtFuseDefault,
    ExtReadFuse,
    ExtWriteFuse,
    ExtReadLock,
    ExtWriteLock,
    ExtReadChipId,
    ToggleBatchBurn,
    BatchPoll,
    BatchAutoStart,
    BufferShrinkClosed(ContentDialogResult),
    CancelOperation,
    TogglePauseOperation,
    PausePoll,
    // Auto sequence
    ToggleAutoPanel,
    AutoIdChanged(Option<bool>),
    AutoSnChanged(Option<bool>),
    AutoEraseChanged(Option<bool>),
    AutoBlankChanged(Option<bool>),
    AutoWriteChanged(Option<bool>),
    AutoVerifyChanged(Option<bool>),
    AutoFuseChanged(Option<bool>),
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
    ChipListScroll,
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

/// Full per-tab UI state for an independent programmer session. Switching
/// tabs swaps this snapshot with the live fields so no connection, chip,
/// buffer, range, option, log or channel configuration is discarded.
struct ProgrammerTabUiState {
    connected: bool,
    connection_summary: String,
    transport_index: usize,
    profile_index: usize,
    spi_speed_index: usize,
    spi_speed_applied_index: usize,
    spi_speed_dirty: bool,
    spi_speed_step_count: usize,
    spi_auto_train: bool,
    spi_mode_index: usize,
    spi_mode_applied_index: usize,
    spi_mode_dirty: bool,
    spi_mode_supported: bool,
    channel_supported: bool,
    channel_index: usize,
    channel_applied_index: usize,
    channel_active: Option<u8>,
    channel_available: [bool; 2],
    xtw3_mode_index: usize,
    xtw3_mode_applied_index: usize,
    xtw3_socket_state: Option<SocketState>,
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
    chip_query: String,
    family_index: usize,
    chips: Vec<ChipRow>,
    chips_total: usize,
    chip_index: Option<usize>,
    detection_candidates: Vec<ChipRow>,
    candidate_index: Option<usize>,
    detection_summary: String,
    selected_chip: Option<ChipRow>,
    source_details_open: bool,
    channel_ui: [ChannelUiState; 2],
    ui_channel: usize,
    buffer: Option<BufferSnapshot>,
    buffer_view: BufferView,
    range_mode: RangeInputMode,
    offset_text: String,
    length_text: String,
    start_text: String,
    end_text: String,
    hex_window_start_row: usize,
    hex_selection: Option<HexSelection>,
    hex_pending_nibble: Option<(usize, u8)>,
    hex_tab: HexTab,
    security_data: Vec<Option<SecurityTabData>>,
    security_loading: Option<usize>,
    verify_enabled: bool,
    differential_write: bool,
    skip_blank_write: bool,
    xtw_copy_direction: usize,
    output_title: String,
    output_text: String,
    has_backup: bool,
    logs: Vec<(u64, String)>,
    log_seq: u64,
    auto_panel_open: bool,
    auto_id_check: bool,
    auto_sn_check: bool,
    auto_erase: bool,
    auto_blank_check: bool,
    auto_write: bool,
    auto_verify: bool,
    auto_fuse_lock: bool,
    ext_sn_offset_text: String,
    ext_sn_value_text: String,
    ext_sn_decrement: bool,
    ext_fuse_length_text: String,
    ext_fuse_text: String,
    ext_lock_text: String,
    ext_status: String,
}

impl Default for ProgrammerTabUiState {
    fn default() -> Self {
        Self {
            connected: false,
            connection_summary: "未连接".into(),
            transport_index: 0,
            profile_index: 0,
            spi_speed_index: 0,
            spi_speed_applied_index: 0,
            spi_speed_dirty: false,
            spi_speed_step_count: SpiSpeed::XTW5_UNIVERSAL_STEPS,
            spi_auto_train: false,
            spi_mode_index: 0,
            spi_mode_applied_index: 0,
            spi_mode_dirty: false,
            spi_mode_supported: false,
            channel_supported: false,
            channel_index: 0,
            channel_applied_index: 0,
            channel_active: None,
            channel_available: [false; 2],
            xtw3_mode_index: 0,
            xtw3_mode_applied_index: 0,
            xtw3_socket_state: None,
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
            detection_candidates: Vec::new(),
            candidate_index: None,
            detection_summary: String::new(),
            selected_chip: None,
            source_details_open: false,
            channel_ui: std::array::from_fn(|_| ChannelUiState::default()),
            ui_channel: 0,
            buffer: None,
            buffer_view: BufferView::Write,
            range_mode: RangeInputMode::OffsetLength,
            offset_text: "0x0".into(),
            length_text: "0x100".into(),
            start_text: "0x0".into(),
            end_text: "0x100".into(),
            hex_window_start_row: 0,
            hex_selection: None,
            hex_pending_nibble: None,
            hex_tab: HexTab::Main,
            security_data: Vec::new(),
            security_loading: None,
            verify_enabled: true,
            differential_write: true,
            skip_blank_write: false,
            xtw_copy_direction: 0,
            output_title: String::new(),
            output_text: String::new(),
            has_backup: false,
            logs: Vec::new(),
            log_seq: 0,
            auto_panel_open: false,
            auto_id_check: true,
            auto_sn_check: false,
            auto_erase: true,
            auto_blank_check: true,
            auto_write: true,
            auto_verify: true,
            auto_fuse_lock: false,
            ext_sn_offset_text: "0".into(),
            ext_sn_value_text: "1".into(),
            ext_sn_decrement: false,
            ext_fuse_length_text: "1".into(),
            ext_fuse_text: String::new(),
            ext_lock_text: String::new(),
            ext_status: String::new(),
        }
    }
}

struct OmniProgApp {
    service: ServiceHandle,
    /// Saved UI state for the four programmer tabs; the active tab's live
    /// state stays in the fields below.
    programmer_tabs: [ProgrammerTabUiState; PROGRAMMER_TAB_COUNT],
    active_tab: usize,
    tab_switch_pending: Option<usize>,
    /// Multi-device auto probe orchestration: the worker scans devices once
    /// and the UI connects them sequentially into tabs 1..4 in order.
    auto_probe_active: bool,
    auto_probe_queue: VecDeque<AutoProbeDevice>,
    auto_probe_total: usize,
    auto_probe_single: bool,
    auto_probe_target_tab: usize,
    auto_probe_successes: usize,
    auto_probe_step_success: Option<bool>,
    auto_probe_advance_pending: bool,
    auto_probe_waiting_tab: Option<usize>,
    auto_probe_finish_after_switch: bool,
    /// Device summary for the in-flight auto-probe connection attempt.
    auto_probe_current_summary: String,
    /// Successful `(tab_number, device_summary)` assignments from the current probe.
    auto_probe_assignments: Vec<(usize, String)>,
    /// Run one automatic multi-device probe after the initial chip list loads.
    startup_auto_probe_pending: bool,
    // Connection state
    connected: bool,
    connection_summary: String,
    transport_index: usize,
    profile_index: usize,
    spi_speed_index: usize,
    spi_speed_applied_index: usize,
    spi_speed_dirty: bool,
    /// Leading [`SpiSpeed::ALL`] entries offered by the rate selector.
    /// Indices stay `SpiSpeed::ALL` indices; the 562.5/281.25 kHz tail is
    /// only offered while connected to firmware that takes 0x3A codes 6/7.
    spi_speed_step_count: usize,
    /// Speed-selector top entry "Auto train" for XTW-5/XTW100/CH347: run
    /// host-side SPI training and select the highest stable rate (XTW-5 also
    /// considers the optional 36 MHz read-boost mode).
    spi_auto_train: bool,
    /// CH347 SPI mode selector index (0..3): user selection.
    spi_mode_index: usize,
    /// Last successful CH347 SPI mode selection.
    spi_mode_applied_index: usize,
    /// Selected mode has not been applied to the current session yet.
    spi_mode_dirty: bool,
    /// Connected programmer exposes selectable SPI modes.
    spi_mode_supported: bool,
    channel_supported: bool,
    /// XTW-5 SPI channel selector index: 0=auto, 1=channel 0 (SPI1), 2=channel 1 (SPI2).
    channel_index: usize,
    channel_applied_index: usize,
    channel_active: Option<u8>,
    channel_available: [bool; 2],
    xtw3_mode_index: usize,
    xtw3_mode_applied_index: usize,
    xtw3_socket_state: Option<SocketState>,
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
    /// Pending chip searches in send order (see [`ChipSearchIntent`]).
    chip_searches: VecDeque<ChipSearchIntent>,
    /// The candidate list flyout is open.
    chip_dropdown_open: bool,
    /// Row highlighted by Up/Down in the open candidate list. The open list
    /// lives in a transient flyout; until the highlight moves it is also the
    /// row holding `chip_list_focus`.
    chip_list_highlight: Option<usize>,
    /// First candidate row visible in the 7-row viewport; arrow navigation
    /// scrolls in whole-row steps so the highlighted row stays in range.
    chip_list_view_start: usize,
    /// True while keyboard focus is on a candidate row inside the flyout (so
    /// the focus follows the highlight); false while typing in the query box.
    chip_list_focus_within: bool,
    chip_list_focus: ElementRef<Button>,
    chip_list_scroll: ElementRef<ScrollView>,
    /// First candidate row materialized in the row window; spacer panels keep
    /// the scroll extent and scrollbar thumb proportional to `chips.len()`.
    chip_list_window_start: usize,
    chip_list_width: f64,
    chip_list_scroll_bridge: Rc<RefCell<ChipScrollBridge>>,
    _chip_list_scroll_obs: ElementObservation,
    chip_list_focus_pending: bool,
    chip_list_focus_timer: Option<ComponentTimer>,
    /// Debounce timer for live search from the query box.
    chip_search_timer: Option<ComponentTimer>,
    /// The open candidate list is owned by live typing (closes below 3 chars).
    chip_live_open: bool,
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
    /// Offset from a confirmed "open at offset" request, consumed when the
    /// worker publishes the updated buffer.
    pending_load_jump: Option<u64>,
    /// Offset to jump to after the buffer update has rendered so the scroll
    /// request targets the currently bound `ScrollView`.
    pending_hex_jump: Option<u64>,
    hex_jump_timer: Option<ComponentTimer>,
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
    progress_read_rate: Option<f64>,
    progress_write_rate: Option<f64>,
    progress_read_active: bool,
    progress_write_active: bool,
    progress_status_word: String,
    /// True only after the worker acknowledged reaching a safe pause point.
    operation_paused: bool,
    /// True while waiting for the worker to finish the in-flight command and
    /// enter a safe checkpoint.
    pause_pending: bool,
    pause_requested_at: Option<Instant>,
    pause_poll_timer: Option<ComponentTimer>,
    paused_status_word: Option<String>,
    progress_offset: Option<u64>,
    progress_segment: Option<ByteRange>,
    progress_chip_size: Option<u64>,
    info: Option<InfoState>,
    // Confirmation and output
    pending_confirm: Option<PendingConfirm>,
    pending_save_range: Option<ByteRange>,
    pending_save_source: Option<BufferSource>,
    pending_save_full_length: bool,
    confirm: Option<ConfirmState>,
    xtw_firmware_confirm: Option<PathBuf>,
    xtw3_firmware_confirm: Option<PathBuf>,
    read_boost_risk: Option<ReadBoostRiskAction>,
    spi_mode3_warning: Option<usize>,
    fill_dialog: Option<FillDialogState>,
    save_range_dialog: Option<SaveRangeDialogState>,
    load_at_offset_dialog: Option<LoadAtOffsetDialogState>,
    pattern_check_dialog: Option<PatternCheckDialogState>,
    pattern_fill_dialog: Option<PatternFillDialogState>,
    buffer_shrink: Option<BufferShrinkState>,
    ch341a_1v8_warning: Option<usize>,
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
    // EZP2025 host-extension dialog (serial number / file fill / fuse-lock)
    ext_dialog_open: bool,
    ext_sn_offset_text: String,
    ext_sn_value_text: String,
    ext_sn_decrement: bool,
    ext_fuse_length_text: String,
    ext_fuse_text: String,
    ext_lock_text: String,
    ext_status: String,
    ext_pending_action: Option<ExtActionKind>,
    // Auto sequence
    auto_panel_open: bool,
    auto_id_check: bool,
    auto_sn_check: bool,
    auto_erase: bool,
    auto_blank_check: bool,
    auto_write: bool,
    auto_verify: bool,
    auto_fuse_lock: bool,
    auto_queue: VecDeque<AutoStep>,
    auto_range: Option<ByteRange>,
    auto_current: Option<AutoStep>,
    /// Write summary captured during an auto sequence; notification is sent
    /// once the whole sequence (including a separate verify step) finishes.
    pending_auto_write_notice: Option<WriteNotice>,
    auto_started_at: Option<Instant>,
    // EZP2025 batch burn-on-insert (vendor Panel8 + Timer1 flow)
    batch_burn_enabled: bool,
    batch_cycle_active: bool,
    batch_probe_pending: bool,
    batch_auto_pending: bool,
    batch_auto_schedule: bool,
    batch_poll_timer: Option<ComponentTimer>,
    batch_auto_timer: Option<ComponentTimer>,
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
        if self.log_follow {
            self.log_scroll_pending = true;
        }
        if self.detail_follow {
            self.detail_scroll_pending = true;
        }
    }

    fn local_error(&mut self, title: &str, message: &str) {
        self.show_info(title, message, InfoBarSeverity::Error);
        self.push_log(format!("{title}: {message}"));
    }

    /// Clear pause request/acknowledgment state and drop any poll timer.
    fn clear_pause_tracking(&mut self) {
        self.operation_paused = false;
        self.pause_pending = false;
        self.pause_requested_at = None;
        self.pause_poll_timer = None;
        self.paused_status_word = None;
    }

    fn reset_overall_progress(&mut self) {
        self.progress_offset = None;
        self.progress_segment = None;
        self.progress_chip_size = self.selected_chip.as_ref().map(|chip| chip.size);
        self.progress_status_word = "就绪".into();
        self.clear_pause_tracking();
        self.progress_read_rate = None;
        self.progress_write_rate = None;
        self.progress_read_active = false;
        self.progress_write_active = false;
        windows_shell::clear_taskbar_progress(self.window_hwnd);
    }

    fn start_overall_progress(&mut self) {
        self.progress_offset = Some(0);
        self.progress_segment = None;
        self.progress_read_rate = None;
        self.progress_write_rate = None;
        self.progress_read_active = false;
        self.progress_write_active = false;
        if let Some(chip) = &self.selected_chip {
            self.progress_chip_size = Some(chip.size);
        }
        self.sync_taskbar_progress();
    }

    /// Mirror the whole-chip (offset-based) progress bar onto the taskbar
    /// button. The small in-window bar stays driven by per-phase done/total.
    fn sync_taskbar_progress(&self) {
        if !self.busy {
            windows_shell::clear_taskbar_progress(self.window_hwnd);
            return;
        }
        let Some(total) = self.progress_chip_size.filter(|total| *total > 0) else {
            windows_shell::clear_taskbar_progress(self.window_hwnd);
            return;
        };
        let completed = self.progress_offset.unwrap_or(0).min(total);
        windows_shell::set_taskbar_progress(self.window_hwnd, completed, total);
    }

    fn notify_background_write(&self, notice: &WriteNotice, elapsed_ms: u64) {
        if self.window_hwnd == 0 || windows_shell::app_is_foreground(self.window_hwnd) {
            return;
        }
        windows_shell::flash_taskbar(self.window_hwnd);
        let title = if notice.ok {
            format!("刷写完成 · {}", notice.chip_name)
        } else {
            format!("刷写失败 · {}", notice.chip_name)
        };
        let crc = notice
            .crc32
            .map(|value| format!("0x{value:08X}"))
            .unwrap_or_else(|| "--".to_string());
        let verify = match notice.verify_pass {
            Some(true) => "校验通过",
            Some(false) => "校验失败",
            None => "未校验",
        };
        let body = format!(
            "芯片: {} · {}\n镜像: {}\nCRC32={}\n{}\n总耗时: {}",
            notice.chip_name,
            fmt_size(notice.chip_size),
            notice.image_name,
            crc,
            verify,
            format_progress_duration(elapsed_ms)
        );
        let _ = windows_shell::show_notification(
            self.window_hwnd,
            &i18n::string(&title),
            &i18n::string(&body),
        );
    }

    fn flush_pending_auto_write_notice(&mut self) {
        let notice = self.pending_auto_write_notice.take();
        let elapsed_ms = self
            .auto_started_at
            .take()
            .map(|started| started.elapsed().as_millis() as u64);
        if let Some(notice) = notice {
            let elapsed_ms = elapsed_ms.unwrap_or(notice.elapsed_ms);
            self.notify_background_write(&notice, elapsed_ms);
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
        self.clear_pause_tracking();
        self.start_overall_progress();
        self.progress_status_word = status_word_from_label(label).to_string();
    }

    fn abort_auto(&mut self, message: &str) {
        self.auto_queue.clear();
        self.auto_range = None;
        self.auto_current = None;
        self.flush_pending_auto_write_notice();
        self.local_error("自动操作", message);
    }

    fn ext_serial_fields(&self) -> Result<(u64, u32), String> {
        let offset = parse_num(&self.ext_sn_offset_text)?;
        let value = format_u32_from_text(&self.ext_sn_value_text)?;
        Ok((offset, value))
    }

    fn ext_fuse_lock_data(&self) -> Result<FuseLockData, String> {
        let parse = |text: &str, label: &str| -> Result<Option<Vec<u8>>, String> {
            if text.trim().is_empty() {
                return Ok(None);
            }
            let data = parse_hex_bytes(text)?;
            if data.is_empty() || data.len() > 43 {
                return Err(format!("{label}数据长度必须为 1-43 字节"));
            }
            Ok(Some(data))
        };
        let fuse = parse(&self.ext_fuse_text, "熔丝")?;
        let lock = parse(&self.ext_lock_text, "加密位")?;
        if fuse.is_none() && lock.is_none() {
            return Err("请在扩展设置中填写熔丝或加密位数据".to_string());
        }
        Ok((fuse, lock))
    }

    fn advance_auto_serial_number(&mut self) {
        if let Ok(mut value) = format_u32_from_text(&self.ext_sn_value_text) {
            value = if self.ext_sn_decrement {
                value.saturating_sub(1)
            } else {
                value.wrapping_add(1)
            };
            self.ext_sn_value_text = value.to_string();
        }
    }

    fn start_auto_step(&mut self, step: AutoStep, range: ByteRange) {
        if step == AutoStep::SerialNumber {
            let (offset, value) = match self.ext_serial_fields() {
                Ok(fields) => fields,
                Err(err) => {
                    self.abort_auto(&format!("序列号设置无效: {err}"));
                    return;
                }
            };
            self.start_busy(&format!("自动：{}", step.label()));
            self.auto_current = Some(step);
            self.service
                .send(Command::WriteSerialNumber { offset, value });
            return;
        }
        if step == AutoStep::FuseLock {
            let (fuse, lock) = match self.ext_fuse_lock_data() {
                Ok(data) => data,
                Err(err) => {
                    self.abort_auto(&err);
                    return;
                }
            };
            self.start_busy(&format!("自动：{}", step.label()));
            self.auto_current = Some(step);
            self.service.send(Command::WriteFuseLock { fuse, lock });
            return;
        }
        self.start_busy(&format!("自动：{}", step.label()));
        self.auto_current = Some(step);
        match step {
            AutoStep::IdCheck => {
                self.service.send(Command::VerifyChipId);
            }
            AutoStep::Erase => {
                self.service.send(Command::Erase {
                    range,
                    verify: false,
                    preserve_outside: true,
                    skip_blank: false,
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
            AutoStep::SerialNumber | AutoStep::FuseLock => unreachable!(),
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
        if self.auto_sn_check {
            steps.push_back(AutoStep::SerialNumber);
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
        if self.auto_fuse_lock {
            steps.push_back(AutoStep::FuseLock);
        }
        if steps.is_empty() {
            self.local_error(
                "自动操作",
                "请至少选择 ID 校验/序列号/擦除/查空/写入/校验/熔丝加密 中的一项",
            );
            return;
        }
        if (self.auto_write || self.auto_sn_check) && self.buffer.is_none() {
            self.local_error("自动操作", "缓冲区不可用，无法写入或修改序列号");
            return;
        }
        if self.auto_sn_check
            && let Err(err) = self.ext_serial_fields()
        {
            self.local_error("自动操作", &format!("序列号设置无效: {err}"));
            return;
        }
        if self.auto_fuse_lock {
            if self.transport_index != 9 {
                self.local_error("自动操作", "熔丝/加密位步骤仅支持 EZP2025");
                return;
            }
            if let Err(err) = self.ext_fuse_lock_data() {
                self.local_error("自动操作", &err);
                return;
            }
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
        self.pending_auto_write_notice = None;
        self.auto_started_at = Some(Instant::now());
        self.auto_queue = steps;
        if let Some(step) = self.auto_queue.pop_front()
            && let Some(range) = self.auto_range
        {
            self.start_auto_step(step, range);
        }
    }

    fn stop_batch_burn(&mut self, reason: &str) {
        let was_enabled = self.batch_burn_enabled;
        self.batch_burn_enabled = false;
        self.batch_cycle_active = false;
        self.batch_probe_pending = false;
        self.batch_auto_pending = false;
        self.batch_auto_schedule = false;
        self.batch_poll_timer = None;
        self.batch_auto_timer = None;
        if was_enabled {
            if reason.is_empty() {
                self.push_log("批量烧录已停止".into());
            } else {
                self.push_log(format!("批量烧录已停止: {reason}"));
            }
        }
    }

    fn toggle_batch_burn(&mut self, context: &ComponentContext<Self>) {
        if self.batch_burn_enabled {
            self.stop_batch_burn("");
            return;
        }
        if self.busy || !self.connected || self.transport_index != 9 {
            return;
        }
        let Some(chip) = self.selected_chip.as_ref() else {
            self.local_error("批量烧录", "请先选择芯片并准备好写入缓冲");
            return;
        };
        if !chip.supported || !chip.writable {
            self.local_error("批量烧录", "当前芯片为只读/不支持写入，无法启动批量烧录");
            return;
        }
        if self.buffer.is_none() {
            self.local_error("批量烧录", "缓冲区不可用，无法启动批量烧录");
            return;
        }
        self.batch_burn_enabled = true;
        self.batch_cycle_active = false;
        self.batch_probe_pending = false;
        self.batch_auto_pending = false;
        self.batch_auto_schedule = false;
        self.push_log(
            "批量烧录已启动：等待放入芯片，检测到后按当前所选芯片执行自动序列；取出芯片后可放入下一颗"
                .into(),
        );
        self.batch_poll_timer = Some(context.set_timeout(BATCH_POLL_INTERVAL, Message::BatchPoll));
    }

    fn batch_poll(&mut self, context: &ComponentContext<Self>) {
        if !self.batch_burn_enabled {
            return;
        }
        if !self.connected || self.transport_index != 9 {
            self.stop_batch_burn("连接或接口已变化");
            return;
        }
        self.batch_poll_timer = Some(context.set_timeout(BATCH_POLL_INTERVAL, Message::BatchPoll));
        if self.busy
            || self.batch_probe_pending
            || self.batch_auto_pending
            || self.tab_switch_pending.is_some()
            || !self.auto_queue.is_empty()
            || self.auto_range.is_some()
        {
            return;
        }
        self.batch_probe_pending = true;
        self.service.send(Command::ProbePresence);
    }

    fn batch_auto_start(&mut self) {
        self.batch_auto_timer = None;
        if !self.batch_burn_enabled || !self.batch_auto_pending {
            return;
        }
        self.batch_auto_pending = false;
        if self.busy || !self.connected {
            return;
        }
        if self.buffer_shrink.is_some() {
            self.stop_batch_burn("芯片容量变化需要确认");
            return;
        }
        let Some(chip) = self.selected_chip.as_ref() else {
            self.push_log("批量烧录: 未选择芯片，等待取出并更换芯片".into());
            return;
        };
        if self.buffer.is_none() {
            self.push_log("批量烧录: 缓冲区不可用，等待取出并更换芯片".into());
            return;
        }
        let summary = chip.summary.clone();
        self.push_log(format!("批量烧录: 开始执行自动序列（{summary}）"));
        self.run_auto();
        if !self.busy {
            self.push_log("批量烧录: 自动流程未启动，等待取出并更换芯片".into());
        }
    }

    fn chip_family_filter(&self) -> Option<ChipFamily> {
        match self.family_index {
            1 => Some(ChipFamily::SpiNor),
            2 => Some(ChipFamily::I2cEeprom),
            3 => Some(ChipFamily::Microwire),
            4 => Some(ChipFamily::SpiNand),
            5 => Some(ChipFamily::SpiEeprom25),
            6 => Some(ChipFamily::SpiEeprom95),
            7 => Some(ChipFamily::DataFlash45),
            8 => Some(ChipFamily::SwdArm),
            _ => None,
        }
    }

    /// Send a chip search and record what its `Event::Chips` is for.
    fn request_chip_search(&mut self, intent: ChipSearchIntent) {
        self.chip_searches.push_back(intent);
        self.service.send(Command::SearchChips {
            query: self.chip_query.clone(),
            family: self.chip_family_filter(),
            limit: CHIP_PAGE_LIMIT,
        });
    }

    /// Open or close the candidate list flyout and reset its transient state.
    fn set_chip_dropdown_open(&mut self, open: bool) {
        self.chip_dropdown_open = open;
        if !open {
            self.chip_list_highlight = None;
            self.chip_list_view_start = 0;
            self.chip_list_window_start = 0;
            {
                let mut bridge = self.chip_list_scroll_bridge.borrow_mut();
                bridge.bounds = ChipWindowBounds::default();
                bridge.last_first_row = 0;
                bridge.pending = false;
            }
            self.chip_list_focus_within = false;
            self.chip_live_open = false;
            self.chip_list_focus_pending = false;
        }
    }

    /// Top row of the 7-row viewport after moving the highlight to `index`,
    /// scrolling only when the highlighted row would leave the viewport.
    fn chip_scroll_start_for(&self, index: usize) -> usize {
        let last = self.chips.len().saturating_sub(1);
        let max_start = last.saturating_sub(CHIP_VISIBLE_ROWS - 1);
        let mut start = self.chip_list_view_start.min(max_start);
        if index < start {
            start = index;
        } else if index >= start + CHIP_VISIBLE_ROWS {
            start = index + 1 - CHIP_VISIBLE_ROWS;
        }
        start.min(max_start)
    }

    fn scroll_chip_list_to(&mut self, start: usize) {
        self.chip_list_view_start = start;
        let total = self.chips.len();
        let max_window_start = total.saturating_sub(CHIP_LIST_WINDOW_ROWS);
        let target_window = start
            .saturating_sub(CHIP_LIST_WINDOW_PREFETCH / 2)
            .min(max_window_start);
        let window_start = self.chip_list_window_start.min(max_window_start);
        if start < window_start
            || start.saturating_add(CHIP_VISIBLE_ROWS)
                > window_start.saturating_add(CHIP_LIST_WINDOW_ROWS)
        {
            self.chip_list_window_start = target_window;
        }
        self.chip_list_scroll_bridge.borrow_mut().last_first_row = start;
        let offset = start as f64 * CHIP_ROW_HEIGHT;
        let _ = self
            .chip_list_scroll
            .request_scroll_to(0.0, offset, false, |_| {});
    }

    fn handle_chip_list_scroll(&mut self) {
        let first = {
            let mut bridge = self.chip_list_scroll_bridge.borrow_mut();
            bridge.pending = false;
            if bridge.bounds.total_rows == 0 {
                return;
            }
            bridge.last_first_row
        };
        let total = self.chips.len();
        if total == 0 {
            return;
        }
        let first = first.min(total - 1);
        let max_view_start = total.saturating_sub(CHIP_VISIBLE_ROWS);
        self.chip_list_view_start = first.min(max_view_start);
        let max_window_start = total.saturating_sub(CHIP_LIST_WINDOW_ROWS);
        let window_start = first
            .saturating_sub(CHIP_LIST_WINDOW_PREFETCH)
            .min(max_window_start);
        if window_start != self.chip_list_window_start {
            self.chip_list_window_start = window_start;
        }
    }

    /// Pick a candidate row: select the chip and close the list.
    fn pick_chip_candidate(&mut self, index: usize) {
        let Some(row) = self.chips.get(index) else {
            return;
        };
        let id = row.id;
        self.chip_index = Some(index);
        self.set_chip_dropdown_open(false);
        self.service.send(Command::SelectChip(id));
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

    /// Stable key for the keyed `ScrollView` wrapper. Buffer revisions update
    /// the virtual source in place without replacing the `ScrollView`; only a
    /// view identity change (layout, tab, side, chip or channel) should reset
    /// the native scroll position.
    fn hex_scroll_view_key(&self, tab_tag: &str, total_rows: usize) -> String {
        let layout = self.hex_layout_mode();
        let side = match (layout, self.buffer_view) {
            (0, BufferView::Read) => "r",
            (0, BufferView::Write) => "w",
            _ => "d",
        };
        let chip = self
            .selected_chip
            .as_ref()
            .map_or_else(|| "-".to_string(), |chip| chip.id.to_string());
        format!(
            "hex-v2-l{layout}-{side}-{tab_tag}-c{}-chip{chip}-rows{total_rows}",
            self.ui_channel
        )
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

    fn edit_security_fill(
        &mut self,
        index: usize,
        range: ByteRange,
        pattern: FillPattern,
        seed: u64,
    ) -> Option<ByteRange> {
        let tab = self.security_data.get_mut(index)?.as_mut()?;
        let data = Arc::make_mut(&mut tab.data);
        let filled = fill_pattern_bytes(data, range, pattern, seed).ok()?;
        tab.modified = true;
        tab.revision = tab.revision.wrapping_add(1);
        Some(filled)
    }

    fn set_range_fields_from_selection(&mut self) {
        if let Some(selection) = self.hex_selection
            && !matches!(self.hex_tab, HexTab::Security(_))
        {
            self.set_range_fields(selection.start() as u64, selection.len() as u64);
        }
    }

    /// Valid byte range currently selected in the main hex buffer view.
    fn selected_buffer_selection_range(&self) -> Option<ByteRange> {
        if self.hex_tab != HexTab::Main {
            return None;
        }
        let buffer_len = self.buffer.as_ref()?.chip_size;
        let range = self.hex_selection?.range();
        (range.len > 0 && range.end().is_some_and(|end| end <= buffer_len)).then_some(range)
    }

    fn range_limit_len(&self) -> u64 {
        self.buffer
            .as_ref()
            .map(|snapshot| snapshot.chip_size)
            .or_else(|| self.selected_chip.as_ref().map(|chip| chip.size))
            .unwrap_or(0)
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
        self.progress_read_active = false;
        self.progress_write_active = false;
        self.progress_status_word = "完成".into();
        self.clear_pause_tracking();
        windows_shell::clear_taskbar_progress(self.window_hwnd);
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

    fn request_erase(&mut self, skip_blank: bool) {
        if self.busy
            || !self.connected
            || !self
                .selected_chip
                .as_ref()
                .is_some_and(|chip| chip.writable)
        {
            return;
        }
        let range = match self.selected_buffer_selection_range() {
            Some(range) => Ok(range),
            None => self.parsed_range(),
        };
        match range {
            Ok(range) => {
                // Erase is literal: no default readback verification.
                let verify = false;
                // Preserve bytes outside an unaligned range via RMW.
                let preserve_outside = true;
                self.pending_confirm = Some(PendingConfirm {
                    action: ConfirmAction::Erase,
                    range,
                    verify,
                    preserve_outside,
                    differential: false,
                    skip_blank,
                });
                self.service.send(Command::ConfirmRequest {
                    action: ConfirmAction::Erase,
                    range,
                    preserve_outside,
                    verify,
                    differential: false,
                    skip_blank,
                });
            }
            Err(err) => self.local_error("范围无效", &err),
        }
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
        let programmatic_follow = self.log_follow && self.log_scroll_pending;
        if metrics.vertical_offset + 2.0 < previous.vertical_offset && !programmatic_follow {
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
        let programmatic_follow = self.detail_follow && self.detail_scroll_pending;
        if metrics.vertical_offset + 2.0 < previous.vertical_offset && !programmatic_follow {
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
            fill_mode: FillMode::Byte,
            // keep current input pair mode; both pairs are kept synchronized
            offset_text: format!("0x{:X}", range.offset),
            length_text: format!("0x{:X}", range.len),
            start_text: format!("0x{:X}", range.offset),
            end_text: format!("0x{:X}", end),
            value_text: "FF".into(),
            word_text: "FFFF".into(),
        });
    }

    fn fill_dialog_target(&self) -> Option<(HexEditTarget, ByteRange, FillPattern)> {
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
        let pattern = match state.fill_mode {
            FillMode::Byte => FillPattern::Byte(parse_fill_byte(&state.value_text).ok()?),
            FillMode::Word => FillPattern::Word(parse_fill_word(&state.word_text).ok()?),
            FillMode::Random => FillPattern::Random,
        };
        let effective = effective_fill_range(range, pattern, region_len)?;
        Some((state.target, effective, pattern))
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

    fn set_fill_mode(&mut self, mode: FillMode) {
        if let Some(state) = self.fill_dialog.as_mut() {
            state.fill_mode = mode;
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

    fn open_save_range_dialog(&mut self) {
        if self.buffer.is_none() || self.busy {
            return;
        }
        let Some(buffer_len) = self.buffer.as_ref().map(|snapshot| snapshot.chip_size) else {
            return;
        };
        if buffer_len == 0 {
            self.local_error("保存文件失败", "缓冲区不可用");
            return;
        }
        let selection_range = if self.hex_tab == HexTab::Main {
            self.hex_selection.map(HexSelection::range)
        } else {
            None
        };
        let range = selection_range
            .or_else(|| self.parsed_range().ok())
            .filter(|range| range.len > 0 && range.validate(buffer_len, "保存").is_ok())
            .unwrap_or_else(|| ByteRange::new(0, buffer_len));
        let end = range
            .end()
            .unwrap_or_else(|| range.offset.saturating_add(range.len));
        let source = match self.buffer_view {
            BufferView::Read => BufferSource::Read,
            BufferView::Write => BufferSource::Write,
        };
        self.save_range_dialog = Some(SaveRangeDialogState {
            source,
            mode: self.range_mode,
            offset_text: format!("0x{:X}", range.offset),
            length_text: format!("0x{:X}", range.len),
            start_text: format!("0x{:X}", range.offset),
            end_text: format!("0x{:X}", end),
            full_length_ff: false,
        });
    }

    fn sync_save_range(&mut self, edited: RangeInputMode) {
        let Some(state) = self.save_range_dialog.as_mut() else {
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

    fn save_range_field_changed(&mut self, field: SaveRangeField, text: String) {
        let Some(state) = self.save_range_dialog.as_mut() else {
            return;
        };
        match field {
            SaveRangeField::Offset => {
                state.offset_text = text;
                self.sync_save_range(RangeInputMode::OffsetLength);
            }
            SaveRangeField::Length => {
                state.length_text = text;
                self.sync_save_range(RangeInputMode::OffsetLength);
            }
            SaveRangeField::Start => {
                state.start_text = text;
                self.sync_save_range(RangeInputMode::StartEnd);
            }
            SaveRangeField::End => {
                state.end_text = text;
                self.sync_save_range(RangeInputMode::StartEnd);
            }
        }
    }

    fn toggle_save_range_mode(&mut self) {
        let Some(current) = self.save_range_dialog.as_ref().map(|state| state.mode) else {
            return;
        };
        self.sync_save_range(current);
        if let Some(state) = self.save_range_dialog.as_mut() {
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
        let limit = self.range_limit_len();
        let range = if let Some(range) = self.selected_buffer_selection_range() {
            range
        } else {
            match self.parsed_range() {
                Ok(range) => {
                    if range.len == 0 {
                        self.local_error("图案检查失败", "图案检查范围不能为空");
                        return;
                    }
                    if let Err(err) = range.validate(limit, "图案检查范围") {
                        self.local_error("图案检查失败", &err.to_string());
                        return;
                    }
                    range
                }
                Err(err) => {
                    self.local_error("图案检查失败", &err);
                    return;
                }
            }
        };
        let end = range
            .end()
            .unwrap_or(range.offset.saturating_add(range.len));
        self.pattern_check_dialog = Some(PatternCheckDialogState {
            mode: self.range_mode,
            offset_text: format!("0x{:X}", range.offset),
            length_text: format!("0x{:X}", range.len),
            start_text: format!("0x{:X}", range.offset),
            end_text: format!("0x{:X}", end),
            dword: false,
            value_text: "FF".into(),
        });
    }

    fn sync_pattern_check_range(&mut self, edited: RangeInputMode) {
        let Some(state) = self.pattern_check_dialog.as_mut() else {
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

    fn pattern_check_field_changed(&mut self, field: FillField, text: String) {
        let Some(state) = self.pattern_check_dialog.as_mut() else {
            return;
        };
        match field {
            FillField::Offset => {
                state.offset_text = text;
                self.sync_pattern_check_range(RangeInputMode::OffsetLength);
            }
            FillField::Length => {
                state.length_text = text;
                self.sync_pattern_check_range(RangeInputMode::OffsetLength);
            }
            FillField::Start => {
                state.start_text = text;
                self.sync_pattern_check_range(RangeInputMode::StartEnd);
            }
            FillField::End => {
                state.end_text = text;
                self.sync_pattern_check_range(RangeInputMode::StartEnd);
            }
            FillField::Value => {}
        }
    }

    fn toggle_pattern_check_mode(&mut self) {
        let Some(current) = self.pattern_check_dialog.as_ref().map(|state| state.mode) else {
            return;
        };
        self.sync_pattern_check_range(current);
        if let Some(state) = self.pattern_check_dialog.as_mut() {
            state.mode = match current {
                RangeInputMode::OffsetLength => RangeInputMode::StartEnd,
                RangeInputMode::StartEnd => RangeInputMode::OffsetLength,
            };
        }
    }

    fn pattern_check_range_checked(&self) -> Result<ByteRange, String> {
        let state = self
            .pattern_check_dialog
            .as_ref()
            .ok_or_else(|| "图案检查范围无效".to_string())?;
        validate_pattern_check_range(state, self.range_limit_len())
    }

    fn pattern_check_target(&self) -> Option<(ByteRange, MemoryPattern)> {
        let state = self.pattern_check_dialog.as_ref()?;
        let range = validate_pattern_check_range(state, self.range_limit_len()).ok()?;
        if state.dword && range.len % 4 != 0 {
            return None;
        }
        let pattern = parse_pattern_value(state.dword, &state.value_text).ok()?;
        Some((range, pattern))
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

    fn open_pattern_fill_dialog(&mut self) {
        if self.busy || !self.connected {
            return;
        }
        let Some(chip) = self.selected_chip.as_ref() else {
            return;
        };
        if !chip.writable {
            self.local_error("Pattern 填充失败", "当前芯片不可写");
            return;
        }
        let limit = self.range_limit_len();
        let range = if let Some(range) = self.selected_buffer_selection_range() {
            range
        } else {
            match self.parsed_range() {
                Ok(range) => {
                    if range.len == 0 {
                        self.local_error("Pattern 填充失败", "Pattern 填充范围不能为空");
                        return;
                    }
                    if let Err(err) = range.validate(limit, "Pattern 填充范围") {
                        self.local_error("Pattern 填充失败", &err.to_string());
                        return;
                    }
                    range
                }
                Err(err) => {
                    self.local_error("Pattern 填充失败", &err);
                    return;
                }
            }
        };
        let end = range
            .end()
            .unwrap_or(range.offset.saturating_add(range.len));
        self.pattern_fill_dialog = Some(PatternFillDialogState {
            mode: self.range_mode,
            offset_text: format!("0x{:X}", range.offset),
            length_text: format!("0x{:X}", range.len),
            start_text: format!("0x{:X}", range.offset),
            end_text: format!("0x{:X}", end),
            pattern_text: "FF".into(),
        });
    }

    fn sync_pattern_fill_range(&mut self, edited: RangeInputMode) {
        let Some(state) = self.pattern_fill_dialog.as_mut() else {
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

    fn pattern_fill_field_changed(&mut self, field: FillField, text: String) {
        let Some(state) = self.pattern_fill_dialog.as_mut() else {
            return;
        };
        match field {
            FillField::Offset => {
                state.offset_text = text;
                self.sync_pattern_fill_range(RangeInputMode::OffsetLength);
            }
            FillField::Length => {
                state.length_text = text;
                self.sync_pattern_fill_range(RangeInputMode::OffsetLength);
            }
            FillField::Start => {
                state.start_text = text;
                self.sync_pattern_fill_range(RangeInputMode::StartEnd);
            }
            FillField::End => {
                state.end_text = text;
                self.sync_pattern_fill_range(RangeInputMode::StartEnd);
            }
            FillField::Value => state.pattern_text = text,
        }
    }

    fn toggle_pattern_fill_mode(&mut self) {
        let Some(current) = self.pattern_fill_dialog.as_ref().map(|state| state.mode) else {
            return;
        };
        self.sync_pattern_fill_range(current);
        if let Some(state) = self.pattern_fill_dialog.as_mut() {
            state.mode = match current {
                RangeInputMode::OffsetLength => RangeInputMode::StartEnd,
                RangeInputMode::StartEnd => RangeInputMode::OffsetLength,
            };
        }
    }

    fn pattern_fill_dialog_target(&self) -> Option<(ByteRange, Vec<u8>)> {
        let state = self.pattern_fill_dialog.as_ref()?;
        validate_pattern_fill_state(state, self.range_limit_len()).ok()
    }

    fn pattern_fill_dialog_closed(&mut self, result: ContentDialogResult) {
        if result != ContentDialogResult::Primary {
            self.pattern_fill_dialog = None;
            self.push_log("已取消 Pattern 填充".into());
            return;
        }
        let Some(state) = self.pattern_fill_dialog.take() else {
            return;
        };
        let (range, pattern) = match validate_pattern_fill_state(&state, self.range_limit_len()) {
            Ok(target) => target,
            Err(err) => {
                self.local_error("Pattern 填充失败", &err);
                return;
            }
        };
        let verify = self.verify_enabled;
        let fast_verify = verify && self.can_fast_verify();
        self.start_busy("Pattern 填充写入");
        self.service.send(Command::PatternFill {
            range,
            pattern,
            verify,
            fast_verify,
        });
    }

    fn fill_dialog_closed(&mut self, result: ContentDialogResult) {
        if result != ContentDialogResult::Primary {
            self.fill_dialog = None;
            self.push_log("已取消填充".into());
            return;
        }
        let Some((target, range, pattern)) = self.fill_dialog_target() else {
            self.fill_dialog = None;
            self.local_error("填充失败", "范围或填充值输入无效");
            return;
        };
        let same_view = match target {
            HexEditTarget::Buffer(region) => Some(region) == self.current_hex_region(),
            HexEditTarget::Security(index) => self.hex_tab == HexTab::Security(index),
        };
        self.fill_dialog = None;
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0);
        let mut filled_range = range;
        match target {
            HexEditTarget::Buffer(region) => {
                self.service.send(Command::FillBuffer {
                    region,
                    range,
                    pattern,
                    seed,
                });
            }
            HexEditTarget::Security(index) => {
                match self.edit_security_fill(index, range, pattern, seed) {
                    Some(filled) => filled_range = filled,
                    None => {
                        self.local_error("填充失败", "安全寄存器填充无效");
                        return;
                    }
                }
            }
        }
        if same_view {
            let len = self.active_view_len();
            let start = filled_range.offset as usize;
            if start < len {
                let end = ((filled_range.end().unwrap_or(filled_range.offset) as usize)
                    .saturating_sub(1))
                .min(len - 1);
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

    fn save_range_dialog_closed(
        &mut self,
        result: ContentDialogResult,
        context: &ComponentContext<Self>,
    ) {
        if result != ContentDialogResult::Primary {
            self.save_range_dialog = None;
            self.push_log("已取消保存文件".into());
            return;
        }
        let Some(state) = self.save_range_dialog.take() else {
            return;
        };
        let Some(buffer_len) = self.buffer.as_ref().map(|snapshot| snapshot.chip_size) else {
            self.local_error("保存文件失败", "缓冲区不可用");
            return;
        };
        let range = match validate_save_range(&state, buffer_len) {
            Ok(range) => range,
            Err(err) => {
                self.local_error("保存文件失败", &err);
                return;
            }
        };
        self.pending_save_range = Some(range);
        self.pending_save_source = Some(state.source);
        self.pending_save_full_length = state.full_length_ff;
        let suggested_name = if state.full_length_ff {
            "firmware_full.bin"
        } else {
            "firmware.bin"
        };
        let _ = SaveFilePicker::new()
            .title(i18n::tr("保存指定offset段"))
            .suggested_name(suggested_name)
            .default_extension("bin")
            .filter_extensions(i18n::tr("二进制 BIN"), ["bin"])
            .filter_extensions("Intel HEX", ["hex", "ihex"])
            .filter_all()
            .request(context, |result| {
                Message::SaveFilePicked(result.map_err(|e| e.to_string()))
            });
    }

    fn load_at_offset_dialog_closed(&mut self, result: ContentDialogResult) {
        if result != ContentDialogResult::Primary {
            self.load_at_offset_dialog = None;
            self.pending_load_jump = None;
            self.push_log("已取消加载文件".into());
            return;
        }
        let Some(state) = self.load_at_offset_dialog.take() else {
            return;
        };
        let Some(buffer_len) = self.buffer.as_ref().map(|snapshot| snapshot.chip_size) else {
            self.local_error("加载文件失败", "缓冲区不可用");
            return;
        };
        match validate_load_at_offset(&state, buffer_len) {
            Ok(offset) => {
                self.focus_buffer_view(BufferView::Write);
                if !matches!(self.hex_tab, HexTab::Main) {
                    self.hex_tab = HexTab::Main;
                    self.clear_hex_selection();
                    self.clamp_hex_window();
                }
                self.pending_load_jump = Some(offset);
                self.pending_hex_jump = None;
                self.hex_jump_timer = None;
                self.service.send(Command::LoadFileAtOffset {
                    path: state.path,
                    offset,
                    insert: state.insert,
                });
            }
            Err(err) => self.local_error("加载文件失败", &err),
        }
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
        self.jump_hex_to_offset(offset);
    }

    fn jump_hex_to_offset(&mut self, offset: u64) {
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

    /// Move the live per-tab fields into the saved snapshot slot for the
    /// active tab. Used only when switching to another tab, after which
    /// `load_programmer_tab_ui` immediately restores the target snapshot.
    fn save_programmer_tab_ui(&mut self) {
        let index = self.active_tab.min(PROGRAMMER_TAB_COUNT - 1);
        let state = ProgrammerTabUiState {
            connected: self.connected,
            connection_summary: std::mem::take(&mut self.connection_summary),
            transport_index: self.transport_index,
            profile_index: self.profile_index,
            spi_speed_index: self.spi_speed_index,
            spi_speed_applied_index: self.spi_speed_applied_index,
            spi_speed_dirty: self.spi_speed_dirty,
            spi_speed_step_count: self.spi_speed_step_count,
            spi_auto_train: self.spi_auto_train,
            spi_mode_index: self.spi_mode_index,
            spi_mode_applied_index: self.spi_mode_applied_index,
            spi_mode_dirty: self.spi_mode_dirty,
            spi_mode_supported: self.spi_mode_supported,
            channel_supported: self.channel_supported,
            channel_index: self.channel_index,
            channel_applied_index: self.channel_applied_index,
            channel_active: self.channel_active,
            channel_available: self.channel_available,
            xtw3_mode_index: self.xtw3_mode_index,
            xtw3_mode_applied_index: self.xtw3_mode_applied_index,
            xtw3_socket_state: self.xtw3_socket_state,
            spi_vcc_index: self.spi_vcc_index,
            spi_vcc_applied_index: self.spi_vcc_applied_index,
            vcc_override_supported: self.vcc_override_supported,
            read_boost_enabled: self.read_boost_enabled,
            read_boost_applied: self.read_boost_applied,
            read_boost_supported: self.read_boost_supported,
            write_boost_enabled: self.write_boost_enabled,
            write_boost_applied: self.write_boost_applied,
            write_boost_supported: self.write_boost_supported,
            fast_verify_supported: self.fast_verify_supported,
            devices: std::mem::take(&mut self.devices),
            device_index: self.device_index,
            chip_query: std::mem::take(&mut self.chip_query),
            family_index: self.family_index,
            chips: std::mem::take(&mut self.chips),
            chips_total: self.chips_total,
            chip_index: self.chip_index,
            detection_candidates: std::mem::take(&mut self.detection_candidates),
            candidate_index: self.candidate_index,
            detection_summary: std::mem::take(&mut self.detection_summary),
            selected_chip: self.selected_chip.take(),
            source_details_open: self.source_details_open,
            channel_ui: std::mem::replace(
                &mut self.channel_ui,
                std::array::from_fn(|_| ChannelUiState::default()),
            ),
            ui_channel: self.ui_channel,
            buffer: self.buffer.take(),
            buffer_view: self.buffer_view,
            range_mode: self.range_mode,
            offset_text: std::mem::take(&mut self.offset_text),
            length_text: std::mem::take(&mut self.length_text),
            start_text: std::mem::take(&mut self.start_text),
            end_text: std::mem::take(&mut self.end_text),
            hex_window_start_row: self.hex_window_start_row,
            hex_selection: self.hex_selection,
            hex_pending_nibble: self.hex_pending_nibble,
            hex_tab: self.hex_tab,
            security_data: std::mem::take(&mut self.security_data),
            security_loading: self.security_loading,
            verify_enabled: self.verify_enabled,
            differential_write: self.differential_write,
            skip_blank_write: self.skip_blank_write,
            xtw_copy_direction: self.xtw_copy_direction,
            output_title: std::mem::take(&mut self.output_title),
            output_text: std::mem::take(&mut self.output_text),
            has_backup: self.has_backup,
            logs: std::mem::take(&mut self.logs),
            log_seq: self.log_seq,
            auto_panel_open: self.auto_panel_open,
            auto_id_check: self.auto_id_check,
            auto_sn_check: self.auto_sn_check,
            auto_erase: self.auto_erase,
            auto_blank_check: self.auto_blank_check,
            auto_write: self.auto_write,
            auto_verify: self.auto_verify,
            auto_fuse_lock: self.auto_fuse_lock,
            ext_sn_offset_text: std::mem::take(&mut self.ext_sn_offset_text),
            ext_sn_value_text: std::mem::take(&mut self.ext_sn_value_text),
            ext_sn_decrement: self.ext_sn_decrement,
            ext_fuse_length_text: std::mem::take(&mut self.ext_fuse_length_text),
            ext_fuse_text: std::mem::take(&mut self.ext_fuse_text),
            ext_lock_text: std::mem::take(&mut self.ext_lock_text),
            ext_status: std::mem::take(&mut self.ext_status),
        };
        self.programmer_tabs[index] = state;
    }

    fn load_programmer_tab_ui(&mut self, state: ProgrammerTabUiState) {
        self.connected = state.connected;
        self.connection_summary = state.connection_summary;
        self.transport_index = state.transport_index;
        self.profile_index = state.profile_index;
        self.spi_speed_index = state.spi_speed_index;
        self.spi_speed_applied_index = state.spi_speed_applied_index;
        self.spi_speed_dirty = state.spi_speed_dirty;
        self.spi_speed_step_count = state.spi_speed_step_count;
        self.spi_auto_train = state.spi_auto_train;
        self.spi_mode_index = state.spi_mode_index;
        self.spi_mode_applied_index = state.spi_mode_applied_index;
        self.spi_mode_dirty = state.spi_mode_dirty;
        self.spi_mode_supported = state.spi_mode_supported;
        self.channel_supported = state.channel_supported;
        self.channel_index = state.channel_index;
        self.channel_applied_index = state.channel_applied_index;
        self.channel_active = state.channel_active;
        self.channel_available = state.channel_available;
        self.xtw3_mode_index = state.xtw3_mode_index;
        self.xtw3_mode_applied_index = state.xtw3_mode_applied_index;
        self.xtw3_socket_state = state.xtw3_socket_state;
        self.spi_vcc_index = state.spi_vcc_index;
        self.spi_vcc_applied_index = state.spi_vcc_applied_index;
        self.vcc_override_supported = state.vcc_override_supported;
        self.read_boost_enabled = state.read_boost_enabled;
        self.read_boost_applied = state.read_boost_applied;
        self.read_boost_supported = state.read_boost_supported;
        self.write_boost_enabled = state.write_boost_enabled;
        self.write_boost_applied = state.write_boost_applied;
        self.write_boost_supported = state.write_boost_supported;
        self.fast_verify_supported = state.fast_verify_supported;
        self.devices = state.devices;
        self.device_index = state.device_index;
        self.chip_query = state.chip_query;
        self.family_index = state.family_index;
        self.chips = state.chips;
        self.chips_total = state.chips_total;
        self.chip_index = state.chip_index;
        self.detection_candidates = state.detection_candidates;
        self.candidate_index = state.candidate_index;
        self.detection_summary = state.detection_summary;
        self.selected_chip = state.selected_chip;
        self.source_details_open = state.source_details_open;
        self.channel_ui = state.channel_ui;
        self.ui_channel = state.ui_channel.min(1);
        self.buffer = state.buffer;
        self.buffer_view = state.buffer_view;
        self.range_mode = state.range_mode;
        self.offset_text = state.offset_text;
        self.length_text = state.length_text;
        self.start_text = state.start_text;
        self.end_text = state.end_text;
        self.hex_window_start_row = state.hex_window_start_row;
        self.hex_selection = state.hex_selection;
        self.hex_pending_nibble = state.hex_pending_nibble;
        self.hex_tab = state.hex_tab;
        self.security_data = state.security_data;
        self.security_loading = state.security_loading;
        self.verify_enabled = state.verify_enabled;
        self.differential_write = state.differential_write;
        self.skip_blank_write = state.skip_blank_write;
        self.xtw_copy_direction = state.xtw_copy_direction;
        self.output_title = state.output_title;
        self.output_text = state.output_text;
        self.has_backup = state.has_backup;
        self.logs = state.logs;
        self.log_seq = state.log_seq;
        self.auto_panel_open = state.auto_panel_open;
        self.auto_id_check = state.auto_id_check;
        self.auto_sn_check = state.auto_sn_check;
        self.auto_erase = state.auto_erase;
        self.auto_blank_check = state.auto_blank_check;
        self.auto_write = state.auto_write;
        self.auto_verify = state.auto_verify;
        self.auto_fuse_lock = state.auto_fuse_lock;
        self.ext_sn_offset_text = state.ext_sn_offset_text;
        self.ext_sn_value_text = state.ext_sn_value_text;
        self.ext_sn_decrement = state.ext_sn_decrement;
        self.ext_fuse_length_text = state.ext_fuse_length_text;
        self.ext_fuse_text = state.ext_fuse_text;
        self.ext_lock_text = state.ext_lock_text;
        self.ext_status = state.ext_status;
        self.chip_list_width = chip_candidate_list_width(&self.chips);
    }

    fn reset_programmer_tab_transients(&mut self, preserve_busy: bool) {
        self.chip_searches.clear();
        self.chip_dropdown_open = false;
        self.chip_list_highlight = None;
        self.chip_list_view_start = 0;
        self.chip_list_focus_within = false;
        self.chip_list_window_start = 0;
        self.chip_list_focus_pending = false;
        self.chip_list_focus_timer = None;
        self.chip_search_timer = None;
        self.chip_live_open = false;
        {
            let mut bridge = self.chip_list_scroll_bridge.borrow_mut();
            bridge.bounds = ChipWindowBounds::default();
            bridge.last_first_row = 0;
            bridge.pending = false;
        }
        self.hex_scroll_timer = None;
        self.pending_load_jump = None;
        self.pending_hex_jump = None;
        self.hex_jump_timer = None;
        self.hex_dragging = false;
        self.hex_drag = None;
        self.hex_drag_timer = None;
        {
            let mut bridge = self.hex_scroll_bridge.borrow_mut();
            bridge.bounds = HexWindowBounds::default();
            bridge.latest = None;
            bridge.pending = false;
            bridge.cooldown = false;
        }
        if !preserve_busy {
            self.busy = false;
            self.firmware_updating = false;
            self.cancel_requested = false;
            self.progress = 0.0;
            self.progress_text = "就绪".into();
            self.progress_elapsed_ms = 0;
            self.progress_eta_ms = None;
            self.progress_rate_bytes_per_sec = None;
            self.progress_read_rate = None;
            self.progress_write_rate = None;
            self.progress_read_active = false;
            self.progress_write_active = false;
            self.progress_status_word = "就绪".into();
            self.clear_pause_tracking();
            self.progress_offset = None;
            self.progress_segment = None;
            self.progress_chip_size = None;
            windows_shell::clear_taskbar_progress(self.window_hwnd);
            self.info = None;
            self.pending_confirm = None;
            self.pending_save_range = None;
            self.pending_save_source = None;
            self.pending_save_full_length = false;
            self.confirm = None;
            self.xtw_firmware_confirm = None;
            self.xtw3_firmware_confirm = None;
            self.read_boost_risk = None;
            self.spi_mode3_warning = None;
            self.fill_dialog = None;
            self.save_range_dialog = None;
            self.load_at_offset_dialog = None;
            self.pattern_check_dialog = None;
            self.pattern_fill_dialog = None;
            self.buffer_shrink = None;
            self.ch341a_1v8_warning = None;
            self.ext_dialog_open = false;
            self.ext_pending_action = None;
            self.auto_queue.clear();
            self.auto_range = None;
            self.auto_current = None;
            self.pending_auto_write_notice = None;
            self.auto_started_at = None;
            self.batch_burn_enabled = false;
            self.batch_cycle_active = false;
            self.batch_probe_pending = false;
            self.batch_auto_pending = false;
            self.batch_auto_schedule = false;
            self.batch_poll_timer = None;
            self.batch_auto_timer = None;
        }
        self.log_metrics = ScrollViewMetrics::default();
        self.detail_metrics = ScrollViewMetrics::default();
        self.log_follow = true;
        self.detail_follow = true;
        self.log_scroll_pending = true;
        self.detail_scroll_pending = true;
    }

    /// Start connecting the next scanned candidate. Successful connections
    /// consume target tab 0,1,2,3 in order; failed candidates retry the same
    /// tab with the next device.
    fn advance_auto_probe(&mut self) {
        if !self.auto_probe_active
            || self.auto_probe_waiting_tab.is_some()
            || self.auto_probe_finish_after_switch
        {
            return;
        }
        if self.auto_probe_queue.is_empty() {
            self.finish_auto_probe_after_attempt();
            return;
        }
        if !self.auto_probe_single && self.auto_probe_successes >= PROGRAMMER_TAB_COUNT {
            let skipped = self.auto_probe_queue.len();
            self.push_log(format!(
                "自动探测: 已占用全部 {} 个标签页，其余 {} 台设备未分配",
                PROGRAMMER_TAB_COUNT, skipped
            ));
            self.auto_probe_queue.clear();
            self.finish_auto_probe_after_attempt();
            return;
        }
        let target = auto_probe_next_tab(
            self.active_tab,
            self.auto_probe_target_tab,
            self.auto_probe_single,
        );
        if target != self.active_tab {
            self.auto_probe_waiting_tab = Some(target);
            self.service.send(Command::SwitchTab { tab: target });
            return;
        }
        self.start_auto_probe_candidate();
    }

    fn start_auto_probe_candidate(&mut self) {
        let Some(candidate) = self.auto_probe_queue.pop_front() else {
            self.finish_auto_probe_after_attempt();
            return;
        };
        self.auto_probe_current_summary = candidate.summary.clone();
        let transport_index = backend_transport_index(candidate.backend);
        let profiles = profiles_for_transport(transport_index);
        let profile_index = profiles
            .iter()
            .position(|profile| profile.id == candidate.profile_id)
            .unwrap_or(0);
        let profile_id = profiles
            .get(profile_index)
            .map(|profile| profile.id.to_string())
            .unwrap_or_else(|| profiles[0].id.to_string());
        self.push_log(format!(
            "自动探测: 正在连接 {}（标签页 {}）",
            candidate.summary,
            self.active_tab + 1
        ));
        self.mark_disconnected_ui(true);
        let previous = self.transport_index;
        self.transport_index = transport_index;
        self.reset_spi_speed_for_transport(previous, self.transport_index);
        self.reset_spi_mode_for_transport(previous, self.transport_index);
        self.profile_index = profile_index;
        self.devices = candidate.devices;
        let selected = candidate.device_position.saturating_add(1);
        self.device_index = Some(if selected <= self.devices.len() {
            selected
        } else {
            0
        });
        self.read_boost_risk = None;
        self.spi_mode3_warning = None;
        self.ch341a_1v8_warning = None;
        self.auto_probe_step_success = None;
        if self.transport_index == 9 {
            // Keep the worker tab's EZP2025 speed aligned with the UI state
            // before the new tab's connection applies it.
            self.service.send(Command::SetSpeedIndex {
                index: self.spi_speed_index.min(7) as u8,
            });
        }
        self.service.send(Command::Connect {
            mock: false,
            backend: candidate.backend,
            profile_id,
            device: Some(candidate.device_index),
            device_id: Some(candidate.device_id),
        });
    }

    fn complete_auto_probe_attempt(&mut self) {
        if !self.auto_probe_active {
            return;
        }
        let Some(success) = self.auto_probe_step_success.take() else {
            return;
        };
        if success {
            self.auto_probe_successes += 1;
            self.auto_probe_assignments
                .push((self.active_tab + 1, self.auto_probe_current_summary.clone()));
            if !self.auto_probe_single {
                self.auto_probe_target_tab = self.auto_probe_target_tab.saturating_add(1);
            }
        }
        self.advance_auto_probe();
    }

    fn finish_auto_probe_after_attempt(&mut self) {
        if self.auto_probe_successes == 0 {
            let total = self.auto_probe_total;
            if total > 0 {
                self.push_log(format!(
                    "自动探测: 已发现 {total} 台编程器设备，但均无法打开，回退到 Mock 模拟器"
                ));
            }
            self.start_auto_probe_mock_fallback();
            return;
        }
        // Finish on the first assigned tab (tab 1) so the remaining occupied
        // tabs stay visible in their light-blue occupied state.
        if !self.auto_probe_single
            && let Some(first) = self
                .auto_probe_assignments
                .first()
                .map(|(tab, _)| tab.saturating_sub(1))
            && first != self.active_tab
        {
            self.auto_probe_finish_after_switch = true;
            self.service.send(Command::SwitchTab { tab: first });
            return;
        }
        self.complete_auto_probe();
    }

    fn start_auto_probe_mock_fallback(&mut self) {
        self.auto_probe_active = false;
        self.auto_probe_queue.clear();
        self.auto_probe_waiting_tab = None;
        self.auto_probe_finish_after_switch = false;
        self.auto_probe_step_success = None;
        self.auto_probe_advance_pending = false;
        self.auto_probe_current_summary.clear();
        self.auto_probe_assignments.clear();
        self.mark_disconnected_ui(true);
        self.transport_index = 0;
        self.profile_index = 0;
        self.devices.clear();
        self.device_index = Some(0);
        self.read_boost_risk = None;
        self.spi_mode3_warning = None;
        self.ch341a_1v8_warning = None;
        let profile_id = profiles_for_transport(0)
            .first()
            .map(|profile| profile.id)
            .unwrap_or("ch341a_3v3")
            .to_string();
        self.service.send(Command::Connect {
            mock: true,
            backend: DriverBackend::WinUsb,
            profile_id,
            device: None,
            device_id: None,
        });
    }

    fn complete_auto_probe(&mut self) {
        let successes = self.auto_probe_successes;
        self.auto_probe_active = false;
        self.auto_probe_queue.clear();
        self.auto_probe_waiting_tab = None;
        self.auto_probe_finish_after_switch = false;
        self.auto_probe_step_success = None;
        self.auto_probe_advance_pending = false;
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
        if successes > 1 {
            self.push_log(format!(
                "自动探测完成: 已连接 {successes} 台编程器并分配到标签页 1-{successes}"
            ));
            let assignments = std::mem::take(&mut self.auto_probe_assignments);
            for (tab, summary) in assignments {
                self.push_log(format!("标签页 {tab}: {summary}"));
            }
        }
        self.auto_probe_assignments.clear();
        self.auto_probe_current_summary.clear();
        if self
            .selected_chip
            .as_ref()
            .is_some_and(|chip| chip.voltage == Voltage::V1_8)
        {
            self.maybe_sync_1v8_profile_for_selected_chip();
        }
        if self.chips.is_empty() {
            self.request_chip_search(ChipSearchIntent::Passive);
        }
    }

    fn begin_auto_probe(&mut self) {
        if self.busy || self.auto_probe_active {
            return;
        }
        let profiles = profiles_for_transport(self.transport_index);
        let profile = profiles.get(self.profile_index).unwrap_or(&profiles[0]);
        self.auto_probe_active = true;
        self.auto_probe_queue.clear();
        self.auto_probe_total = 0;
        self.auto_probe_single = false;
        self.auto_probe_target_tab = 0;
        self.auto_probe_successes = 0;
        self.auto_probe_step_success = None;
        self.auto_probe_advance_pending = false;
        self.auto_probe_waiting_tab = None;
        self.auto_probe_finish_after_switch = false;
        self.auto_probe_current_summary.clear();
        self.auto_probe_assignments.clear();
        self.info = None;
        self.start_busy("自动探测");
        self.service.send(Command::AutoConnect {
            profile_id: profile.id.to_string(),
        });
    }

    fn can_switch_programmer_tabs(&self) -> bool {
        !self.busy
            && !self.firmware_updating
            && self.tab_switch_pending.is_none()
            && self.chip_searches.is_empty()
            && self.pending_confirm.is_none()
            && self.confirm.is_none()
            && self.fill_dialog.is_none()
            && self.pattern_check_dialog.is_none()
            && self.pattern_fill_dialog.is_none()
            && self.buffer_shrink.is_none()
            && self.ch341a_1v8_warning.is_none()
            && self.xtw_firmware_confirm.is_none()
            && self.xtw3_firmware_confirm.is_none()
            && self.read_boost_risk.is_none()
            && self.spi_mode3_warning.is_none()
            && !self.ext_dialog_open
            && !self.batch_burn_enabled
    }

    fn switch_to_programmer_tab_ui(
        &mut self,
        tab: usize,
        worker_connected: bool,
        preserve_busy: bool,
    ) {
        let tab = tab.min(PROGRAMMER_TAB_COUNT - 1);
        self.tab_switch_pending = None;
        if tab == self.active_tab {
            return;
        }
        self.save_programmer_tab_ui();
        let state = std::mem::take(&mut self.programmer_tabs[tab]);
        self.load_programmer_tab_ui(state);
        self.active_tab = tab;
        self.reset_programmer_tab_transients(preserve_busy);
        if !worker_connected && self.connected {
            self.mark_disconnected_ui(preserve_busy);
        }
        if !preserve_busy {
            let start_row = self.hex_window_start_row;
            let _ = self.hex_scroll.request_scroll_to(
                0.0,
                start_row as f64 * HEX_ROW_HEIGHT,
                false,
                |_| {},
            );
            if self.chips.is_empty() {
                self.request_chip_search(ChipSearchIntent::Passive);
            }
        }
    }

    fn programmer_tab_has_programmer(&self, index: usize) -> bool {
        let index = index.min(PROGRAMMER_TAB_COUNT - 1);
        let (connected, transport_index) = if index == self.active_tab {
            (self.connected, self.transport_index)
        } else {
            let state = &self.programmer_tabs[index];
            (state.connected, state.transport_index)
        };
        connected && transport_index != 0
    }

    fn programmer_tab_tooltip(&self, index: usize) -> String {
        let (connected, summary) = if index == self.active_tab {
            (self.connected, self.connection_summary.as_str())
        } else {
            let state = &self.programmer_tabs[index.min(PROGRAMMER_TAB_COUNT - 1)];
            (state.connected, state.connection_summary.as_str())
        };
        let detail = if connected {
            i18n::string(summary)
        } else {
            i18n::tr("未连接").to_string()
        };
        format!("{} {}：{}", i18n::tr("编程器标签页"), index + 1, detail)
    }

    /// Selecting a 1.8 V chip on a CH341A or CH347 maps to the matching 1.8 V
    /// adapter profile and raises the same physical-adapter warning dialog.
    fn maybe_sync_1v8_profile_for_selected_chip(&mut self) {
        if self.auto_probe_active {
            return;
        }
        let Some(profile_id) = one_point_eight_profile_id(self.transport_index) else {
            return;
        };
        let profiles = profiles_for_transport(self.transport_index);
        let Some(index) = profiles.iter().position(|profile| profile.id == profile_id) else {
            return;
        };
        if self.profile_index != index && self.ch341a_1v8_warning.is_none() {
            self.ch341a_1v8_warning = Some(index);
        }
    }

    fn mark_disconnected_ui(&mut self, preserve_busy: bool) {
        self.stop_batch_burn("连接已断开");
        self.connected = false;
        self.connection_summary = "未连接".into();
        if !preserve_busy {
            self.busy = false;
            self.firmware_updating = false;
            self.cancel_requested = false;
            self.progress = 0.0;
            self.progress_text = String::new();
            self.progress_elapsed_ms = 0;
            self.progress_eta_ms = None;
            self.progress_rate_bytes_per_sec = None;
            self.reset_overall_progress();
        }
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
        self.xtw3_socket_state = None;
        self.xtw3_mode_applied_index = 0;
        self.spi_vcc_applied_index = 0;
        self.spi_mode_supported = false;
        self.spi_mode_applied_index = 0;
        if self.spi_mode_index != 0 {
            self.spi_mode_dirty = true;
        }
        self.read_boost_risk = None;
        self.spi_mode3_warning = None;
        // The next firmware is unknown, so only offer the steps every
        // 0x3A implementation takes.
        self.set_spi_speed_step_count(SpiSpeed::XTW5_UNIVERSAL_STEPS);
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
                low_spi_speed_supported,
                spi_mode_supported,
                spi_mode,
            } => {
                let preserve_auto_probe = self.auto_probe_active;
                let was_firmware_updating = self.firmware_updating;
                let next_ui_channel = if channel_supported && self.transport_index == 4 {
                    channel_active.unwrap_or(0)
                } else {
                    0
                };
                self.ensure_ui_channel(next_ui_channel);
                self.connected = true;
                self.connection_summary = summary.clone();
                if self.transport_index == 4 {
                    self.set_spi_speed_step_count(if low_spi_speed_supported {
                        SpiSpeed::ALL.len()
                    } else {
                        SpiSpeed::XTW5_UNIVERSAL_STEPS
                    });
                }
                if !preserve_auto_probe {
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
                }
                self.security_loading = None;
                self.security_data.fill(None);
                if self.spi_auto_train {
                    // Auto mode starts with both manual boost flags off; the
                    // training run re-applies read boost only if the boosted
                    // stage passes (XTW-5 18->36 MHz, CH347 30->60 MHz).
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
                let boost_transport = matches!(self.transport_index, 4 | 6);
                self.read_boost_supported =
                    read_boost_supported && boost_transport && channel_boost_ok;
                if !self.read_boost_supported {
                    self.read_boost_enabled = false;
                    self.read_boost_applied = false;
                } else {
                    // Sync the device with the current checkbox state after
                    // every connection (XTW-5 flags are RAM-only in firmware;
                    // CH347 applies read boost on the next data-read phase).
                    self.service.send(Command::SetReadBoost {
                        enabled: self.read_boost_enabled,
                    });
                }
                self.write_boost_supported =
                    write_boost_supported && boost_transport && channel_boost_ok;
                if !self.write_boost_supported {
                    self.write_boost_enabled = false;
                    self.write_boost_applied = false;
                } else {
                    // Sync the device with the current checkbox state after
                    // every connection (XTW-5 flags are RAM-only in firmware;
                    // CH347 applies write boost on the next program/erase phase).
                    self.service.send(Command::SetWriteBoost {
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
                if matches!(self.transport_index, 4..=6)
                    && !self.spi_auto_train
                    && self.spi_speed_dirty
                {
                    let speed = self.spi_speed_catalog()
                        [self.spi_speed_index.min(self.spi_speed_catalog().len() - 1)];
                    self.service.send(Command::SetSpiSpeed { speed });
                }
                self.spi_mode_supported = spi_mode_supported && self.transport_index == 6;
                if self.spi_mode_supported {
                    let active_index = spi_mode.map(SpiMode::selector_index);
                    if self.spi_mode_dirty {
                        if let Some(mode) = SpiMode::from_selector_index(self.spi_mode_index) {
                            if active_index == Some(mode.selector_index()) {
                                self.spi_mode_applied_index = mode.selector_index();
                                self.spi_mode_dirty = false;
                            } else {
                                self.service.send(Command::SetSpiMode { mode });
                            }
                        }
                    } else if let Some(active_index) = active_index {
                        self.spi_mode_index = active_index;
                        self.spi_mode_applied_index = active_index;
                    }
                } else {
                    self.spi_mode_applied_index = 0;
                }
                if self.transport_index == 7 {
                    self.xtw3_socket_state = None;
                    self.xtw3_mode_applied_index = 0;
                    if self.xtw3_mode_index != 0
                        && let Some(mode) = SocketMode::from_selector_index(self.xtw3_mode_index)
                    {
                        self.service.send(Command::SetXtw3Mode { mode });
                    }
                } else {
                    self.xtw3_socket_state = None;
                }
                if !was_firmware_updating {
                    self.maybe_start_auto_train();
                }
                if preserve_auto_probe {
                    self.auto_probe_step_success = Some(true);
                    self.auto_probe_advance_pending = true;
                }
            }
            Event::AutoProbeDevices { devices, total } => {
                if !self.auto_probe_active {
                    return;
                }
                self.auto_probe_total = total;
                if devices.is_empty() {
                    self.start_auto_probe_mock_fallback();
                    return;
                }
                self.auto_probe_single = devices.len() == 1;
                self.auto_probe_target_tab = if self.auto_probe_single {
                    self.active_tab
                } else {
                    0
                };
                self.auto_probe_queue = devices.into_iter().collect();
                self.advance_auto_probe();
            }
            Event::TabSwitched { tab, connected } => {
                let preserve_busy = self.auto_probe_active;
                self.switch_to_programmer_tab_ui(tab, connected, preserve_busy);
                if self.auto_probe_active {
                    if self.auto_probe_waiting_tab == Some(tab) {
                        self.auto_probe_waiting_tab = None;
                        self.start_auto_probe_candidate();
                    } else if self.auto_probe_finish_after_switch && self.active_tab == tab {
                        self.auto_probe_finish_after_switch = false;
                        self.complete_auto_probe();
                    }
                }
            }
            Event::Disconnected => {
                let preserve_auto_probe = self.auto_probe_active;
                self.mark_disconnected_ui(preserve_auto_probe);
                if preserve_auto_probe {
                    self.auto_probe_step_success = Some(false);
                    self.auto_probe_advance_pending = true;
                }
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
                let Some(index) = self.spi_speed_catalog().iter().position(|s| *s == speed) else {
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
            Event::SpiModeApplied { mode, ok } => {
                if self.transport_index != 6 {
                    return;
                }
                let selector = mode.selector_index();
                if ok {
                    self.spi_mode_applied_index = selector;
                    if self.spi_mode_index == selector {
                        self.spi_mode_dirty = false;
                    }
                } else if self.spi_mode_index == selector {
                    self.spi_mode_index = self.spi_mode_applied_index;
                    self.spi_mode_dirty = false;
                }
            }
            Event::SpiTrainingFinished { speed, read_boost } => {
                if let Some(index) = self.spi_speed_catalog().iter().position(|s| *s == speed) {
                    self.spi_speed_index = index;
                    self.spi_speed_applied_index = index;
                    self.spi_speed_dirty = false;
                }
                let read_boost = read_boost
                    && ((self.transport_index == 4 && self.xtw_channel_allows_boost())
                        || self.transport_index == 6);
                self.read_boost_enabled = read_boost;
                self.read_boost_applied = read_boost;
            }
            Event::SpeedIndexTrainingFinished { index } => {
                let index = usize::from(index).min(EZP_SPEED_LABELS.len() - 1);
                self.spi_speed_index = index;
                self.spi_speed_applied_index = index;
                self.spi_speed_dirty = false;
            }
            Event::SpiTrainingFailed => {
                if self.spi_auto_train {
                    self.spi_auto_train = false;
                    self.read_boost_enabled = false;
                    self.read_boost_applied = false;
                    self.write_boost_enabled = false;
                    self.write_boost_applied = false;
                    self.read_boost_risk = None;
                    self.push_log("自动训练未成功，已退出 Auto train 并恢复原 SPI 速率".into());
                }
            }
            Event::ReadBoostApplied { enabled, ok } => {
                if ok {
                    self.read_boost_applied = enabled;
                    self.read_boost_enabled = enabled;
                } else if self.read_boost_enabled == enabled {
                    self.read_boost_enabled = self.read_boost_applied;
                }
            }
            Event::WriteBoostApplied { enabled, ok } => {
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
                        self.read_boost_risk = None;
                    }
                }
            }
            Event::Xtw3ModeApplied { mode, state, ok } => {
                let selector = mode.selector_index();
                if !ok && self.xtw3_mode_index == selector {
                    self.xtw3_mode_index = self.xtw3_mode_applied_index;
                }
                if ok && self.transport_index == 7 {
                    self.xtw3_mode_index = selector;
                    self.xtw3_mode_applied_index = selector;
                    if state.is_some() {
                        self.xtw3_socket_state = state;
                    }
                }
            }
            Event::Xtw3SocketStatus { state } => {
                if self.transport_index == 7 {
                    self.xtw3_socket_state = Some(state);
                }
            }
            Event::XtwFirmwareUpdated { ok } => {
                self.firmware_updating = false;
                if ok && matches!(self.transport_index, 4 | 5) && self.spi_speed_dirty {
                    if self.transport_index == 4 && self.spi_auto_train {
                        self.spi_speed_dirty = false;
                        self.maybe_start_auto_train();
                    } else {
                        self.spi_speed_dirty = true;
                        if self.connected {
                            let speed = self.spi_speed_catalog()
                                [self.spi_speed_index.min(self.spi_speed_catalog().len() - 1)];
                            self.service.send(Command::SetSpiSpeed { speed });
                        }
                    }
                }
            }
            Event::Error { title, message } => {
                self.pending_load_jump = None;
                self.pending_hex_jump = None;
                self.hex_jump_timer = None;
                if self.auto_probe_active {
                    // Per-device failure: Worker already logged it; keep the
                    // sequential assignment running and wait for Disconnected.
                    self.security_loading = None;
                } else {
                    self.busy = false;
                    self.firmware_updating = false;
                    self.cancel_requested = false;
                    self.security_loading = None;
                    self.progress_read_active = false;
                    self.progress_write_active = false;
                    self.progress_status_word = "失败".into();
                    self.clear_pause_tracking();
                    windows_shell::clear_taskbar_progress(self.window_hwnd);
                    self.progress_text = format!("{title}: {message}");
                    self.show_info(&title, &message, InfoBarSeverity::Error);
                    self.update_output(title, message);
                }
            }
            Event::Log(line) => self.push_log(line),
            Event::Chips { items, total } => {
                let intent = self
                    .chip_searches
                    .pop_front()
                    .unwrap_or(ChipSearchIntent::Passive);
                self.chip_list_width = chip_candidate_list_width(&items);
                self.chips = items;
                self.chips_total = total;
                self.chip_list_window_start = 0;
                {
                    let mut bridge = self.chip_list_scroll_bridge.borrow_mut();
                    bridge.bounds = ChipWindowBounds::default();
                    bridge.last_first_row = 0;
                    bridge.pending = false;
                }
                self.chip_index = self
                    .selected_chip
                    .as_ref()
                    .and_then(|sel| self.chips.iter().position(|row| row.id == sel.id));
                match intent {
                    ChipSearchIntent::Passive => {}
                    ChipSearchIntent::Manual => {
                        if self.chips.len() == 1 {
                            let id = self.chips[0].id;
                            self.chip_index = Some(0);
                            self.set_chip_dropdown_open(false);
                            if self.selected_chip.as_ref().map(|row| row.id) != Some(id) {
                                self.service.send(Command::SelectChip(id));
                            }
                        } else if self.chips.len() > 1 {
                            // Open below the field and focus the list so Up/Down
                            // + Enter pick immediately, as the old ComboBox did.
                            self.chip_list_highlight = self
                                .chip_index
                                .filter(|index| *index < self.chips.len())
                                .or(Some(0));
                            self.chip_live_open = false;
                            self.chip_dropdown_open = true;
                            self.chip_list_focus_pending = true;
                            self.chip_list_focus_within = false;
                            self.chip_list_view_start = 0;
                            if let Some(index) = self.chip_list_highlight {
                                let start = self.chip_scroll_start_for(index);
                                self.scroll_chip_list_to(start);
                            }
                        }
                    }
                    ChipSearchIntent::Live => {
                        // A response that lands after the query dropped below
                        // the live-search threshold must not reopen the list.
                        if self.chips.is_empty()
                            || self.chip_query.trim().chars().count() < LIVE_CHIP_SEARCH_MIN_CHARS
                        {
                            self.set_chip_dropdown_open(false);
                        } else {
                            // Open (or refresh) below the field while the user
                            // types. Focus stays in the query box and a sole
                            // live match is not auto-selected.
                            self.chip_list_highlight = None;
                            self.chip_live_open = true;
                            self.chip_dropdown_open = true;
                            self.chip_list_focus_within = false;
                            self.scroll_chip_list_to(0);
                        }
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
                let chip_is_1v8 = chip.voltage == Voltage::V1_8;
                self.selected_chip = Some(chip);
                if chip_is_1v8 {
                    self.maybe_sync_1v8_profile_for_selected_chip();
                }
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
                // Clearing the chip selection never discards the read/write
                // buffers; a new chip selection applies the capacity rules.
                self.security_data.clear();
                self.security_loading = None;
                self.has_backup = false;
                self.set_range_fields(0, 0x100);
                self.hex_tab = HexTab::Main;
                self.clear_hex_selection();
                self.hex_window_start_row = 0;
                self.fill_dialog = None;
                self.save_range_dialog = None;
                self.load_at_offset_dialog = None;
                self.pattern_check_dialog = None;
                self.pattern_fill_dialog = None;
            }
            Event::BufferShrinkPrompt {
                channel,
                chip_name,
                old_size,
                new_size,
            } => {
                self.ensure_ui_channel(channel);
                if self.auto_probe_active {
                    // Keep the assignment sequence non-modal: preserve the
                    // leading part of the existing buffers and continue.
                    self.service
                        .send(Command::ResolveBufferShrink { keep_prefix: true });
                    self.push_log(format!(
                        "自动探测: 标签页 {} 检测到更小芯片 {} ({})，保留缓冲区前半部分",
                        self.active_tab + 1,
                        chip_name,
                        fmt_size(new_size)
                    ));
                } else {
                    self.buffer_shrink = Some(BufferShrinkState {
                        chip_name,
                        old_size,
                        new_size,
                    });
                }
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
            Event::PresenceProbe { present } => {
                if !self.batch_burn_enabled || !self.batch_probe_pending {
                    return;
                }
                self.batch_probe_pending = false;
                if present {
                    if !self.batch_cycle_active {
                        self.batch_cycle_active = true;
                        self.push_log("批量烧录: 检测到芯片，开始执行自动序列".into());
                        self.batch_auto_pending = true;
                        self.batch_auto_schedule = true;
                    }
                } else if self.batch_cycle_active {
                    self.batch_cycle_active = false;
                    self.batch_auto_pending = false;
                    self.batch_auto_timer = None;
                    self.push_log("批量烧录: 芯片已移除，等待放入下一颗芯片".into());
                }
            }
            Event::FuseRead { kind, data } => {
                let hex = format_hex_bytes(&data);
                match kind {
                    FuseKind::Fuse => {
                        self.ext_fuse_text = hex.clone();
                        self.ext_fuse_length_text = data.len().to_string();
                        self.ext_status = format!("读取熔丝完成: {hex}");
                    }
                    FuseKind::Lock => {
                        self.ext_lock_text = hex.clone();
                        self.ext_status = format!("读取加密位完成: {hex}");
                    }
                }
            }
            Event::ChipIdRead { data } => {
                let hex = format_hex_bytes(&data);
                let value = if data.len() >= 3 {
                    format!(" (ID = 0x{:02X}{:02X}{:02X})", data[0], data[1], data[2])
                } else {
                    String::new()
                };
                self.ext_status = format!("芯片 ID: {hex}{value}");
            }
            Event::I2cProbe { summary } => {
                self.update_output("I2C 探测", summary.clone());
                self.info = None;
            }
            Event::Buffer { channel, snapshot } => {
                self.ensure_ui_channel(channel);
                if self
                    .buffer_shrink
                    .as_ref()
                    .is_some_and(|shrink| snapshot.chip_size == shrink.new_size)
                {
                    self.buffer_shrink = None;
                }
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
                if let Some(offset) = self.pending_load_jump.take() {
                    self.pending_hex_jump = Some(offset);
                }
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
                self.clear_pause_tracking();
                self.start_overall_progress();
                self.progress_status_word = status_word_from_label(&label).to_string();
            }
            Event::WriteCompleted(notice) => {
                if self.auto_range.is_some() || self.auto_current.is_some() {
                    self.pending_auto_write_notice = Some(notice);
                } else {
                    self.notify_background_write(&notice, notice.elapsed_ms);
                }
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
                let io_kind = progress_io_kind(&phase, &message);
                if let Some(rate) = rate_bytes_per_sec.filter(|r| r.is_finite() && *r > 0.0) {
                    match io_kind {
                        Some(ProgressIoKind::Read) => self.progress_read_rate = Some(rate),
                        Some(ProgressIoKind::Write) => self.progress_write_rate = Some(rate),
                        None => {}
                    }
                }
                self.progress_read_active = io_kind == Some(ProgressIoKind::Read);
                self.progress_write_active = io_kind == Some(ProgressIoKind::Write);
                if let Some(word) = progress_status_word_for_phase(&phase, &message)
                    && !self.auto_probe_active
                {
                    if self.pause_pending {
                        // Keep showing 暂停中 while the in-flight command
                        // finishes, but remember the real phase word to
                        // restore if the pause times out.
                        if let Some(saved) = self.paused_status_word.as_mut() {
                            *saved = word.to_string();
                        }
                    } else if !self.operation_paused {
                        self.progress_status_word = word.to_string();
                    }
                }
                if chip_size > 0 {
                    self.progress_chip_size = Some(chip_size);
                }
                self.progress_offset = offset;
                self.progress_segment = segment;
                self.sync_taskbar_progress();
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
                self.progress_read_active = false;
                self.progress_write_active = false;
                self.progress_status_word = if ok { "完成" } else { "失败" }.into();
                self.clear_pause_tracking();
                windows_shell::clear_taskbar_progress(self.window_hwnd);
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
                self.update_output(title.clone(), lines.join("\n"));
                if let Some(action) = self.ext_pending_action.take() {
                    let label = action.label();
                    if ok {
                        self.ext_status = match action {
                            ExtActionKind::ReadFuse => {
                                format!("读取熔丝完成: {}", self.ext_fuse_text)
                            }
                            ExtActionKind::ReadLock => {
                                format!("读取加密位完成: {}", self.ext_lock_text)
                            }
                            ExtActionKind::ReadChipId => self.ext_status.clone(),
                            ExtActionKind::WriteSn => "序列号写入完成".into(),
                            ExtActionKind::WriteFuse => "熔丝写入完成".into(),
                            ExtActionKind::WriteLock => "加密位写入完成".into(),
                        };
                    } else {
                        let message = error.clone().unwrap_or_else(|| title.clone());
                        self.ext_status = format!("{label}失败: {message}");
                    }
                }
                let finished_auto_step = self.auto_current.take();
                if finished_auto_step == Some(AutoStep::Verify)
                    && let Some(notice) = self.pending_auto_write_notice.as_mut()
                {
                    notice.verify_pass = Some(ok);
                    if !ok {
                        notice.ok = false;
                    }
                }
                if ok
                    && self.auto_range.is_some()
                    && finished_auto_step == Some(AutoStep::SerialNumber)
                {
                    self.advance_auto_serial_number();
                }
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
                        self.auto_current = None;
                        self.flush_pending_auto_write_notice();
                        self.push_log("自动操作已中止".to_string());
                        if self.batch_burn_enabled && self.batch_cycle_active {
                            self.push_log("批量烧录: 本轮失败，等待取出并更换芯片".into());
                        }
                    }
                } else if self.auto_range.take().is_some() {
                    self.flush_pending_auto_write_notice();
                    if ok {
                        self.push_log("自动操作完成".to_string());
                        if self.batch_burn_enabled && self.batch_cycle_active {
                            self.push_log("批量烧录: 本轮烧录完成，等待取出并更换芯片".into());
                        }
                    } else {
                        self.push_log("自动操作已中止".to_string());
                        if self.batch_burn_enabled && self.batch_cycle_active {
                            self.push_log("批量烧录: 本轮失败，等待取出并更换芯片".into());
                        }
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
                self.progress_read_active = false;
                self.progress_write_active = false;
                self.progress_status_word = "完成".into();
                self.clear_pause_tracking();
                windows_shell::clear_taskbar_progress(self.window_hwnd);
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
        let chip_list_focus = ElementRef::<Button>::new();
        let chip_list_scroll = ElementRef::<ScrollView>::new();
        let chip_list_sender = context.sender();
        let chip_list_scroll_bridge = Rc::new(RefCell::new(ChipScrollBridge::default()));
        let observer_chip_bridge = Rc::clone(&chip_list_scroll_bridge);
        let chip_list_scroll_obs = chip_list_scroll.observe_view(move |metrics| {
            let mut bridge = observer_chip_bridge.borrow_mut();
            let bounds = bridge.bounds;
            if bounds.total_rows == 0 {
                return;
            }
            let first = chip_visible_row_span(metrics).0.min(bounds.total_rows - 1);
            if bridge.pending {
                return;
            }
            let viewport_changed = first != bridge.last_first_row;
            if !bounds.needs_shift(metrics) && !viewport_changed {
                return;
            }
            bridge.last_first_row = first;
            bridge.pending = true;
            drop(bridge);
            let _ = chip_list_sender.send(Message::ChipListScroll);
        });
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
            programmer_tabs: std::array::from_fn(|_| ProgrammerTabUiState::default()),
            active_tab: 0,
            tab_switch_pending: None,
            auto_probe_active: false,
            auto_probe_queue: VecDeque::new(),
            auto_probe_total: 0,
            auto_probe_single: false,
            auto_probe_target_tab: 0,
            auto_probe_successes: 0,
            auto_probe_step_success: None,
            auto_probe_advance_pending: false,
            auto_probe_waiting_tab: None,
            auto_probe_finish_after_switch: false,
            auto_probe_current_summary: String::new(),
            auto_probe_assignments: Vec::new(),
            startup_auto_probe_pending: true,
            connected: false,
            connection_summary: "未连接".into(),
            transport_index: 0,
            profile_index: 0,
            spi_speed_index: 0,
            spi_speed_applied_index: 0,
            spi_speed_dirty: false,
            spi_speed_step_count: SpiSpeed::XTW5_UNIVERSAL_STEPS,
            spi_auto_train: false,
            spi_mode_index: 0,
            spi_mode_applied_index: 0,
            spi_mode_dirty: false,
            spi_mode_supported: false,
            channel_supported: false,
            channel_index: 0,
            channel_applied_index: 0,
            channel_active: None,
            channel_available: [false; 2],
            xtw3_mode_index: 0,
            xtw3_mode_applied_index: 0,
            xtw3_socket_state: None,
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
            chip_searches: VecDeque::from([ChipSearchIntent::Passive]),
            chip_dropdown_open: false,
            chip_list_highlight: None,
            chip_list_view_start: 0,
            chip_list_focus_within: false,
            chip_list_focus,
            chip_list_scroll,
            chip_list_window_start: 0,
            chip_list_width: 0.0,
            chip_list_scroll_bridge,
            _chip_list_scroll_obs: chip_list_scroll_obs,
            chip_list_focus_pending: false,
            chip_list_focus_timer: None,
            chip_search_timer: None,
            chip_live_open: false,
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
            pending_load_jump: None,
            pending_hex_jump: None,
            hex_jump_timer: None,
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
            progress_read_rate: None,
            progress_write_rate: None,
            progress_read_active: false,
            progress_write_active: false,
            progress_status_word: "就绪".into(),
            operation_paused: false,
            pause_pending: false,
            pause_requested_at: None,
            pause_poll_timer: None,
            paused_status_word: None,
            progress_offset: None,
            progress_segment: None,
            progress_chip_size: None,
            info: None,
            pending_confirm: None,
            pending_save_range: None,
            pending_save_source: None,
            pending_save_full_length: false,
            confirm: None,
            xtw_firmware_confirm: None,
            xtw3_firmware_confirm: None,
            read_boost_risk: None,
            spi_mode3_warning: None,
            fill_dialog: None,
            save_range_dialog: None,
            load_at_offset_dialog: None,
            pattern_check_dialog: None,
            pattern_fill_dialog: None,
            buffer_shrink: None,
            ch341a_1v8_warning: None,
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
            ext_dialog_open: false,
            ext_sn_offset_text: "0".into(),
            ext_sn_value_text: "1".into(),
            ext_sn_decrement: false,
            ext_fuse_length_text: "1".into(),
            ext_fuse_text: String::new(),
            ext_lock_text: String::new(),
            ext_status: String::new(),
            ext_pending_action: None,
            auto_panel_open: false,
            auto_id_check: true,
            auto_sn_check: false,
            auto_erase: true,
            auto_blank_check: true,
            auto_write: true,
            auto_verify: true,
            auto_fuse_lock: false,
            auto_queue: VecDeque::new(),
            auto_range: None,
            auto_current: None,
            pending_auto_write_notice: None,
            auto_started_at: None,
            batch_burn_enabled: false,
            batch_cycle_active: false,
            batch_probe_pending: false,
            batch_auto_pending: false,
            batch_auto_schedule: false,
            batch_poll_timer: None,
            batch_auto_timer: None,
        }
    }

    fn update(&mut self, message: Message, context: &ComponentContext<Self>) {
        match message {
            Message::Service(event) => {
                let initial_chips = matches!(event, Event::Chips { .. });
                self.on_event(event);
                if self.batch_auto_schedule {
                    self.batch_auto_schedule = false;
                    self.batch_auto_timer =
                        Some(context.set_timeout(BATCH_AUTO_START_DELAY, Message::BatchAutoStart));
                }
                if self.auto_probe_advance_pending {
                    self.auto_probe_advance_pending = false;
                    self.complete_auto_probe_attempt();
                }
                if self.startup_auto_probe_pending && initial_chips {
                    self.startup_auto_probe_pending = false;
                    if !self.busy && !self.auto_probe_active && self.chip_searches.is_empty() {
                        self.begin_auto_probe();
                    }
                }
                if self.chip_list_focus_pending && self.chip_list_focus_timer.is_none() {
                    // The row reference binds in the render that follows this
                    // update; focus it once that render has been applied.
                    self.chip_list_focus_timer =
                        Some(context.set_timeout(CHIP_LIST_FOCUS_DELAY, Message::FocusChipRow));
                }
                if self.pending_hex_jump.is_some() && self.hex_jump_timer.is_none() {
                    // The updated buffer render binds the current ScrollView
                    // before the deferred jump is dispatched.
                    self.hex_jump_timer =
                        Some(context.set_timeout(HEX_JUMP_DELAY, Message::ApplyDeferredHexJump));
                }
            }
            Message::TabSelected(index) => {
                let index = index.min(PROGRAMMER_TAB_COUNT - 1);
                if index == self.active_tab || !self.can_switch_programmer_tabs() {
                    return;
                }
                self.chip_search_timer = None;
                self.tab_switch_pending = Some(index);
                self.service.send(Command::SwitchTab { tab: index });
            }
            Message::TransportChanged(Some(index)) => {
                let previous = self.transport_index;
                self.stop_batch_burn("切换接口");
                self.transport_index = index.min(9);
                self.reset_spi_speed_for_transport(previous, self.transport_index);
                self.reset_spi_mode_for_transport(previous, self.transport_index);
                if self.transport_index == 9 {
                    self.service.send(Command::SetSpeedIndex {
                        index: self.spi_speed_index as u8,
                    });
                }
                self.read_boost_risk = None;
                self.spi_mode3_warning = None;
                self.ch341a_1v8_warning = None;
                self.profile_index = 0;
                self.devices.clear();
                self.device_index = Some(0);
                if let Some(backend) = transport_backend(self.transport_index) {
                    self.service.send(Command::RefreshDevices { backend });
                }
            }
            Message::ProfileChanged(Some(index)) => {
                let profiles = profiles_for_transport(self.transport_index);
                if let Some(profile) = profiles.get(index) {
                    let needs_1v8_warning =
                        profile_requires_1v8_warning(self.transport_index, profile.id);
                    if needs_1v8_warning && self.profile_index != index {
                        self.ch341a_1v8_warning = Some(index);
                    } else {
                        self.profile_index = index;
                    }
                }
            }
            Message::Ch341a1v8WarningClosed(result) => {
                if let Some(index) = self.ch341a_1v8_warning.take()
                    && result == ContentDialogResult::Primary
                    && index < profiles_for_transport(self.transport_index).len()
                {
                    self.profile_index = index;
                }
            }
            Message::SpiSpeedChanged(Some(ui_index)) => {
                if self.busy || !matches!(self.transport_index, 4..=6) {
                    return;
                }
                if ui_index == 0 {
                    self.select_spi_auto_train();
                    return;
                }
                let index = ui_index - 1;
                if index >= self.spi_speed_catalog().len() {
                    return;
                }
                if matches!(self.transport_index, 4 | 6)
                    && index != self.spi_speed_index
                    && self.is_read_boost_risk_combo(index, self.read_boost_enabled)
                {
                    self.spi_auto_train = false;
                    self.read_boost_risk = Some(ReadBoostRiskAction::SelectSpiSpeed(index));
                } else {
                    self.spi_auto_train = false;
                    self.apply_spi_speed_selection(index);
                }
            }
            Message::SpiSpeedChanged(None) => {}
            Message::SpiModeChanged(Some(index)) => {
                if self.transport_index != 6 || self.busy {
                    return;
                }
                let Some(mode) = SpiMode::from_selector_index(index) else {
                    return;
                };
                if self.connected && !self.spi_mode_supported {
                    self.spi_mode_index = self.spi_mode_applied_index;
                    self.push_log("当前连接不支持 CH347 SPI 模式选择".into());
                    return;
                }
                if mode == SpiMode::Mode3 {
                    self.spi_mode3_warning = Some(index);
                    return;
                }
                self.apply_spi_mode_selection(mode);
            }
            Message::SpiModeChanged(None) => {}
            Message::SpiMode3WarningClosed(result) => {
                let Some(index) = self.spi_mode3_warning.take() else {
                    return;
                };
                if result == ContentDialogResult::Primary
                    && self.transport_index == 6
                    && !self.busy
                    && let Some(mode) = SpiMode::from_selector_index(index)
                {
                    if self.connected && !self.spi_mode_supported {
                        self.spi_mode_index = self.spi_mode_applied_index;
                        self.push_log("当前连接不支持 CH347 SPI 模式选择".into());
                    } else {
                        self.apply_spi_mode_selection(mode);
                    }
                }
            }
            Message::ProgrammerSpeedChanged(Some(index)) => {
                if self.busy || self.transport_index != 9 {
                    return;
                }
                let Some(index) = ezp_speed_index_from_selector(index) else {
                    self.select_spi_auto_train();
                    return;
                };
                self.spi_speed_index = index;
                self.spi_speed_applied_index = index;
                self.spi_speed_dirty = false;
                self.spi_auto_train = false;
                self.service
                    .send(Command::SetSpeedIndex { index: index as u8 });
            }
            Message::ProgrammerSpeedChanged(None) => {}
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
            Message::Xtw3ModeChanged(Some(ui_index)) => {
                if self.transport_index != 7 || self.busy {
                    return;
                }
                let Some(mode) = SocketMode::from_selector_index(ui_index) else {
                    return;
                };
                self.xtw3_mode_index = ui_index;
                if self.connected {
                    self.push_log(format!("正在切换 XTW-3 烧录模式: {}", mode.label()));
                    self.service.send(Command::SetXtw3Mode { mode });
                } else {
                    self.push_log(format!(
                        "已选择 XTW-3 烧录模式 {}，连接后应用",
                        mode.label()
                    ));
                }
            }
            Message::Xtw3ModeChanged(None) => {}
            Message::RefreshXtw3Sockets => {
                if self.transport_index != 7 || self.busy || !self.connected {
                    return;
                }
                self.push_log("XTW-3 通道检测: 正在查询 0x38 双通道状态".into());
                self.service.send(Command::RefreshXtw3Sockets);
            }
            Message::RefreshXtw5Channels => {
                if self.transport_index != 4 || self.busy || !self.connected {
                    return;
                }
                self.push_log("XTW-5 通道检测: 正在查询 0x38 双通道状态".into());
                self.service.send(Command::RefreshXtw5Channels);
            }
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
            Message::TrainSpi => {
                if !matches!(self.transport_index, 4..=6 | 9) || self.busy {
                    return;
                }
                self.select_spi_auto_train();
            }
            Message::ReadBoostChanged(Some(enabled)) => {
                if !matches!(self.transport_index, 4 | 6) || self.busy || self.spi_auto_train {
                    return;
                }
                if self.transport_index == 4 {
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
                } else if self.connected && !self.read_boost_supported {
                    self.read_boost_enabled = false;
                    self.push_log("当前 CH347 后端不支持读取翻倍".into());
                    return;
                }
                if enabled
                    && !self.read_boost_enabled
                    && self.is_read_boost_risk_combo(self.spi_speed_index, true)
                {
                    self.read_boost_risk = Some(ReadBoostRiskAction::EnableReadBoost);
                    return;
                }
                self.apply_read_boost_selection(enabled);
            }
            Message::ReadBoostChanged(None) => {}
            Message::WriteBoostChanged(Some(enabled)) => {
                if !matches!(self.transport_index, 4 | 6) || self.busy || self.spi_auto_train {
                    return;
                }
                if self.transport_index == 4 {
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
                } else if self.connected && !self.write_boost_supported {
                    self.write_boost_enabled = false;
                    self.push_log("当前 CH347 后端不支持写入翻倍".into());
                    return;
                }
                self.write_boost_enabled = enabled;
                if self.connected {
                    self.service.send(Command::SetWriteBoost { enabled });
                } else {
                    let label = if self.transport_index == 6 {
                        "CH347"
                    } else {
                        "XTW-5"
                    };
                    self.push_log(format!(
                        "已选择 {label} 写入翻倍{}，连接后应用",
                        if enabled { "开启" } else { "关闭" }
                    ));
                }
            }
            Message::WriteBoostChanged(None) => {}
            Message::PickXtwFirmware => {
                if self.busy {
                    return;
                }
                match self.transport_index {
                    4 => {
                        let _ = OpenFilePicker::new()
                            .title(i18n::tr("选择 XTW-5 固件更新包 (.iap)"))
                            .filter_extensions(i18n::tr("XTW-5 固件包"), ["iap"])
                            .request(context, |result| {
                                Message::XtwFirmwarePicked(result.map_err(|e| e.to_string()))
                            });
                    }
                    7 => {
                        let _ = OpenFilePicker::new()
                            .title(i18n::tr("选择 XTW-3 固件更新包 (.iap)"))
                            .filter_extensions(i18n::tr("XTW-3 固件包"), ["iap"])
                            .request(context, |result| {
                                Message::XtwFirmwarePicked(result.map_err(|e| e.to_string()))
                            });
                    }
                    _ => {}
                }
            }
            Message::XtwFirmwarePicked(Ok(Some(path))) => {
                if self.busy {
                    return;
                }
                let is_iap = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("iap"));
                if !is_iap {
                    self.push_log(format!(
                        "固件更新文件必须使用 .iap 扩展名: {}",
                        path.display()
                    ));
                    return;
                }
                match self.transport_index {
                    4 => self.xtw_firmware_confirm = Some(path),
                    7 => self.xtw3_firmware_confirm = Some(path),
                    _ => {}
                }
            }
            Message::XtwFirmwarePicked(Ok(None)) => match self.transport_index {
                4 => self.push_log("已取消选择 XTW-5 固件包".into()),
                7 => self.push_log("已取消选择 XTW-3 固件包".into()),
                _ => {}
            },
            Message::XtwFirmwarePicked(Err(err)) => {
                self.local_error("文件对话框失败", &err);
            }
            Message::ReadBoostRiskClosed(result) => {
                let Some(action) = self.read_boost_risk.take() else {
                    return;
                };
                let risk_accepted_log = if self.transport_index == 6 {
                    "已接受 CH347 60 MHz 读取风险；读取阶段将使用翻倍时钟（建议先运行自动训练验证）"
                } else {
                    "已接受 36 MHz 读取风险；主机会在读取时自动校准并补偿 1-bit 对齐"
                };
                if result == ContentDialogResult::Primary {
                    match action {
                        ReadBoostRiskAction::EnableReadBoost => {
                            let allowed = match self.transport_index {
                                4 => {
                                    !self.busy
                                        && self.xtw_channel_allows_boost()
                                        && (!self.connected || self.read_boost_supported)
                                }
                                6 => !self.busy && (!self.connected || self.read_boost_supported),
                                _ => false,
                            };
                            if allowed {
                                self.apply_read_boost_selection(true);
                                self.push_log(risk_accepted_log.into());
                            } else {
                                let label = if self.transport_index == 6 {
                                    "CH347"
                                } else {
                                    "XTW-5"
                                };
                                self.push_log(format!(
                                    "已取消开启 {label} 读取翻倍：当前状态已变化"
                                ));
                            }
                        }
                        ReadBoostRiskAction::SelectSpiSpeed(index) => {
                            let allowed = match self.transport_index {
                                4 => index < self.spi_speed_step_count,
                                6 => index < SpiSpeed::CH347_STEPS.len(),
                                _ => false,
                            };
                            if allowed {
                                self.apply_spi_speed_selection(index);
                                self.push_log(risk_accepted_log.into());
                            }
                        }
                    }
                } else {
                    match action {
                        ReadBoostRiskAction::EnableReadBoost => {
                            let label = if self.transport_index == 6 {
                                "CH347"
                            } else {
                                "XTW-5"
                            };
                            self.push_log(format!("已取消开启 {label} 读取翻倍"));
                        }
                        ReadBoostRiskAction::SelectSpiSpeed(_) => {
                            let speed = if self.transport_index == 6 {
                                "30 MHz"
                            } else {
                                "18 MHz"
                            };
                            self.push_log(format!("已取消切换到 {speed}（保持原 SPI 速率）"));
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
            Message::Xtw3FirmwareConfirmClosed(result) => {
                let Some(path) = self.xtw3_firmware_confirm.take() else {
                    return;
                };
                if result == ContentDialogResult::Primary {
                    if self.busy || self.transport_index != 7 {
                        return;
                    }
                    self.firmware_updating = true;
                    self.start_busy("XTW-3 固件更新");
                    self.push_log(format!("XTW-3 固件更新: {}", path.display()));
                    self.service.send(Command::FlashXtw3Firmware { path });
                } else {
                    self.push_log("已取消 XTW-3 固件更新".into());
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
                self.startup_auto_probe_pending = false;
                self.begin_auto_probe();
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
                    device_id: None,
                });
            }
            Message::Disconnect => {
                if self.busy || !self.connected {
                    return;
                }
                self.service.send(Command::Disconnect);
            }
            Message::ChipQueryChanged(query) => {
                self.chip_query = query;
                self.chip_list_focus_within = false;
                self.chip_list_focus_pending = false;
                self.chip_list_focus_timer = None;
                // A changed query invalidates any highlighted row from the
                // previous result set; Enter must never pick a stale item.
                self.chip_list_highlight = None;
                // Any scheduled live search is replaced by this keystroke.
                self.chip_search_timer = None;
                if self.chip_query.trim().chars().count() >= LIVE_CHIP_SEARCH_MIN_CHARS {
                    self.chip_search_timer = Some(
                        context.set_timeout(LIVE_CHIP_SEARCH_DEBOUNCE, Message::LiveChipSearch),
                    );
                } else if self.chip_live_open {
                    // Below 3 characters: stop live searching and close a list
                    // that live search opened. A list opened by 查找/Enter stays.
                    self.set_chip_dropdown_open(false);
                }
            }
            Message::LiveChipSearch => {
                self.chip_search_timer = None;
                if !self.busy
                    && self.tab_switch_pending.is_none()
                    && self.chip_query.trim().chars().count() >= LIVE_CHIP_SEARCH_MIN_CHARS
                {
                    self.request_chip_search(ChipSearchIntent::Live);
                }
            }
            Message::FocusChipRow => {
                self.chip_list_focus_timer = None;
                if self.chip_list_focus_pending {
                    self.chip_list_focus_pending = false;
                    if self.chip_dropdown_open {
                        let _ = self.chip_list_focus.request_focus();
                        self.chip_list_focus_within = true;
                    }
                }
            }
            Message::ChipDropdownClicked => {
                if self.chips.is_empty() {
                    return;
                }
                if self.chip_dropdown_open {
                    // WinUI only shows on click; a second click closes it here.
                    self.set_chip_dropdown_open(false);
                } else {
                    self.chip_list_highlight = self
                        .chip_index
                        .filter(|index| *index < self.chips.len())
                        .or(Some(0));
                    self.chip_live_open = false;
                    self.chip_list_focus_within = false;
                    self.chip_dropdown_open = true;
                    self.chip_list_view_start = 0;
                    let start = self
                        .chip_list_highlight
                        .map(|index| self.chip_scroll_start_for(index))
                        .unwrap_or(0);
                    self.scroll_chip_list_to(start);
                }
            }
            Message::ChipListClosed => self.set_chip_dropdown_open(false),
            Message::ChipListKey(key) => match key {
                VirtualKey::DOWN | VirtualKey::UP
                    if self.chip_dropdown_open && !self.chips.is_empty() =>
                {
                    let last = self.chips.len() - 1;
                    let next = match (key, self.chip_list_highlight) {
                        (VirtualKey::DOWN, Some(index)) => (index + 1).min(last),
                        (VirtualKey::DOWN, None) => 0,
                        (VirtualKey::UP, Some(index)) => index.saturating_sub(1),
                        (VirtualKey::UP, None) => last,
                        _ => 0,
                    };
                    self.chip_list_highlight = Some(next);
                    let start = self.chip_scroll_start_for(next);
                    self.scroll_chip_list_to(start);
                    if self.chip_list_focus_within && self.chip_list_focus_timer.is_none() {
                        self.chip_list_focus_pending = true;
                        self.chip_list_focus_timer =
                            Some(context.set_timeout(CHIP_LIST_FOCUS_DELAY, Message::FocusChipRow));
                    }
                }
                VirtualKey::ESCAPE if self.chip_dropdown_open => {
                    self.set_chip_dropdown_open(false);
                }
                _ => {}
            },
            Message::ChipEnter => {
                if self.chip_dropdown_open && !self.chips.is_empty() {
                    if self.chip_list_focus_within {
                        // Focus is in the candidate list: Enter confirms the
                        // highlighted row.
                        if let Some(index) = self.chip_list_highlight {
                            self.pick_chip_candidate(index.min(self.chips.len() - 1));
                        }
                    } else {
                        // Focus is still in the query box (live search) or on
                        // the dropdown: the first Enter enters candidate
                        // navigation mode and moves focus to the highlighted
                        // (or first/selected) row; a second Enter selects it.
                        let index = self
                            .chip_list_highlight
                            .filter(|index| *index < self.chips.len())
                            .or_else(|| self.chip_index.filter(|index| *index < self.chips.len()))
                            .unwrap_or(0);
                        self.chip_list_highlight = Some(index);
                        self.chip_live_open = false;
                        self.chip_list_focus_within = false;
                        let start = self.chip_scroll_start_for(index);
                        self.scroll_chip_list_to(start);
                        if self.chip_list_focus_timer.is_none() {
                            self.chip_list_focus_pending = true;
                            self.chip_list_focus_timer = Some(
                                context.set_timeout(CHIP_LIST_FOCUS_DELAY, Message::FocusChipRow),
                            );
                        }
                    }
                } else if !self.busy {
                    // 查找/Enter flow with no open list: search, auto-select a
                    // sole match, otherwise open the list with focus in it.
                    self.chip_search_timer = None;
                    self.set_chip_dropdown_open(false);
                    self.request_chip_search(ChipSearchIntent::Manual);
                }
            }
            Message::ToggleSourceDetails => {
                if self.selected_chip.is_some() {
                    self.source_details_open = !self.source_details_open;
                }
            }
            Message::FamilyChanged(Some(index)) => {
                self.family_index = index.min(8);
                self.chip_search_timer = None;
                self.set_chip_dropdown_open(false);
                self.request_chip_search(ChipSearchIntent::Passive);
            }
            Message::SearchChips => {
                self.chip_search_timer = None;
                self.set_chip_dropdown_open(false);
                self.request_chip_search(ChipSearchIntent::Manual);
            }
            Message::ChipPicked(Some(index)) => self.pick_chip_candidate(index),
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
            Message::ApplyDeferredHexJump => {
                self.hex_jump_timer = None;
                if let Some(offset) = self.pending_hex_jump.take() {
                    self.jump_hex_to_offset(offset);
                }
            }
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
                let range = match self.selected_buffer_selection_range() {
                    Some(range) => Ok(range),
                    None => self.parsed_range(),
                };
                match range {
                    Ok(range) => {
                        self.start_busy("查空");
                        self.service.send(Command::BlankCheck { range });
                    }
                    Err(err) => self.local_error("范围无效", &err),
                }
            }
            Message::OpenPatternCheck => self.open_pattern_check_dialog(),
            Message::PatternRangeFieldChanged(field, text) => {
                self.pattern_check_field_changed(field, text)
            }
            Message::TogglePatternRangeMode => self.toggle_pattern_check_mode(),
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
            Message::OpenPatternFill => self.open_pattern_fill_dialog(),
            Message::PatternFillFieldChanged(field, text) => {
                self.pattern_fill_field_changed(field, text)
            }
            Message::TogglePatternFillMode => self.toggle_pattern_fill_mode(),
            Message::PatternFillDialogClosed(result) => self.pattern_fill_dialog_closed(result),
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
                    .filter_extensions(i18n::tr("固件 / 镜像 / 编程文件"), LOAD_FILE_EXTENSIONS)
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
                if self.ext_dialog_open {
                    self.ext_status = format!("文件加载已提交到地址 0x{offset:X}");
                }
                self.focus_buffer_view(BufferView::Write);
                self.service.send(Command::LoadFile { path, offset });
            }
            Message::LoadFilePicked(Ok(None)) => {
                if self.ext_dialog_open {
                    self.ext_status = "已取消加载文件".into();
                }
                self.push_log("已取消选择文件".into());
            }
            Message::LoadFilePicked(Err(err)) => {
                if self.ext_dialog_open {
                    self.ext_status = format!("文件对话框失败: {err}");
                }
                self.local_error("文件对话框失败", &err);
            }
            Message::PickLoadFileAtOffset => {
                if self.buffer.is_none() || self.busy {
                    return;
                }
                let _ = OpenFilePicker::new()
                    .title(i18n::tr("打开到指定offset"))
                    .filter_extensions(i18n::tr("固件 / 镜像 / 编程文件"), LOAD_FILE_EXTENSIONS)
                    .filter_all()
                    .request(context, |result| {
                        Message::LoadFileAtOffsetPicked(result.map_err(|e| e.to_string()))
                    });
            }
            Message::LoadFileAtOffsetPicked(Ok(Some(path))) => {
                if self.buffer.is_none() || self.busy {
                    return;
                }
                match read_image_file(&path) {
                    Ok(file) => {
                        let span_len = file.span_len();
                        if span_len == 0 {
                            self.local_error("加载文件失败", "文件不包含数据");
                            return;
                        }
                        let data_bytes = file.data_bytes();
                        let segment_count = file.segment_count();
                        let addressed = matches!(file, ImageFile::Addressed(_));
                        let offset_text = parse_num(self.range_start_text())
                            .map(|offset| format!("0x{offset:X}"))
                            .unwrap_or_else(|_| "0x0".into());
                        let file_name = path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        self.load_at_offset_dialog = Some(LoadAtOffsetDialogState {
                            path,
                            file_name,
                            data_bytes,
                            span_len,
                            segment_count,
                            addressed,
                            offset_text,
                            insert: false,
                        });
                    }
                    Err(err) => self.local_error("加载文件失败", &err.to_string()),
                }
            }
            Message::LoadFileAtOffsetPicked(Ok(None)) => {
                self.push_log("已取消选择文件".into());
            }
            Message::LoadFileAtOffsetPicked(Err(err)) => {
                self.local_error("文件对话框失败", &err);
            }
            Message::LoadAtOffsetChanged(text) => {
                if let Some(state) = self.load_at_offset_dialog.as_mut() {
                    state.offset_text = text;
                }
            }
            Message::LoadAtOffsetModeChanged(insert) => {
                if let Some(state) = self.load_at_offset_dialog.as_mut() {
                    state.insert = insert;
                }
            }
            Message::LoadAtOffsetDialogClosed(result) => {
                self.load_at_offset_dialog_closed(result);
            }
            Message::PickSaveFile => {
                if self.buffer.is_none() || self.busy {
                    return;
                }
                match self.parsed_range() {
                    Ok(range) => {
                        self.pending_save_range = Some(range);
                        self.pending_save_source = Some(match self.buffer_view {
                            BufferView::Read => BufferSource::Read,
                            BufferView::Write => BufferSource::Write,
                        });
                        self.pending_save_full_length = false;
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
            Message::OpenSaveRangeDialog => self.open_save_range_dialog(),
            Message::SaveRangeFieldChanged(field, text) => {
                self.save_range_field_changed(field, text)
            }
            Message::SaveRangeSourceChanged(source) => {
                if let Some(state) = self.save_range_dialog.as_mut() {
                    state.source = source;
                }
            }
            Message::ToggleSaveRangeMode => self.toggle_save_range_mode(),
            Message::SaveRangeFullLengthChanged(checked) => {
                if let Some(state) = self.save_range_dialog.as_mut() {
                    state.full_length_ff = checked.unwrap_or(false);
                }
            }
            Message::SaveRangeDialogClosed(result) => {
                self.save_range_dialog_closed(result, context)
            }
            Message::SaveFilePicked(Ok(Some(path))) => {
                if let Some(range) = self.pending_save_range.take() {
                    // An explicit .hex/.ihex extension selects Intel HEX;
                    // windows-pickers only returns the path, not the filter.
                    let source =
                        self.pending_save_source
                            .take()
                            .unwrap_or(match self.buffer_view {
                                BufferView::Read => BufferSource::Read,
                                BufferView::Write => BufferSource::Write,
                            });
                    let full_length_ff = std::mem::take(&mut self.pending_save_full_length);
                    self.service.send(Command::SaveFile {
                        path,
                        range,
                        source,
                        full_length_ff,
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
                self.pending_save_source = None;
                self.pending_save_full_length = false;
                self.push_log("已取消保存文件".into());
            }
            Message::SaveFilePicked(Err(err)) => {
                self.pending_save_range = None;
                self.pending_save_source = None;
                self.pending_save_full_length = false;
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
            Message::RequestErase => self.request_erase(false),
            Message::RequestEraseSkipBlank => self.request_erase(true),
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
                            self.start_busy(if confirm.skip_blank {
                                "跳空擦除"
                            } else {
                                "擦除"
                            });
                            self.service.send(Command::Erase {
                                range: confirm.range,
                                verify: confirm.verify,
                                preserve_outside: confirm.preserve_outside,
                                skip_blank: confirm.skip_blank,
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
                self.sync_taskbar_progress();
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
            Message::FillModeChanged(mode) => self.set_fill_mode(mode),
            Message::FillWordChanged(text) => {
                if let Some(state) = self.fill_dialog.as_mut() {
                    state.word_text = text;
                }
            }
            Message::ToggleFillRangeMode => self.toggle_fill_range_mode(),
            Message::FillDialogClosed(result) => self.fill_dialog_closed(result),
            Message::OpenExtDialog => {
                if self.transport_index == 9 && !self.busy && self.tab_switch_pending.is_none() {
                    self.ext_dialog_open = true;
                }
            }
            Message::ExtDialogClosed => {
                self.ext_dialog_open = false;
                self.ext_pending_action = None;
            }
            Message::ExtSnOffsetChanged(text) => self.ext_sn_offset_text = text,
            Message::ExtSnValueChanged(text) => self.ext_sn_value_text = text,
            Message::ExtSnModeToggled => self.ext_sn_decrement = !self.ext_sn_decrement,
            Message::ExtWriteSn => {
                if self.busy {
                    return;
                }
                let (offset, value) = match self.ext_serial_fields() {
                    Ok(fields) => fields,
                    Err(err) => {
                        self.ext_status = format!("序列号设置无效: {err}");
                        self.local_error("写入序列号失败", &err);
                        return;
                    }
                };
                if self.selected_chip.is_none() || self.buffer.is_none() {
                    self.ext_status = "尚未选择芯片或缓冲区不可用".into();
                    return;
                }
                self.ext_pending_action = Some(ExtActionKind::WriteSn);
                self.ext_status = format!("正在写入序列号 {value} @ 0x{offset:X}…");
                self.start_busy("写入序列号");
                self.service
                    .send(Command::WriteSerialNumber { offset, value });
            }
            Message::ExtLoadFile => {
                if self.busy {
                    return;
                }
                if self.buffer.is_none() {
                    self.ext_status = "缓冲区不可用".into();
                    return;
                }
                let offset = match parse_num(&self.ext_sn_offset_text) {
                    Ok(offset) => offset,
                    Err(err) => {
                        self.ext_status = format!("文件填充地址无效: {err}");
                        self.local_error("加载文件失败", &err);
                        return;
                    }
                };
                let length = self
                    .selected_chip
                    .as_ref()
                    .map(|chip| chip.size.saturating_sub(offset))
                    .filter(|&remaining| remaining > 0)
                    .unwrap_or(0x100)
                    .max(1);
                self.set_range_fields(offset, length);
                self.ext_status = format!("选择文件并加载到地址 0x{offset:X}…");
                let _ = OpenFilePicker::new()
                    .title(i18n::tr("加载文件到写入缓冲"))
                    .filter_extensions(i18n::tr("固件 / 镜像 / 编程文件"), LOAD_FILE_EXTENSIONS)
                    .filter_all()
                    .request(context, |result| {
                        Message::LoadFilePicked(result.map_err(|e| e.to_string()))
                    });
            }
            Message::ExtFuseLengthChanged(text) => self.ext_fuse_length_text = text,
            Message::ExtFuseTextChanged(text) => self.ext_fuse_text = text,
            Message::ExtLockTextChanged(text) => self.ext_lock_text = text,
            Message::ExtFuseDefault => {
                let length = match parse_num(&self.ext_fuse_length_text) {
                    Ok(length) if (1..=43).contains(&length) => length as usize,
                    _ => {
                        self.ext_status = "熔丝长度必须为 1-43 字节".into();
                        return;
                    }
                };
                self.ext_fuse_text = vec!["FF"; length].join(" ");
                self.ext_status = format!("已按默认 FF 填充 {length} 字节熔丝数据");
            }
            Message::ExtReadFuse => {
                if self.busy {
                    return;
                }
                if !self.connected {
                    self.ext_status = "尚未连接编程器".into();
                    return;
                }
                let length = match parse_num(&self.ext_fuse_length_text) {
                    Ok(length) if (1..=43).contains(&length) => length as u8,
                    Ok(_) => {
                        self.ext_status = "熔丝读取长度必须为 1-43 字节".into();
                        return;
                    }
                    Err(err) => {
                        self.ext_status = format!("熔丝读取长度无效: {err}");
                        return;
                    }
                };
                self.ext_pending_action = Some(ExtActionKind::ReadFuse);
                self.ext_status = format!("正在读取 {length} 字节熔丝…");
                self.start_busy("读取熔丝");
                self.service.send(Command::ReadFuse {
                    kind: FuseKind::Fuse,
                    length,
                });
            }
            Message::ExtWriteFuse => {
                if self.busy {
                    return;
                }
                if !self.connected {
                    self.ext_status = "尚未连接编程器".into();
                    return;
                }
                let data = match parse_bounded_hex_bytes(&self.ext_fuse_text, "熔丝") {
                    Ok(data) => data,
                    Err(err) => {
                        self.ext_status = format!("熔丝数据无效: {err}");
                        self.local_error("写入熔丝失败", &err);
                        return;
                    }
                };
                self.ext_pending_action = Some(ExtActionKind::WriteFuse);
                self.ext_status = format!("正在写入熔丝 {}…", format_hex_bytes(&data));
                self.start_busy("写入熔丝");
                self.service.send(Command::WriteFuse { data });
            }
            Message::ExtReadLock => {
                if self.busy {
                    return;
                }
                if !self.connected {
                    self.ext_status = "尚未连接编程器".into();
                    return;
                }
                self.ext_pending_action = Some(ExtActionKind::ReadLock);
                self.ext_status = "正在读取加密位…".into();
                self.start_busy("读取加密位");
                self.service.send(Command::ReadFuse {
                    kind: FuseKind::Lock,
                    length: 1,
                });
            }
            Message::ExtWriteLock => {
                if self.busy {
                    return;
                }
                if !self.connected {
                    self.ext_status = "尚未连接编程器".into();
                    return;
                }
                let data = match parse_bounded_hex_bytes(&self.ext_lock_text, "加密位") {
                    Ok(data) => data,
                    Err(err) => {
                        self.ext_status = format!("加密位数据无效: {err}");
                        self.local_error("写入加密位失败", &err);
                        return;
                    }
                };
                self.ext_pending_action = Some(ExtActionKind::WriteLock);
                self.ext_status = format!("正在写入加密位 {}…", format_hex_bytes(&data));
                self.start_busy("写入加密位");
                self.service.send(Command::WriteLock { data });
            }
            Message::ExtReadChipId => {
                if self.busy {
                    return;
                }
                if !self.connected || self.selected_chip.is_none() {
                    self.ext_status = "尚未连接编程器或未选择芯片".into();
                    return;
                }
                self.ext_pending_action = Some(ExtActionKind::ReadChipId);
                self.ext_status = "正在读取芯片 ID…".into();
                self.start_busy("读取芯片 ID");
                self.service.send(Command::ReadChipId);
            }
            Message::ToggleBatchBurn => self.toggle_batch_burn(context),
            Message::BatchPoll => self.batch_poll(context),
            Message::BatchAutoStart => self.batch_auto_start(),
            Message::BufferShrinkClosed(result) => {
                self.buffer_shrink = None;
                self.service.send(Command::ResolveBufferShrink {
                    keep_prefix: result == ContentDialogResult::Primary,
                });
            }
            Message::CancelOperation => {
                if self.firmware_updating {
                    if self.transport_index == 7 {
                        self.push_log("XTW-3 固件更新进行中，不能取消；请等待完成".into());
                    } else {
                        self.push_log("XTW-5 固件更新进行中，不能取消；请等待完成".into());
                    }
                    return;
                }
                if self.busy {
                    self.service.cancel();
                    self.cancel_requested = true;
                    self.clear_pause_tracking();
                    self.progress_status_word = "取消中".into();
                    self.progress_text = "正在取消…".into();
                    self.progress_eta_ms = None;
                    self.progress_rate_bytes_per_sec = None;
                }
            }
            Message::TogglePauseOperation => {
                if !self.busy || self.cancel_requested || self.firmware_updating {
                    return;
                }
                if self.operation_paused {
                    self.operation_paused = false;
                    self.service.resume();
                    self.progress_status_word = self
                        .paused_status_word
                        .take()
                        .unwrap_or_else(|| "处理中".into());
                } else if !self.pause_pending {
                    // Request a pause and wait for the worker to finish the
                    // current host command and acknowledge at a safe
                    // checkpoint. The banner stays 暂停中 until then.
                    self.pause_pending = true;
                    self.pause_requested_at = Some(Instant::now());
                    self.paused_status_word = Some(std::mem::replace(
                        &mut self.progress_status_word,
                        "暂停中".into(),
                    ));
                    self.service.pause();
                    self.pause_poll_timer =
                        Some(context.set_timeout(PAUSE_POLL_INTERVAL, Message::PausePoll));
                }
            }
            Message::PausePoll => {
                self.pause_poll_timer = None;
                if !self.pause_pending {
                    return;
                }
                if !self.busy || self.cancel_requested || self.firmware_updating {
                    self.clear_pause_tracking();
                    return;
                }
                if self.service.is_pause_acknowledged() {
                    self.pause_pending = false;
                    self.pause_requested_at = None;
                    self.operation_paused = true;
                    self.progress_status_word = "已暂停".into();
                    self.push_log("已暂停".into());
                    return;
                }
                let elapsed = self
                    .pause_requested_at
                    .map(|started| started.elapsed())
                    .unwrap_or(PAUSE_ACK_TIMEOUT);
                if elapsed >= PAUSE_ACK_TIMEOUT {
                    // Abort the unacknowledged request so the worker cannot
                    // pause late; report failure and keep running.
                    self.service.resume();
                    self.pause_pending = false;
                    self.pause_requested_at = None;
                    self.operation_paused = false;
                    self.progress_status_word = self
                        .paused_status_word
                        .take()
                        .unwrap_or_else(|| "处理中".into());
                    let message = "10 秒内未能安全暂停，已自动继续执行任务";
                    self.push_log(format!("暂停失败：{message}"));
                    self.show_info("暂停失败", message, InfoBarSeverity::Warning);
                    return;
                }
                self.pause_poll_timer =
                    Some(context.set_timeout(PAUSE_POLL_INTERVAL, Message::PausePoll));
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
            Message::AutoSnChanged(value) => self.auto_sn_check = value.unwrap_or(false),
            Message::AutoEraseChanged(value) => self.auto_erase = value.unwrap_or(false),
            Message::AutoBlankChanged(value) => self.auto_blank_check = value.unwrap_or(false),
            Message::AutoWriteChanged(value) => self.auto_write = value.unwrap_or(false),
            Message::AutoVerifyChanged(value) => self.auto_verify = value.unwrap_or(false),
            Message::AutoFuseChanged(value) => self.auto_fuse_lock = value.unwrap_or(false),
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
            Message::ChipListScroll => self.handle_chip_list_scroll(),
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
                self.chip_list_width = chip_candidate_list_width(&self.chips);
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

        let idle = !self.busy && self.tab_switch_pending.is_none();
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
        //   Band 2 (XTW-5 / XTW100 / CH347): device parameters
        //     XTW-5 参数  通道▼ │ 速率▼ 自动训练 │ 读取翻倍 写入翻倍 │ VCC▼
        //     CH347 参数  SPI模式▼ │ 速率▼ 自动训练 │ 读取翻倍 写入翻倍
        // Parameter selectors follow the operation flow (probe → interface →
        // profile → device); session actions stay anchored at the far right.
        let show_profile_selector = transport_shows_profile_selector(self.transport_index);
        let profile_names: Vec<String> = profiles_for_transport(self.transport_index)
            .iter()
            .map(|p| i18n::tr(profile_display_name(p.id)).to_string())
            .collect();
        let mut device_items = vec![i18n::tr("自动选择").to_string()];
        // Keep the top-bar selector compact: device entries carry a long
        // driver/detail suffix after " · " that would size the dropdown to the
        // full window width. Only the "#index id name" head is shown here.
        device_items.extend(self.devices.iter().map(|device| {
            let compact = device.split(" · ").next().unwrap_or(device);
            i18n::string(compact)
        }));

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
            "扫描并识别所有已连接的编程器设备：单台设备连接当前标签页，多台设备按顺序自动分配到标签页 1–4；无实机时回退到 Mock 模拟器",
        ));
        let transport_items: Vec<String> = vec![
            i18n::tr("Mock 模拟器").to_string(),
            "CH341A WinUSB".to_string(),
            "CH341A libusb".to_string(),
            "CH341A WCH".to_string(),
            "XTW-5 WinUSB".to_string(),
            "XTW100 libusb".to_string(),
            "CH347 WCH".to_string(),
            i18n::tr("XTW-3 U盘").to_string(),
            "Minpro-I libusb".to_string(),
            "EZP2025 HID".to_string(),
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
        let mut connection_children: Vec<View> = vec![transport_group.into()];
        if show_profile_selector {
            connection_children.push(profile_group.into());
        }
        connection_children.push(device_selector_group.into());
        let connection_params = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(TOP_BAR_GROUP_SPACING)
            .children(connection_children);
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
        // SPI speed controls belong to the XTW and CH347 transports;
        // XTW-5 adds channel, boost switches and voltage override, while all
        // three transports offer host-side Auto train plus their native clock
        // steps.
        let is_speed_transport = matches!(self.transport_index, 4..=6);
        let is_xtw3 = self.transport_index == 7;
        let xtw_params: Option<View> = is_speed_transport.then(|| {
            let is_xtw5 = self.transport_index == 4;
            let is_xtw100 = self.transport_index == 5;
            let is_ch347 = self.transport_index == 6;
            let mut speed_items = Vec::new();
            speed_items.push("Auto train".to_string());
            speed_items.extend(
                self.spi_speed_catalog()
                    .iter()
                    .map(|speed| speed.label().to_string()),
            );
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
                    compact_action_button(
                        "检测通道",
                        ButtonTone::Green,
                        dark,
                        idle && self.connected,
                        context.message(Message::RefreshXtw5Channels),
                    )
                    .automation_name("XTW5通道检测")
                    .tooltip(i18n::tr(
                        "查询 XTW-5 CH1/CH2 两个 SPI 通道对所选芯片类型的检测状态（命令 0x38）",
                    )),
                ));
            let mode_items: Vec<String> = SpiMode::ALL
                .iter()
                .map(|mode| mode.label().to_string())
                .collect();
            let mode_group: View = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(TOP_BAR_CONTROL_SPACING)
                .children((
                    top_bar_label("SPI模式"),
                    dropdown_button(
                        context,
                        "CH347SPI模式",
                        &mode_items,
                        Some(self.spi_mode_index.min(SpiMode::ALL.len() - 1)),
                        idle && (!self.connected || self.spi_mode_supported),
                        Some(i18n::tr(
                            "SPI 模式由 CPOL（时钟空闲电平）和 CPHA（采样边沿）决定：Mode 0 = CPOL 0 / CPHA 0（默认，最通用）；Mode 1 = CPOL 0 / CPHA 1；Mode 2 = CPOL 1 / CPHA 0；Mode 3 = CPOL 1 / CPHA 1（CH347T 上部分写操作可能异常）。SPI NOR 通常兼容 Mode 0 和 Mode 3。",
                        )),
                        |index| Message::SpiModeChanged(Some(index)),
                    ),
                ))
                .into();
            let rate_tooltip = if is_xtw100 {
                "XTW100 SPI 速率（36 MHz 起逐档二分，最低 281.25 kHz）"
            } else if is_ch347 {
                "CH347 SPI 速率（最高 30 MHz 起逐档二分，最低 468.75 kHz；读取/写入翻倍可升一档至 60 MHz）"
            } else {
                "XTW-5 SPI 速率（通道 1/SPI2 固定最高 18 MHz）"
            };
            let rate_selector = dropdown_button(
                context,
                "速率",
                &speed_items,
                Some(self.spi_speed_selector_index()),
                idle,
                Some(i18n::tr(rate_tooltip)),
                |index| Message::SpiSpeedChanged(Some(index)),
            );
            let rate_group: View = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(TOP_BAR_CONTROL_SPACING)
                .children((
                    top_bar_label("速率"),
                    rate_selector,
                    action_button(
                        if compact_en { "Train" } else { "自动训练" },
                        ButtonTone::Green,
                        dark,
                        idle,
                        context.message(Message::TrainSpi),
                    )
                    .height(25.0)
                    .min_height(25.0)
                    .padding(Thickness::xy(12.0, 2.0))
                    .automation_name("XTWSPI训练")
                    .tooltip(i18n::tr("对当前编程器执行 SPI 速率自动训练（主机侧实测）")),
                ))
                .into();
            let boost_channel_allowed = !is_xtw5 || self.xtw_channel_allows_boost();
            let read_boost_tooltip = if is_ch347 {
                "在数据读取阶段将 SPI 时钟升一档（2×，例如 30 MHz → 60 MHz）；CH347T 在 60 MHz 读取时可能偶发采样误码，建议先运行自动训练验证"
            } else if !self.xtw_channel_allows_boost() {
                "当前为通道 1 (SPI2)，固定最高 18 MHz，不支持读取翻倍（仅通道 0/SPI1 支持）"
            } else {
                "将 SPI1 读取数据阶段时钟升一档（18 MHz 时数据阶段 36 MHz，接近硬件采样时序极限）"
            };
            let write_boost_tooltip = if is_ch347 {
                "在写入/擦除阶段将 SPI 时钟升一档（2×，例如 30 MHz → 60 MHz）；读回校验仍使用当前基础速率"
            } else if !self.xtw_channel_allows_boost() {
                "当前为通道 1 (SPI2)，固定最高 18 MHz，不支持写入翻倍（仅通道 0/SPI1 支持）"
            } else {
                "将 SPI1 写入数据阶段时钟升一档（仅通道 0/SPI1 支持；通道 1/SPI2 固定最高 18 MHz）"
            };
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
                                && boost_channel_allowed
                                && (!self.connected || self.read_boost_supported),
                        )
                        .on_is_checked_changed(context.callback(Message::ReadBoostChanged))
                        .vertical_alignment(VerticalAlignment::Center)
                        .tooltip(i18n::tr(read_boost_tooltip)),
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
                                && boost_channel_allowed
                                && (!self.connected || self.write_boost_supported),
                        )
                        .on_is_checked_changed(context.callback(Message::WriteBoostChanged))
                        .vertical_alignment(VerticalAlignment::Center)
                        .tooltip(i18n::tr(write_boost_tooltip)),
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
            let mut xtw_band_children: Vec<View> = vec![
                TextBlock::new()
                    .text(i18n::tr(if is_xtw100 {
                        "XTW100 参数"
                    } else if is_ch347 {
                        "CH347 参数"
                    } else {
                        "XTW-5 参数"
                    }))
                    .font_size(TOP_BAR_FONT_SIZE)
                    .vertical_alignment(VerticalAlignment::Center)
                    .into(),
                bar_separator(dark).into(),
            ];
            if is_xtw5 {
                xtw_band_children.extend([
                    channel_group.into(),
                    bar_separator(dark).into(),
                ]);
            }
            if is_ch347 {
                xtw_band_children.extend([
                    mode_group,
                    bar_separator(dark).into(),
                ]);
            }
            xtw_band_children.push(rate_group);
            if is_xtw5 || is_ch347 {
                xtw_band_children.extend([
                    bar_separator(dark).into(),
                    boost_group.into(),
                ]);
            }
            if is_xtw5 {
                xtw_band_children.extend([
                    bar_separator(dark).into(),
                    vcc_group.into(),
                ]);
            }
            let xtw_band = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(TOP_BAR_GROUP_SPACING)
                .children(xtw_band_children);
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .children((xtw_band
                    .vertical_alignment(VerticalAlignment::Center)
                    .horizontal_alignment(HorizontalAlignment::Right)
                    .grid_column(1),))
                .into()
        });
        let xtw_params = xtw_params.or_else(|| {
            is_xtw3.then(|| {
                let mode_items: Vec<String> = SocketMode::SELECTOR_LABELS
                    .iter()
                    .map(|label| i18n::string(label))
                    .collect();
                let mode_group = StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(TOP_BAR_CONTROL_SPACING)
                    .children((
                        top_bar_label("模式"),
                        dropdown_button(
                            context,
                            "XTW-3烧录模式",
                            &mode_items,
                            Some(self.xtw3_mode_index.min(1)),
                            idle,
                            Some(i18n::tr(
                                "XTW-3 烧录模式：普通模式（CH1）/ 一拖二模式（CH1 与 CH2 同步写入/擦除）",
                            )),
                            |index| Message::Xtw3ModeChanged(Some(index)),
                        ),
                    ));
                let status_label = TextBlock::new()
                    .text(self.xtw3_socket_status_text())
                    .font_size(TOP_BAR_FONT_SIZE)
                    .vertical_alignment(VerticalAlignment::Center)
                    .tooltip(i18n::tr(
                        "点击“检测通道”通过 0x38 查询 CH1/CH2 是否检测到所选芯片",
                    ));
                let detect_button = action_button(
                    "检测通道",
                    ButtonTone::Green,
                    dark,
                    idle && self.connected,
                    context.message(Message::RefreshXtw3Sockets),
                )
                .height(25.0)
                .min_height(25.0)
                .padding(Thickness::xy(12.0, 2.0))
                .automation_name("XTW3通道检测")
                .tooltip(i18n::tr("查询 XTW-3 CH1/CH2 两个通道的芯片检测状态（命令 0x38）"));
                let band = StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(TOP_BAR_GROUP_SPACING)
                    .children((
                        TextBlock::new()
                            .text(i18n::tr("XTW-3 参数"))
                            .font_size(TOP_BAR_FONT_SIZE)
                            .vertical_alignment(VerticalAlignment::Center),
                        bar_separator(dark),
                        mode_group,
                        bar_separator(dark),
                        status_label,
                        detect_button,
                    ));
                Grid::new()
                    .columns([GridLength::STAR, GridLength::Auto])
                    .children((band
                        .vertical_alignment(VerticalAlignment::Center)
                        .horizontal_alignment(HorizontalAlignment::Right)
                        .grid_column(1),))
                    .into()
            })
        });
        let xtw_params = xtw_params.or_else(|| {
            (self.transport_index == 9).then(|| {
                let mut speed_items = vec!["Auto train".to_string()];
                speed_items.extend(EZP_SPEED_LABELS.iter().map(|label| (*label).to_string()));
                let speed_selector_index =
                    ezp_speed_selector_index(self.spi_auto_train, self.spi_speed_index);
                let speed_group = StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(TOP_BAR_CONTROL_SPACING)
                    .children((
                        top_bar_label("速率"),
                        dropdown_button(
                            context,
                            "EZP2025速率",
                            &speed_items,
                            Some(speed_selector_index),
                            idle,
                            Some(i18n::tr(
                                "EZP2025 编程速度（厂商 0x09 配置包速率档位，最高 12MHz，最低 95KHz；Auto train 为主机侧实测最高稳定档位）",
                            )),
                            |index| Message::ProgrammerSpeedChanged(Some(index)),
                        ),
                        compact_action_button(
                            if compact_en { "Train" } else { "自动训练" },
                            ButtonTone::Green,
                            dark,
                            idle,
                            context.message(Message::TrainSpi),
                        )
                        .automation_name("EZP2025自动训练")
                        .tooltip(i18n::tr("对当前编程器执行 SPI 速率自动训练（主机侧实测）")),
                    ));
                let batch_button = compact_action_button(
                    if self.batch_burn_enabled {
                        "停止烧录"
                    } else {
                        "自动烧录"
                    },
                    if self.batch_burn_enabled {
                        ButtonTone::Red
                    } else {
                        ButtonTone::Yellow
                    },
                    dark,
                    self.batch_burn_enabled || (idle && self.connected && has_chip && has_buffer),
                    context.message(Message::ToggleBatchBurn),
                )
                .automation_name("EZP批量自动烧录")
                .tooltip(i18n::tr(
                    "批量烧录（检测芯片自动放入）：启动后定时检测芯片；检测到芯片后按当前所选芯片执行自动序列，取出芯片后等待下一颗；同一颗芯片不会被重复烧录",
                ));
                let read_id = compact_action_button(
                    "读ID",
                    ButtonTone::Green,
                    dark,
                    can_op,
                    context.message(Message::ExtReadChipId),
                )
                .automation_name("读取芯片ID")
                .tooltip(i18n::tr("通过 EZP2025 0x01 命令读取芯片原始 ID"));
                let extend = compact_action_button(
                    "扩展设置",
                    ButtonTone::Yellow,
                    dark,
                    idle,
                    context.message(Message::OpenExtDialog),
                )
                .automation_name("EZP2025扩展设置")
                .tooltip(i18n::tr(
                    "EZP2025 扩展功能：序列号写入/自动递增、按地址加载文件、熔丝与加密位读写",
                ));
                let band = StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(TOP_BAR_GROUP_SPACING)
                    .children((
                        TextBlock::new()
                            .text(i18n::tr("EZP2025 参数"))
                            .font_size(TOP_BAR_FONT_SIZE)
                            .vertical_alignment(VerticalAlignment::Center),
                        bar_separator(dark),
                        speed_group,
                        bar_separator(dark),
                        batch_button,
                        read_id,
                        extend,
                    ));
                Grid::new()
                    .columns([GridLength::STAR, GridLength::Auto])
                    .children((band
                        .vertical_alignment(VerticalAlignment::Center)
                        .horizontal_alignment(HorizontalAlignment::Right)
                        .grid_column(1),))
                    .into()
            })
        });
        let tab_switch_allowed = self.can_switch_programmer_tabs();
        let tab_buttons: Vec<View> = (0..PROGRAMMER_TAB_COUNT)
            .map(|index| {
                let active = index == self.active_tab;
                let tooltip = self.programmer_tab_tooltip(index);
                programmer_tab_button(
                    index,
                    &tooltip,
                    active,
                    self.programmer_tab_has_programmer(index),
                    active || tab_switch_allowed,
                    dark,
                    context.message(Message::TabSelected(index)),
                )
            })
            .collect();
        let tab_strip = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(PROGRAMMER_TAB_SPACING)
            .width(PROGRAMMER_TAB_STRIP_WIDTH)
            .vertical_alignment(VerticalAlignment::Center)
            .horizontal_alignment(HorizontalAlignment::Left)
            .children(tab_buttons);
        let band1 = Grid::new()
            .columns([GridLength::STAR, GridLength::Auto])
            .children((
                tab_strip.grid_column(0),
                band1_right
                    .vertical_alignment(VerticalAlignment::Center)
                    .horizontal_alignment(HorizontalAlignment::Right)
                    .grid_column(1),
            ));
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
            {
                let open_menu = Menu::new(
                    [MenuItem::item("open_at_offset", i18n::tr("打开到指定offset"))],
                    context.callback(|key: Key| {
                        if key.as_str() == Some("open_at_offset") {
                            Message::PickLoadFileAtOffset
                        } else {
                            Message::DismissInfo
                        }
                    }),
                );
                Border::new()
                    .content(
                        tool_button(
                            Symbol::OpenFile,
                            "打开",
                            has_buffer && idle,
                            context.message(Message::PickLoadFile),
                        )
                        .tooltip(i18n::tr(
                            "左键加载文件到写入缓冲；右键打开到指定offset",
                        )),
                    )
                    .menu(open_menu)
            },
            {
                let save_menu = Menu::new(
                    [MenuItem::item(
                        "save_at_offset",
                        i18n::tr("保存指定offset段"),
                    )],
                    context.callback(|key: Key| {
                        if key.as_str() == Some("save_at_offset") {
                            Message::OpenSaveRangeDialog
                        } else {
                            Message::DismissInfo
                        }
                    }),
                );
                Border::new()
                    .content(
                        colored_tool_button(
                            Symbol::Save,
                            "保存",
                            ButtonTone::Yellow,
                            dark,
                            has_buffer && idle,
                            context.message(Message::PickSaveFile),
                        )
                        .tooltip(i18n::tr(
                            "左键保存选区到文件；右键保存指定offset段",
                        )),
                    )
                    .menu(save_menu)
            },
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
            },
            tool_button(
                Symbol::Upload,
                "写入",
                can_modify && has_buffer,
                context.message(Message::RequestWrite),
            )
            .into(),
            {
                let erase_menu = Menu::new(
                    [
                        MenuItem::item("skip_blank_erase", i18n::tr("跳空擦除")),
                        MenuItem::item("pattern_fill", i18n::tr("Pattern 填充")),
                    ],
                    context.callback(|key: Key| match key.as_str() {
                        Some("skip_blank_erase") => Message::RequestEraseSkipBlank,
                        Some("pattern_fill") => Message::OpenPatternFill,
                        _ => Message::DismissInfo,
                    }),
                );
                Border::new()
                    .content(
                        tinted_tool_button(
                            Symbol::Delete,
                            "擦除",
                            ButtonTone::Red,
                            dark,
                            can_modify,
                            context.message(Message::RequestErase),
                        )
                        .tooltip(i18n::tr("左键执行擦除；右键打开跳空擦除 / Pattern 填充")),
                    )
                    .menu(erase_menu)
            },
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
                idle && matches!(self.transport_index, 4 | 7),
                context.message(Message::PickXtwFirmware),
            )
            .automation_name("XTW固件更新")
            .tooltip(if self.transport_index == 7 {
                i18n::tr("XTW-3 固件更新：选择 .iap 固件包，确认后进入 BOOT 模式刷写（仅 XTW-3 可用）")
            } else {
                i18n::tr("XTW-5 固件更新：选择 .iap 固件包并通过 BOOT 协议刷写（仅 XTW-5 可用）")
            }),
        ];
        let toolbar = bar_card(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(2.0)
                .children(toolbar_children),
        );

        // ---- Left sidebar: chip selection ----
        let family_options: Vec<String> = vec![
            i18n::tr("全部类型").to_string(),
            "SPI NOR".into(),
            "I2C EEPROM".into(),
            "Microwire EEPROM".into(),
            "SPI NAND".into(),
            "SPI EEPROM 25xx".into(),
            "SPI EEPROM 95xx".into(),
            "DataFlash 45xx".into(),
            "SWD ARM".into(),
        ];
        let candidate_items: Vec<String> = self
            .detection_candidates
            .iter()
            .map(|c| i18n::string(&c.summary))
            .collect();
        let chip_keys = self.chip_key_callback(context);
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
            sidebar_dropdown_button(
                context,
                "芯片类型",
                &family_options,
                self.family_index,
                sidebar_inner_width,
                idle,
                |index| Message::FamilyChanged(Some(index)),
            ),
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
                                .height(CHIP_DROPDOWN_HEIGHT)
                                .min_height(CHIP_DROPDOWN_HEIGHT)
                                .padding(Thickness::new(8.0, 2.5, 8.0, 0.0))
                                .vertical_content_alignment(VerticalAlignment::Center)
                                .is_enabled(idle)
                                .on_text_changed(context.callback(|v: Rc<str>| {
                                    Message::ChipQueryChanged(v.to_string())
                                })),
                        )
                        .vertical_alignment(VerticalAlignment::Center)
                        .on_preview_key_down(chip_keys.clone()),
                    Button::new()
                        .content(i18n::tr("查找"))
                        .height(CHIP_DROPDOWN_HEIGHT)
                        .min_height(0.0)
                        .padding(Thickness::xy(8.0, 1.0))
                        .is_enabled(idle)
                        .on_click(context.message(Message::SearchChips)),
                ))
                .into(),
            group_label("芯片名称", dark).into(),
            self.chip_candidate_control(context, dark, idle, sidebar_inner_width),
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
                    .padding(Thickness::new(8.0, 2.5, 8.0, 0.0))
                    .font_family(RANGE_INPUT_FONT)
                    .font_size(12.0)
                    .vertical_content_alignment(VerticalAlignment::Center)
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
                    .padding(Thickness::new(8.0, 2.5, 8.0, 0.0))
                    .font_family(RANGE_INPUT_FONT)
                    .font_size(12.0)
                    .vertical_content_alignment(VerticalAlignment::Center)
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
                    .padding(Thickness::new(8.0, 2.5, 8.0, 0.0))
                    .font_family(RANGE_INPUT_FONT)
                    .font_size(12.0)
                    .vertical_content_alignment(VerticalAlignment::Center)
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
                    .padding(Thickness::new(8.0, 2.5, 8.0, 0.0))
                    .font_family(RANGE_INPUT_FONT)
                    .font_size(12.0)
                    .vertical_content_alignment(VerticalAlignment::Center)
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
                    .content(
                        TextBlock::new()
                            .text(i18n::string(&format!(
                                "当前: {} ⇄",
                                self.active_buffer_label()
                            )))
                            .font_size(12.0),
                    )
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
            .font_size(13.0)
            .foreground(status_dot_color(self.connected, dark))
            .vertical_alignment(VerticalAlignment::Center);
        let status_text = if self.connected {
            i18n::string(&format!("设备在线 · {}", self.connection_summary))
        } else {
            i18n::tr("设备离线 · 点击“自动探测”或选择接口/驱动和板型后点击“连接”").to_string()
        };
        let status_time_label_width = if compact_en { 54.0 } else { 56.0 };
        let status_time_value_width = 40.0;
        let status_rate_label_width = if compact_en { 64.0 } else { 56.0 };
        let status_rate_value_width = 84.0;
        let status_indicator_width = 14.0;
        let status_metrics_spacer = 8.0;
        let status_metrics_row_spacing = 2.0;
        let status_metrics_width = status_time_label_width
            + status_time_value_width
            + status_metrics_spacer
            + status_rate_label_width
            + status_rate_value_width
            + status_indicator_width
            + status_metrics_row_spacing * 5.0;
        let status_word_width = if compact_en { 124.0 } else { 98.0 };
        let status_button_width = if compact_en { 58.0 } else { 46.0 };
        let status_progress_label_width = if compact_en { 56.0 } else { 52.0 };
        let status_progress_gap = 4.0;
        let status_available_width = (self.window_width - 40.0).max(0.0);
        let status_reserved_width =
            status_metrics_width + status_word_width + status_button_width * 2.0 + 5.0 * 8.0;
        let status_max_bar_width = (status_available_width
            - status_reserved_width
            - status_progress_label_width
            - status_progress_gap
            - 316.0)
            .max(120.0);
        let progress_bar_width = if self.log_metrics.viewport_width > 120.0 {
            self.log_metrics.viewport_width.min(status_max_bar_width)
        } else {
            360.0_f64.min(status_max_bar_width)
        };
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
            Color::rgb(108, 203, 95)
        } else {
            Color::rgb(16, 124, 16)
        };
        let sub_fill_color = if dark {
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
        let overall_bar = Grid::new()
            .width(progress_bar_width)
            .height(8.0)
            .children((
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
            ))
            .automation_name("总进度")
            .vertical_alignment(VerticalAlignment::Center);
        let sub_fill_width = progress_bar_width * self.progress.clamp(0.0, 100.0) / 100.0;
        let mut sub_overlay: Vec<View> = Vec::new();
        if sub_fill_width > 0.0 {
            sub_overlay.push(
                Border::new()
                    .width(sub_fill_width)
                    .height(8.0)
                    .corner_radius(4.0)
                    .background(sub_fill_color)
                    .canvas_left(0.0)
                    .canvas_top(0.0)
                    .into(),
            );
        }
        let sub_bar = Grid::new()
            .width(progress_bar_width)
            .height(8.0)
            .children((
                Border::new()
                    .width(progress_bar_width)
                    .height(8.0)
                    .corner_radius(4.0)
                    .background(overall_track_color),
                Canvas::new()
                    .width(progress_bar_width)
                    .height(8.0)
                    .is_hit_test_visible(false)
                    .children(sub_overlay),
            ))
            .automation_name("分进度");
        let progress_label = |key: &str| {
            TextBlock::new()
                .text(i18n::tr(key))
                .font_size(12.5)
                .line_height(19.0)
                .font_weight(FontWeight::BOLD)
                .width(status_progress_label_width)
                .text_alignment(TextAlignment::Right)
                .text_wrapping(TextWrapping::NoWrap)
                .text_trimming(TextTrimming::CharacterEllipsis)
                .is_text_selection_enabled(false)
                .vertical_alignment(VerticalAlignment::Center)
        };
        let status_progress_width =
            status_progress_label_width + status_progress_gap + progress_bar_width;
        let overall_bar_row = Grid::new()
            .columns([
                GridLength::Pixel(status_progress_label_width),
                GridLength::Pixel(progress_bar_width),
            ])
            .column_spacing(status_progress_gap)
            .width(status_progress_width)
            .height(19.0)
            .children((
                progress_label("总进度：").grid_column(0),
                overall_bar.grid_column(1),
            ))
            .tooltip(i18n::string(&overall_label));
        let sub_bar_row = Grid::new()
            .columns([
                GridLength::Pixel(status_progress_label_width),
                GridLength::Pixel(progress_bar_width),
            ])
            .column_spacing(status_progress_gap)
            .width(status_progress_width)
            .height(19.0)
            .children((
                progress_label("分进度：").grid_column(0),
                sub_bar
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1),
            ));
        let status_progress_panel = StackPanel::new()
            .orientation(Orientation::Vertical)
            .spacing(1.0)
            .width(status_progress_width)
            .vertical_alignment(VerticalAlignment::Center)
            .children((overall_bar_row, sub_bar_row));
        let status_cell_label = |text: &str, width: f64| {
            TextBlock::new()
                .text(text)
                .font_size(13.0)
                .line_height(19.0)
                .font_weight(FontWeight::BOLD)
                .width(width)
                .text_wrapping(TextWrapping::NoWrap)
                .text_trimming(TextTrimming::CharacterEllipsis)
                .is_text_selection_enabled(false)
                .vertical_alignment(VerticalAlignment::Center)
        };
        let status_cell_value = |text: String, width: f64| {
            TextBlock::new()
                .text(text)
                .font_size(13.0)
                .line_height(19.0)
                .font_weight(FontWeight::BOLD)
                .width(width)
                .text_wrapping(TextWrapping::NoWrap)
                .text_trimming(TextTrimming::CharacterEllipsis)
                .is_text_selection_enabled(false)
                .vertical_alignment(VerticalAlignment::Center)
        };
        let status_indicator = |active: bool| {
            TextBlock::new()
                .text("●")
                .font_size(13.0)
                .width(status_indicator_width)
                .text_alignment(TextAlignment::Center)
                .foreground(if active {
                    status_dot_color(true, dark)
                } else {
                    muted_color(dark)
                })
                .opacity(if active { 1.0 } else { 0.35 })
                .is_text_selection_enabled(false)
                .vertical_alignment(VerticalAlignment::Center)
        };
        let status_metrics_row = |time_label: &str,
                                  time_value: String,
                                  rate_label: &str,
                                  rate_value: String,
                                  active: bool| {
            Grid::new()
                .columns([
                    GridLength::Pixel(status_time_label_width),
                    GridLength::Pixel(status_time_value_width),
                    GridLength::Pixel(status_metrics_spacer),
                    GridLength::Pixel(status_rate_label_width),
                    GridLength::Pixel(status_rate_value_width),
                    GridLength::Pixel(status_indicator_width),
                ])
                .column_spacing(status_metrics_row_spacing)
                .width(status_metrics_width)
                .children((
                    status_cell_label(i18n::tr(time_label), status_time_label_width).grid_column(0),
                    status_cell_value(time_value, status_time_value_width).grid_column(1),
                    status_cell_label(i18n::tr(rate_label), status_rate_label_width).grid_column(3),
                    status_cell_value(rate_value, status_rate_value_width).grid_column(4),
                    status_indicator(active).grid_column(5),
                ))
        };
        let status_metrics_panel = StackPanel::new()
            .orientation(Orientation::Vertical)
            .spacing(1.0)
            .width(status_metrics_width)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                status_metrics_row(
                    "已用时间",
                    format_status_clock(self.progress_elapsed_ms),
                    "读取速率",
                    format_rate_bytes_per_sec(self.progress_read_rate),
                    self.progress_read_active,
                ),
                status_metrics_row(
                    "预计时间",
                    self.progress_eta_ms
                        .map(format_status_clock)
                        .unwrap_or_else(|| "––:––".to_string()),
                    "写入速率",
                    format_rate_bytes_per_sec(self.progress_write_rate),
                    self.progress_write_active,
                ),
            ));
        let status_word_color = if self.operation_paused || self.pause_pending {
            if dark {
                Color::rgb(255, 199, 82)
            } else {
                Color::rgb(158, 104, 0)
            }
        } else if self.busy {
            status_dot_color(true, dark)
        } else if self.progress_status_word == "失败" {
            if dark {
                Color::rgb(255, 110, 110)
            } else {
                Color::rgb(196, 43, 28)
            }
        } else {
            ink_color(dark)
        };
        let status_word_text = TextBlock::new()
            .text(i18n::string(&self.progress_status_word))
            .font_size(16.0)
            .line_height(22.0)
            .font_weight(FontWeight::SEMI_BOLD)
            .foreground(status_word_color)
            .width(status_word_width)
            .text_alignment(TextAlignment::Center)
            .text_wrapping(TextWrapping::NoWrap)
            .text_trimming(TextTrimming::CharacterEllipsis)
            .is_text_selection_enabled(false)
            .vertical_alignment(VerticalAlignment::Center);
        let status_connection = Grid::new()
            .columns([GridLength::Auto, GridLength::STAR])
            .column_spacing(4.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                status_dot.grid_column(0),
                TextBlock::new()
                    .text(status_text)
                    .font_size(12.5)
                    .line_height(16.0)
                    .text_wrapping(TextWrapping::Wrap)
                    .max_lines(2)
                    .text_trimming(TextTrimming::CharacterEllipsis)
                    .is_text_selection_enabled(false)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1),
            ));
        let status_buttons_enabled = self.busy && !self.cancel_requested && !self.firmware_updating;
        let pause_enabled = status_buttons_enabled && !self.auto_probe_active;
        let pause_button = if self.operation_paused {
            compact_action_button(
                "继续",
                ButtonTone::Green,
                dark,
                pause_enabled,
                context.message(Message::TogglePauseOperation),
            )
        } else {
            compact_action_button(
                "暂停",
                ButtonTone::Yellow,
                dark,
                pause_enabled && !self.pause_pending,
                context.message(Message::TogglePauseOperation),
            )
        }
        .width(status_button_width);
        let status_bar = bar_card(
            Grid::new()
                .columns([
                    GridLength::STAR,
                    GridLength::Auto,
                    GridLength::Pixel(status_metrics_width),
                    GridLength::Pixel(status_word_width),
                    GridLength::Pixel(status_button_width),
                    GridLength::Pixel(status_button_width),
                ])
                .column_spacing(8.0)
                .children((
                    status_connection.grid_column(0),
                    status_progress_panel.grid_column(1),
                    status_metrics_panel.grid_column(2),
                    status_word_text.grid_column(3),
                    pause_button.grid_column(4),
                    compact_action_button(
                        "取消",
                        ButtonTone::Red,
                        dark,
                        status_buttons_enabled,
                        context.message(Message::CancelOperation),
                    )
                    .width(status_button_width)
                    .grid_column(5),
                )),
        );

        let any_auto = self.auto_id_check
            || self.auto_sn_check
            || self.auto_erase
            || self.auto_blank_check
            || self.auto_write
            || self.auto_verify
            || self.auto_fuse_lock;
        let mut auto_children: Vec<View> = vec![
            TextBlock::new()
                .text(i18n::tr("自动操作"))
                .font_size(11.5)
                .font_weight(FontWeight::SEMI_BOLD)
                .vertical_alignment(VerticalAlignment::Center)
                .tooltip(i18n::tr(
                    "自动顺序：ID 校验 → 序列号 → 擦除 → 查空 → 写入 → 校验 → 熔丝/加密位",
                )),
            CheckBox::new()
                .content(i18n::tr("ID 校验"))
                .min_width(0.0)
                .is_checked(self.auto_id_check)
                .is_enabled(idle)
                .on_is_checked_changed(context.callback(Message::AutoIdChanged))
                .into(),
            CheckBox::new()
                .content(i18n::tr("序列号"))
                .min_width(0.0)
                .is_checked(self.auto_sn_check)
                .is_enabled(idle)
                .on_is_checked_changed(context.callback(Message::AutoSnChanged))
                .into(),
            CheckBox::new()
                .content(i18n::tr("擦除"))
                .min_width(0.0)
                .is_checked(self.auto_erase)
                .is_enabled(idle)
                .on_is_checked_changed(context.callback(Message::AutoEraseChanged))
                .into(),
            CheckBox::new()
                .content(i18n::tr("查空"))
                .min_width(0.0)
                .is_checked(self.auto_blank_check)
                .is_enabled(idle)
                .on_is_checked_changed(context.callback(Message::AutoBlankChanged))
                .into(),
            CheckBox::new()
                .content(i18n::tr("写入"))
                .min_width(0.0)
                .is_checked(self.auto_write)
                .is_enabled(idle)
                .on_is_checked_changed(context.callback(Message::AutoWriteChanged))
                .into(),
            CheckBox::new()
                .content(i18n::tr("校验"))
                .min_width(0.0)
                .is_checked(self.auto_verify)
                .is_enabled(idle)
                .on_is_checked_changed(context.callback(Message::AutoVerifyChanged))
                .into(),
        ];
        if self.transport_index == 9 {
            auto_children.push(
                CheckBox::new()
                    .content(i18n::tr("熔丝/加密"))
                    .min_width(0.0)
                    .is_checked(self.auto_fuse_lock)
                    .is_enabled(idle)
                    .on_is_checked_changed(context.callback(Message::AutoFuseChanged))
                    .into(),
            );
        }
        auto_children.push(
            Button::new()
                .content(i18n::tr("开始自动"))
                .style(ButtonStyle::Accent)
                .is_enabled(can_op && any_auto)
                .on_click(context.message(Message::RunAuto))
                .into(),
        );
        let auto_bar = bar_card(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0)
                .children(auto_children),
        );
        let mut root_rows: Vec<GridLength> = Vec::new();
        let mut root_children: Vec<KeyedView> = Vec::new();
        let mut next_row = 0i32;
        if self.info.is_some() {
            root_rows.push(GridLength::Auto);
            root_children.push(keyed("root-info", info_bar.grid_row(next_row)));
            next_row += 1;
        }
        root_rows.push(GridLength::Auto);
        root_children.push(keyed("root-menu", menu_bar.grid_row(next_row)));
        next_row += 1;
        root_rows.push(GridLength::Auto);
        root_children.push(keyed("root-toolbar", toolbar.grid_row(next_row)));
        next_row += 1;
        if self.auto_panel_open {
            root_rows.push(GridLength::Auto);
            root_children.push(keyed("root-auto", auto_bar.grid_row(next_row)));
            next_row += 1;
        }
        root_rows.push(GridLength::STAR);
        root_children.push(keyed("root-main", main_grid.grid_row(next_row)));
        next_row += 1;
        root_rows.push(GridLength::Auto);
        root_children.push(keyed("root-status", status_bar.grid_row(next_row)));
        let root = Grid::new()
            .rows(root_rows)
            .row_spacing(5.0)
            .margin(Thickness::new(8.0, 0.0, 8.0, 8.0))
            .keyed_children(root_children);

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
        } else if let Some(path) = &self.xtw3_firmware_confirm {
            let message = format!(
                "将通过 XTW-3 BOOT 模式刷写固件包：\n\n{}\n\n刷写期间请勿断电或拔出 USB；否则烧录器可能无法恢复。完成后设备会自动重启并重新连接。\n只有点击“开始刷写”才会进入 BOOT 模式并写入；点击“取消”不会发送任何命令或写入设备。",
                path.display()
            );
            let message = i18n::string(&message);
            let dialog = ContentDialog::new()
                .is_open(true)
                .title(i18n::tr("确认 XTW-3 固件更新"))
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
                .on_closed(context.callback(Message::Xtw3FirmwareConfirmClosed));
            root.content_dialog(dialog)
        } else if let Some(shrink) = &self.buffer_shrink {
            let message = format!(
                "目标芯片 {} 的容量 {} (0x{:X}) 小于当前读取/写入缓冲区 {} (0x{:X})。\n\n请选择：\n· 保留前半部分：保留缓冲区前 {} 字节，截去超出新容量的部分。\n· 清空双缓冲：将读取与写入缓冲全部重置为 0xFF。",
                shrink.chip_name,
                fmt_size(shrink.new_size),
                shrink.new_size,
                fmt_size(shrink.old_size),
                shrink.old_size,
                fmt_size(shrink.new_size),
            );
            let message = i18n::string(&message);
            let dialog = ContentDialog::new()
                .is_open(true)
                .title(i18n::tr("芯片容量小于现有缓冲"))
                .primary_button_text(i18n::tr("保留前半部分"))
                .close_button_text(i18n::tr("清空双缓冲"))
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
                .on_closed(context.callback(Message::BufferShrinkClosed));
            root.content_dialog(dialog)
        } else if self.ch341a_1v8_warning.is_some() {
            let message = i18n::string(
                "需要物理连接 3.3V-1.8V LDO转接器！如果未安装或不知道这是什么，请选择“取消”！！！",
            );
            let dialog = ContentDialog::new()
                .is_open(true)
                .title(i18n::tr("1.8V 适配器警告"))
                .primary_button_text(i18n::tr("已安装，继续"))
                .close_button_text(i18n::tr("取消"))
                .default_button(ContentDialogButton::None)
                .resource_overrides(dialog_tones.clone())
                .content(
                    ScrollViewer::new()
                        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                        .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                        .max_height(500.0)
                        .content(
                            StackPanel::new().width(420.0).spacing(8.0).children((
                                Image::new()
                                    .source_data(EncodedImage::from_static(
                                        CH341A_1V8_ADAPTER_ORIGINAL,
                                    ))
                                    .width(406.0)
                                    .height(259.8)
                                    .stretch(Stretch::Uniform)
                                    .horizontal_alignment(HorizontalAlignment::Center),
                                Image::new()
                                    .source_data(EncodedImage::from_static(CH341A_1V8_ADAPTER_PNG))
                                    .width(406.0)
                                    .height(169.2)
                                    .stretch(Stretch::Uniform)
                                    .horizontal_alignment(HorizontalAlignment::Center),
                                TextBlock::new()
                                    .text(message)
                                    .font_size(13.0)
                                    .font_weight(FontWeight::BOLD)
                                    .foreground(Color::rgb(255, 72, 72))
                                    .line_height(17.0)
                                    .text_alignment(TextAlignment::Center)
                                    .text_wrapping(TextWrapping::Wrap)
                                    .is_text_selection_enabled(true),
                            )),
                        ),
                )
                .on_closed(context.callback(Message::Ch341a1v8WarningClosed));
            root.content_dialog(dialog)
        } else if self.spi_mode3_warning.is_some() {
            let message = i18n::string(
                "选择 Mode 3（CPOL=1, CPHA=1）后，CH347T 实测可能破坏写入：当写命令或页编程的最后一个 MOSI 字节最低位为 1 时，写入可能被丢弃或出错，导致擦除状态异常、查空失败或校验不通过。\n\n大多数 SPI NOR 芯片同时支持 Mode 0 和 Mode 3；请优先使用默认的 Mode 0。仅在确认目标芯片或接线需要使用 Mode 3 且已备份数据时继续。\n\n点击“接受风险并继续”将立即把当前 CH347 切换为 Mode 3；点击“取消”保持原 SPI 模式。",
            );
            let dialog = ContentDialog::new()
                .is_open(true)
                .title(i18n::tr("CH347 SPI 模式 3 警告"))
                .primary_button_text(i18n::tr("接受风险并继续"))
                .close_button_text(i18n::tr("取消"))
                .default_button(ContentDialogButton::None)
                .resource_overrides(dialog_tones.clone())
                .content(
                    ScrollViewer::new()
                        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                        .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                        .max_height(260.0)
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
                .on_closed(context.callback(Message::SpiMode3WarningClosed));
            root.content_dialog(dialog)
        } else if let Some(confirm) = &self.confirm {
            let title = match (confirm.action, confirm.differential, confirm.skip_blank) {
                (ConfirmAction::Write, true, true) => "确认跳空+差分写入",
                (ConfirmAction::Write, true, false) => "确认差分写入",
                (ConfirmAction::Write, false, true) => "确认跳空写入",
                (ConfirmAction::Write, false, false) => "确认写入",
                (ConfirmAction::Erase, _, true) => "确认跳空擦除",
                (ConfirmAction::Erase, _, false) => "确认擦除",
            };
            let primary = match (confirm.action, confirm.differential, confirm.skip_blank) {
                (ConfirmAction::Write, true, true) => "执行跳空+差分写入",
                (ConfirmAction::Write, true, false) => "执行差分写入",
                (ConfirmAction::Write, false, true) => "执行跳空写入",
                (ConfirmAction::Write, false, false) => "执行写入",
                (ConfirmAction::Erase, _, true) => "执行跳空擦除",
                (ConfirmAction::Erase, _, false) => "执行擦除",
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
            let range_result = self.pattern_check_range_checked();
            let target = self.pattern_check_target();
            let valid = target.is_some();
            let mut children: Vec<View> = Vec::new();
            children.push(
                small_text("检查范围默认取当前缓冲区选区；也可在此修改（支持 0x 十六进制、十进制及 KiB / MiB 单位）。")
                    .foreground(muted_color(dark))
                    .into(),
            );
            let (
                mode_label,
                first_label,
                second_label,
                first_text,
                second_text,
                first_field,
                second_field,
            ) = match pattern.mode {
                RangeInputMode::OffsetLength => (
                    "偏移 / 长度 ⇄",
                    "偏移",
                    "长度",
                    pattern.offset_text.clone(),
                    pattern.length_text.clone(),
                    FillField::Offset,
                    FillField::Length,
                ),
                RangeInputMode::StartEnd => (
                    "起点 / 终点 ⇄",
                    "起始",
                    "终点",
                    pattern.start_text.clone(),
                    pattern.end_text.clone(),
                    FillField::Start,
                    FillField::End,
                ),
            };
            children.push(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .automation_name("切换图案检查范围模式")
                    .content(TextBlock::new().text(i18n::tr(mode_label)).font_size(11.0))
                    .height(28.0)
                    .padding(Thickness::xy(8.0, 3.0))
                    .on_click(context.message(Message::TogglePatternRangeMode))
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
                            .automation_name(format!("图案检查{first_label}"))
                            .on_text_changed(context.callback(move |v: Rc<str>| {
                                Message::PatternRangeFieldChanged(first_field, v.to_string())
                            }))
                            .grid_column(1),
                        compact_label(second_label).grid_column(2),
                        TextBox::new()
                            .text(second_text)
                            .width(150.0)
                            .automation_name(format!("图案检查{second_label}"))
                            .on_text_changed(context.callback(move |v: Rc<str>| {
                                Message::PatternRangeFieldChanged(second_field, v.to_string())
                            }))
                            .grid_column(3),
                    ))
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
            let summary = match (&target, &range_result) {
                (Some((range, MemoryPattern::Byte(value))), _) => format!(
                    "将检查 0x{:X}..0x{:X}（{} 字节）内每个字节是否都为 0x{value:02X}。",
                    range.offset,
                    range.end().unwrap_or(range.offset),
                    range.len
                ),
                (Some((range, MemoryPattern::Dword(value))), _) => {
                    let bytes = value.to_le_bytes();
                    format!(
                        "将检查 0x{:X}..0x{:X}（{} 字节）内每 4 字节是否都为小端 DWORD 0x{value:08X}（内存字节 {:02X} {:02X} {:02X} {:02X}）。",
                        range.offset,
                        range.end().unwrap_or(range.offset),
                        range.len,
                        bytes[0],
                        bytes[1],
                        bytes[2],
                        bytes[3]
                    )
                }
                (None, Err(err)) => format!("无法检查：{err}"),
                (None, Ok(range)) if pattern.dword && range.len % 4 != 0 => {
                    "DWORD 检查要求范围长度为 4 的倍数。".into()
                }
                (None, _) => {
                    "图案值无效：字节模式输入 1-2 位十六进制，DWORD 模式输入 1-8 位十六进制。"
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
                        .width(470.0),
                )
                .on_closed(context.callback(Message::PatternDialogClosed));
            root.content_dialog(dialog)
        } else if let Some(pattern_fill) = &self.pattern_fill_dialog {
            let range_result = validate_pattern_fill_range(pattern_fill, self.range_limit_len());
            let target = self.pattern_fill_dialog_target();
            let valid = target.is_some();
            let mut children: Vec<View> = Vec::new();
            children.push(
                small_text("填充范围默认取当前缓冲区选区；也可在此修改。Pattern 从起点开始循环写入，范围外数据自动保留。")
                    .foreground(muted_color(dark))
                    .into(),
            );
            let (
                mode_label,
                first_label,
                second_label,
                first_text,
                second_text,
                first_field,
                second_field,
            ) = match pattern_fill.mode {
                RangeInputMode::OffsetLength => (
                    "偏移 / 长度 ⇄",
                    "偏移",
                    "长度",
                    pattern_fill.offset_text.clone(),
                    pattern_fill.length_text.clone(),
                    FillField::Offset,
                    FillField::Length,
                ),
                RangeInputMode::StartEnd => (
                    "起点 / 终点 ⇄",
                    "起始",
                    "终点",
                    pattern_fill.start_text.clone(),
                    pattern_fill.end_text.clone(),
                    FillField::Start,
                    FillField::End,
                ),
            };
            children.push(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .automation_name("切换 Pattern 填充范围模式")
                    .content(TextBlock::new().text(i18n::tr(mode_label)).font_size(11.0))
                    .height(28.0)
                    .padding(Thickness::xy(8.0, 3.0))
                    .on_click(context.message(Message::TogglePatternFillMode))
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
                            .automation_name(format!("Pattern 填充{first_label}"))
                            .on_text_changed(context.callback(move |v: Rc<str>| {
                                Message::PatternFillFieldChanged(first_field, v.to_string())
                            }))
                            .grid_column(1),
                        compact_label(second_label).grid_column(2),
                        TextBox::new()
                            .text(second_text)
                            .width(150.0)
                            .automation_name(format!("Pattern 填充{second_label}"))
                            .on_text_changed(context.callback(move |v: Rc<str>| {
                                Message::PatternFillFieldChanged(second_field, v.to_string())
                            }))
                            .grid_column(3),
                    ))
                    .into(),
            );
            children.push(
                Grid::new()
                    .columns([
                        GridLength::Pixel(104.0),
                        GridLength::Pixel(150.0),
                        GridLength::STAR,
                    ])
                    .column_spacing(6.0)
                    .children((
                        compact_label("Pattern (HEX)").grid_column(0),
                        TextBox::new()
                            .text(pattern_fill.pattern_text.clone())
                            .width(150.0)
                            .automation_name("Pattern 填充值")
                            .on_text_changed(context.callback(|v: Rc<str>| {
                                Message::PatternFillFieldChanged(FillField::Value, v.to_string())
                            }))
                            .grid_column(1),
                        TextBlock::new()
                            .text(i18n::tr(
                                "1-64 字节循环写入，例如 FF、AA55 或 AA 55 55 AA（0x 前缀可选）",
                            ))
                            .font_size(10.5)
                            .foreground(muted_color(dark))
                            .text_wrapping(TextWrapping::Wrap)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(2),
                    ))
                    .into(),
            );
            let summary = match &target {
                Some((range, pattern)) => format!(
                    "将写入 0x{:X}..0x{:X}（{} 字节）：循环填充 {}（{} 字节图案），差分 RMW 保留范围外数据。",
                    range.offset,
                    range.end().unwrap_or(range.offset),
                    range.len,
                    pattern_preview(pattern),
                    pattern.len()
                ),
                None => match &range_result {
                    Err(err) => format!("无法填充：{err}"),
                    Ok(_) => {
                        "Pattern 输入无效：请输入 1-64 字节十六进制，例如 FF、AA55 或 AA 55 55 AA。"
                            .into()
                    }
                },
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
                .title(i18n::tr("Pattern 填充"))
                .primary_button_text(i18n::tr("填充"))
                .close_button_text(i18n::tr("取消"))
                .default_button(ContentDialogButton::None)
                .resource_overrides(dialog_tones.clone())
                .is_primary_button_enabled(valid)
                .content(
                    StackPanel::new()
                        .spacing(8.0)
                        .children(children)
                        .width(470.0),
                )
                .on_closed(context.callback(Message::PatternFillDialogClosed));
            root.content_dialog(dialog)
        } else if let Some(load) = &self.load_at_offset_dialog {
            let buffer_len = self
                .buffer
                .as_ref()
                .map(|snapshot| snapshot.chip_size)
                .unwrap_or(0);
            let validation = validate_load_at_offset(load, buffer_len);
            let valid = validation.is_ok();
            let mut children: Vec<View> = Vec::new();
            let mut info = format!(
                "文件: {} · 数据 {} 字节（0x{:X}）",
                load.file_name, load.data_bytes, load.data_bytes
            );
            if load.addressed {
                info.push_str(&format!(
                    " · HEX/S-record {} 段，地址跨度 0x{:X} 字节（从 0 归一化到指定偏移）",
                    load.segment_count, load.span_len
                ));
            } else {
                info.push_str(&format!(" · 放置长度 0x{:X} 字节", load.span_len));
            }
            children.push(
                small_text(info)
                    .foreground(muted_color(dark))
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
            children.push(
                Grid::new()
                    .columns([
                        GridLength::Pixel(56.0),
                        GridLength::Pixel(150.0),
                        GridLength::STAR,
                    ])
                    .column_spacing(6.0)
                    .children((
                        compact_label("偏移").grid_column(0),
                        TextBox::new()
                            .text(load.offset_text.clone())
                            .width(150.0)
                            .automation_name("打开到指定偏移")
                            .on_text_changed(context.callback(|value: Rc<str>| {
                                Message::LoadAtOffsetChanged(value.to_string())
                            }))
                            .grid_column(1),
                        TextBlock::new()
                            .text(i18n::tr("支持 0x 十六进制、十进制、KiB / MiB"))
                            .font_size(10.5)
                            .foreground(muted_color(dark))
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(2),
                    ))
                    .into(),
            );
            children.push(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(10.0)
                    .children((
                        compact_label("放置方式"),
                        RadioButton::new()
                            .group_name("load_at_offset_mode")
                            .content(TextBlock::new().text(i18n::tr("覆盖")).font_size(12.0))
                            .is_checked(!load.insert)
                            .on_checked(context.callback(|checked: Option<bool>| {
                                if checked == Some(true) {
                                    Message::LoadAtOffsetModeChanged(false)
                                } else {
                                    Message::SpiSpeedChanged(None)
                                }
                            })),
                        RadioButton::new()
                            .group_name("load_at_offset_mode")
                            .content(TextBlock::new().text(i18n::tr("插入")).font_size(12.0))
                            .is_checked(load.insert)
                            .on_checked(context.callback(|checked: Option<bool>| {
                                if checked == Some(true) {
                                    Message::LoadAtOffsetModeChanged(true)
                                } else {
                                    Message::SpiSpeedChanged(None)
                                }
                            })),
                    ))
                    .into(),
            );
            let (summary, summary_color) = match validation {
                Ok(offset) => {
                    if load.insert {
                        let available = buffer_len - offset;
                        let inserted = load.span_len.min(available);
                        let file_dropped = load.span_len - inserted;
                        let mut text = format!(
                            "插入会改变写入缓冲数据长度：从 0x{offset:X} 起插入 0x{inserted:X} 字节，偏移后的数据整体右移；写入缓冲固定总长 0x{buffer_len:X}，末尾 0x{inserted:X} 字节将被截断。"
                        );
                        if file_dropped > 0 {
                            text.push_str(&format!(
                                " 可用空间仅 0x{available:X} 字节，文件超出部分 0x{file_dropped:X} 字节将不写入。"
                            ));
                        }
                        let color = if dark {
                            Color::rgb(255, 214, 102)
                        } else {
                            Color::rgb(154, 103, 0)
                        };
                        (text, color)
                    } else {
                        (
                            format!(
                                "覆盖写入：从 0x{offset:X} 到 0x{:X}，共 0x{:X} 字节；不改变写入缓冲长度。",
                                offset + load.span_len,
                                load.span_len
                            ),
                            muted_color(dark),
                        )
                    }
                }
                Err(err) => (
                    format!("无法打开：{err}"),
                    log_color(LogKind::Error, dark).unwrap_or_else(|| muted_color(dark)),
                ),
            };
            children.push(
                TextBlock::new()
                    .text(i18n::string(&summary))
                    .font_size(11.0)
                    .foreground(summary_color)
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
            let dialog = ContentDialog::new()
                .is_open(true)
                .title(i18n::tr("打开到指定offset"))
                .primary_button_text(i18n::tr("加载"))
                .close_button_text(i18n::tr("取消"))
                .default_button(ContentDialogButton::None)
                .resource_overrides(dialog_tones.clone())
                .is_primary_button_enabled(valid)
                .content(
                    StackPanel::new()
                        .spacing(8.0)
                        .children(children)
                        .width(470.0),
                )
                .on_closed(context.callback(Message::LoadAtOffsetDialogClosed));
            root.content_dialog(dialog)
        } else if let Some(save) = &self.save_range_dialog {
            let buffer_len = self
                .buffer
                .as_ref()
                .map(|snapshot| snapshot.chip_size)
                .unwrap_or(0);
            let range_result = validate_save_range(save, buffer_len);
            let valid = range_result.is_ok();
            let mut children: Vec<View> = Vec::new();
            children.push(
                small_text("选择缓冲来源、范围和保存方式；默认范围与当前缓冲区选区一致。")
                    .foreground(muted_color(dark))
                    .into(),
            );
            children.push(
                small_text("范围数值支持 0x 十六进制、十进制及 KiB / MiB 单位。")
                    .foreground(muted_color(dark))
                    .into(),
            );
            children.push(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(10.0)
                    .children((
                        compact_label("缓冲来源"),
                        RadioButton::new()
                            .group_name("save_range_source")
                            .content(TextBlock::new().text(i18n::tr("读取缓冲")).font_size(12.0))
                            .is_checked(save.source == BufferSource::Read)
                            .on_checked(context.callback(|checked: Option<bool>| {
                                if checked == Some(true) {
                                    Message::SaveRangeSourceChanged(BufferSource::Read)
                                } else {
                                    Message::SpiSpeedChanged(None)
                                }
                            })),
                        RadioButton::new()
                            .group_name("save_range_source")
                            .content(TextBlock::new().text(i18n::tr("写入缓冲")).font_size(12.0))
                            .is_checked(save.source == BufferSource::Write)
                            .on_checked(context.callback(|checked: Option<bool>| {
                                if checked == Some(true) {
                                    Message::SaveRangeSourceChanged(BufferSource::Write)
                                } else {
                                    Message::SpiSpeedChanged(None)
                                }
                            })),
                    ))
                    .into(),
            );
            let (
                mode_label,
                first_label,
                second_label,
                first_text,
                second_text,
                first_field,
                second_field,
            ) = match save.mode {
                RangeInputMode::OffsetLength => (
                    "偏移 / 长度 ⇄",
                    "偏移",
                    "长度",
                    save.offset_text.clone(),
                    save.length_text.clone(),
                    SaveRangeField::Offset,
                    SaveRangeField::Length,
                ),
                RangeInputMode::StartEnd => (
                    "起点 / 终点 ⇄",
                    "起始",
                    "终点",
                    save.start_text.clone(),
                    save.end_text.clone(),
                    SaveRangeField::Start,
                    SaveRangeField::End,
                ),
            };
            children.push(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .automation_name("切换保存范围模式")
                    .content(TextBlock::new().text(i18n::tr(mode_label)).font_size(11.0))
                    .height(28.0)
                    .padding(Thickness::xy(8.0, 3.0))
                    .on_click(context.message(Message::ToggleSaveRangeMode))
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
                            .automation_name(format!("保存{first_label}"))
                            .on_text_changed(context.callback(move |value: Rc<str>| {
                                Message::SaveRangeFieldChanged(first_field, value.to_string())
                            }))
                            .grid_column(1),
                        compact_label(second_label).grid_column(2),
                        TextBox::new()
                            .text(second_text)
                            .width(150.0)
                            .automation_name(format!("保存{second_label}"))
                            .on_text_changed(context.callback(move |value: Rc<str>| {
                                Message::SaveRangeFieldChanged(second_field, value.to_string())
                            }))
                            .grid_column(3),
                    ))
                    .into(),
            );
            children.push(
                CheckBox::new()
                    .content(i18n::tr("完整缓冲长度（范围外填充 FF）"))
                    .is_checked(save.full_length_ff)
                    .on_is_checked_changed(context.callback(Message::SaveRangeFullLengthChanged))
                    .into(),
            );
            let summary = match range_result {
                Ok(range) => {
                    let end = range.end().unwrap_or(range.offset);
                    let source_label = match save.source {
                        BufferSource::Read => "读取缓冲",
                        BufferSource::Write => "写入缓冲",
                    };
                    if save.full_length_ff {
                        format!(
                            "完整长度模式：从{}保存 0x0..0x{buffer_len:X}（0x{buffer_len:X} 字节），其中 0x{:X}..0x{end:X}（0x{:X} 字节）保留原数据，其他字节替换为 0xFF。",
                            source_label, range.offset, range.len
                        )
                    } else {
                        format!(
                            "仅保存选定段：从{}保存 0x{:X}..0x{end:X}（0x{:X} 字节）。",
                            source_label, range.offset, range.len
                        )
                    }
                }
                Err(err) => format!("无法保存：{err}"),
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
                .title(i18n::tr("保存指定offset段"))
                .primary_button_text(i18n::tr("保存"))
                .close_button_text(i18n::tr("取消"))
                .default_button(ContentDialogButton::None)
                .resource_overrides(dialog_tones.clone())
                .is_primary_button_enabled(valid)
                .content(
                    StackPanel::new()
                        .spacing(8.0)
                        .children(children)
                        .width(470.0),
                )
                .on_closed(context.callback(Message::SaveRangeDialogClosed));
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
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(10.0)
                    .children((
                        compact_label("填充模式"),
                        RadioButton::new()
                            .group_name("fill_mode")
                            .content(TextBlock::new().text(i18n::tr("单字节")).font_size(12.0))
                            .is_checked(fill.fill_mode == FillMode::Byte)
                            .on_checked(context.callback(|checked: Option<bool>| {
                                if checked == Some(true) {
                                    Message::FillModeChanged(FillMode::Byte)
                                } else {
                                    Message::SpiSpeedChanged(None)
                                }
                            })),
                        RadioButton::new()
                            .group_name("fill_mode")
                            .content(
                                TextBlock::new()
                                    .text(i18n::tr("字（16 位小端）"))
                                    .font_size(12.0),
                            )
                            .is_checked(fill.fill_mode == FillMode::Word)
                            .on_checked(context.callback(|checked: Option<bool>| {
                                if checked == Some(true) {
                                    Message::FillModeChanged(FillMode::Word)
                                } else {
                                    Message::SpiSpeedChanged(None)
                                }
                            })),
                        RadioButton::new()
                            .group_name("fill_mode")
                            .content(
                                TextBlock::new()
                                    .text(i18n::tr("随机（非 FF）"))
                                    .font_size(12.0),
                            )
                            .is_checked(fill.fill_mode == FillMode::Random)
                            .on_checked(context.callback(|checked: Option<bool>| {
                                if checked == Some(true) {
                                    Message::FillModeChanged(FillMode::Random)
                                } else {
                                    Message::SpiSpeedChanged(None)
                                }
                            })),
                    ))
                    .into(),
            );
            match fill.fill_mode {
                FillMode::Byte => children.push(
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
                                .on_text_changed(context.callback(|v: Rc<str>| {
                                    Message::FillValueChanged(v.to_string())
                                }))
                                .grid_column(1),
                            TextBlock::new()
                                .text(i18n::tr("单个字节，默认 FF，例如 0A"))
                                .font_size(10.5)
                                .foreground(muted_color(dark))
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(2),
                        ))
                        .into(),
                ),
                FillMode::Word => {
                    children.push(
                        Grid::new()
                            .columns([
                                GridLength::Pixel(110.0),
                                GridLength::Pixel(90.0),
                                GridLength::STAR,
                            ])
                            .column_spacing(6.0)
                            .children((
                                compact_label("填充字 (HEX)").grid_column(0),
                                TextBox::new()
                                    .text(fill.word_text.clone())
                                    .width(84.0)
                                    .automation_name("填充字")
                                    .on_text_changed(context.callback(|v: Rc<str>| {
                                        Message::FillWordChanged(v.to_string())
                                    }))
                                    .grid_column(1),
                                TextBlock::new()
                                    .text(i18n::tr(
                                        "16 位字按小端写入（如 1234 写入 34 12）；长度向下取偶数",
                                    ))
                                    .font_size(10.5)
                                    .foreground(muted_color(dark))
                                    .text_wrapping(TextWrapping::Wrap)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(2),
                            ))
                            .into(),
                    )
                }
                FillMode::Random => children.push(
                    TextBlock::new()
                        .text(i18n::tr(
                            "每个字节随机生成 0x00..0xFE（不会生成 0xFF），用于生成测试图案。",
                        ))
                        .font_size(11.0)
                        .foreground(muted_color(dark))
                        .text_wrapping(TextWrapping::Wrap)
                        .into(),
                ),
            }
            let summary = match target {
                Some((_, range, FillPattern::Byte(value))) => format!(
                    "将把 0x{:X}..0x{:X}（{} 字节）填充为 0x{value:02X}",
                    range.offset,
                    range.end().unwrap_or(range.offset),
                    range.len
                ),
                Some((_, range, FillPattern::Word(value))) => {
                    let bytes = value.to_le_bytes();
                    format!(
                        "将把 0x{:X}..0x{:X}（{} 字节）按 16 位小端重复填充为 0x{value:04X}（每字 {:02X} {:02X}）",
                        range.offset,
                        range.end().unwrap_or(range.offset),
                        range.len,
                        bytes[0],
                        bytes[1]
                    )
                }
                Some((_, range, FillPattern::Random)) => format!(
                    "将把 0x{:X}..0x{:X}（{} 字节）填充为随机非 0xFF 字节",
                    range.offset,
                    range.end().unwrap_or(range.offset),
                    range.len
                ),
                None => match fill.fill_mode {
                    FillMode::Byte => {
                        "范围或填充字节无效：范围为非空且不越界，填充字节为 00..FF 的单个十六进制值。".into()
                    }
                    FillMode::Word => {
                        "范围或填充字无效：范围至少 2 字节且对齐后不越界，填充字为 0000..FFFF 的 1-4 位十六进制。".into()
                    }
                    FillMode::Random => "范围无效：范围为非空且不越界。".into(),
                },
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
        } else if self.ext_dialog_open {
            let sn_ready = idle && has_chip && has_buffer;
            let file_ready = idle && has_buffer;
            let device_ready = can_op;
            let mut children: Vec<View> = Vec::new();
            children.push(
                small_text(
                    "EZP2025 扩展功能：序列号写入、按地址加载文件、熔丝与加密位原始字节读写。",
                )
                .foreground(muted_color(dark))
                .into(),
            );
            children.push(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(6.0)
                    .children((
                        compact_label("地址 (HEX)"),
                        TextBox::new()
                            .text(self.ext_sn_offset_text.clone())
                            .width(96.0)
                            .automation_name("EZP扩展地址")
                            .on_text_changed(
                                context.callback(|v: Rc<str>| {
                                    Message::ExtSnOffsetChanged(v.to_string())
                                }),
                            ),
                        compact_label("序列号"),
                        TextBox::new()
                            .text(self.ext_sn_value_text.clone())
                            .width(104.0)
                            .automation_name("EZP序列号")
                            .on_text_changed(
                                context.callback(|v: Rc<str>| {
                                    Message::ExtSnValueChanged(v.to_string())
                                }),
                            ),
                        compact_action_button(
                            if self.ext_sn_decrement {
                                "模式：递减"
                            } else {
                                "模式：递增"
                            },
                            ButtonTone::Yellow,
                            dark,
                            idle,
                            context.message(Message::ExtSnModeToggled),
                        )
                        .automation_name("EZP序列号增减模式")
                        .tooltip(i18n::tr("自动操作完成后把序列号减 1 / 加 1；不改变写入值")),
                    ))
                    .into(),
            );
            children.push(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(6.0)
                    .children((
                        compact_action_button(
                            "写入序列号到缓冲",
                            ButtonTone::Green,
                            dark,
                            sn_ready,
                            context.message(Message::ExtWriteSn),
                        )
                        .automation_name("EZP写入序列号")
                        .tooltip(i18n::tr(
                            "把 32 位序列号按小端写入写入缓冲的地址偏移（自动流程可勾选“序列号”并在随后擦除/写入）",
                        )),
                        compact_action_button(
                            "按地址加载文件...",
                            ButtonTone::Yellow,
                            dark,
                            file_ready,
                            context.message(Message::ExtLoadFile),
                        )
                        .automation_name("EZP按地址加载文件")
                        .tooltip(i18n::tr(
                            "选择文件并从“地址”偏移处加载到写入缓冲；支持 BIN/HEX/IHEX/EEP/CAP/SREC/S19/S28/S37/MOT",
                        )),
                    ))
                    .into(),
            );
            children.push(
                small_text(
                    "序列号按 32 位小端写入；自动流程勾选“序列号”时，每轮成功后按模式递增或递减。.cap 文件自动跳过前 2048 字节头。",
                )
                .foreground(muted_color(dark))
                .into(),
            );
            children.push(
                Grid::new()
                    .columns([
                        GridLength::Pixel(96.0),
                        GridLength::Pixel(66.0),
                        GridLength::Pixel(96.0),
                        GridLength::STAR,
                    ])
                    .column_spacing(6.0)
                    .children((
                        compact_label("熔丝长度").grid_column(0),
                        TextBox::new()
                            .text(self.ext_fuse_length_text.clone())
                            .width(56.0)
                            .automation_name("EZP熔丝长度")
                            .on_text_changed(context.callback(|v: Rc<str>| {
                                Message::ExtFuseLengthChanged(v.to_string())
                            }))
                            .grid_column(1),
                        compact_label("熔丝数据 (HEX)").grid_column(2),
                        TextBox::new()
                            .text(self.ext_fuse_text.clone())
                            .automation_name("EZP熔丝数据")
                            .on_text_changed(
                                context.callback(|v: Rc<str>| {
                                    Message::ExtFuseTextChanged(v.to_string())
                                }),
                            )
                            .grid_column(3),
                    ))
                    .into(),
            );
            children.push(
                Grid::new()
                    .columns([GridLength::Pixel(150.0), GridLength::STAR])
                    .column_spacing(6.0)
                    .children((
                        compact_label("加密位数据 (HEX)").grid_column(0),
                        TextBox::new()
                            .text(self.ext_lock_text.clone())
                            .automation_name("EZP加密位数据")
                            .on_text_changed(
                                context.callback(|v: Rc<str>| {
                                    Message::ExtLockTextChanged(v.to_string())
                                }),
                            )
                            .grid_column(1),
                    ))
                    .into(),
            );
            children.push(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(6.0)
                    .children((
                        compact_action_button(
                            "读取熔丝",
                            ButtonTone::Green,
                            dark,
                            device_ready,
                            context.message(Message::ExtReadFuse),
                        )
                        .automation_name("EZP读取熔丝"),
                        compact_action_button(
                            "写入熔丝",
                            ButtonTone::Yellow,
                            dark,
                            device_ready,
                            context.message(Message::ExtWriteFuse),
                        )
                        .automation_name("EZP写入熔丝"),
                        compact_action_button(
                            "默认 FF",
                            ButtonTone::Yellow,
                            dark,
                            idle,
                            context.message(Message::ExtFuseDefault),
                        )
                        .automation_name("EZP熔丝默认值")
                        .tooltip(i18n::tr(
                            "将熔丝数据重置为指定长度的全 FF（原厂默认值来自其私有数据库，本项目不附带，使用 FF 默认值）",
                        )),
                        compact_action_button(
                            "读取加密位",
                            ButtonTone::Green,
                            dark,
                            device_ready,
                            context.message(Message::ExtReadLock),
                        )
                        .automation_name("EZP读取加密位"),
                        compact_action_button(
                            "写入加密位",
                            ButtonTone::Yellow,
                            dark,
                            device_ready,
                            context.message(Message::ExtWriteLock),
                        )
                        .automation_name("EZP写入加密位"),
                        compact_action_button(
                            "读取芯片 ID",
                            ButtonTone::Green,
                            dark,
                            device_ready,
                            context.message(Message::ExtReadChipId),
                        )
                        .automation_name("EZP扩展读取ID"),
                    ))
                    .into(),
            );
            children.push(
                small_text(
                    "熔丝/加密位使用原始字节命令（读取 0x03、写熔丝 0x04、写加密位 0x06），含义随芯片而定，请先读取并确认后再写入；数据最多 43 字节。",
                )
                .foreground(muted_color(dark))
                .into(),
            );
            if !self.ext_status.is_empty() {
                children.push(
                    TextBlock::new()
                        .text(i18n::string(&self.ext_status))
                        .font_size(11.0)
                        .foreground(muted_color(dark))
                        .text_wrapping(TextWrapping::Wrap)
                        .is_text_selection_enabled(true)
                        .into(),
                );
            }
            let dialog = ContentDialog::new()
                .is_open(true)
                .title(i18n::tr("EZP2025 扩展设置"))
                .close_button_text(i18n::tr("关闭窗口"))
                .default_button(ContentDialogButton::None)
                .resource_overrides(dialog_tones.clone())
                .content(
                    ScrollViewer::new()
                        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                        .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                        .max_height(430.0)
                        .content(
                            StackPanel::new()
                                .spacing(8.0)
                                .width(510.0)
                                .children(children),
                        ),
                )
                .on_closed(
                    context.callback(|_result: ContentDialogResult| Message::ExtDialogClosed),
                );
            root.content_dialog(dialog)
        } else if let Some(action) = self.read_boost_risk {
            let is_ch347 = self.transport_index == 6;
            let action_line = match action {
                ReadBoostRiskAction::EnableReadBoost => {
                    if is_ch347 {
                        "即将开启“读取翻倍”：SPI 速率 30 MHz + 读取翻倍 → 读取阶段 60 MHz。"
                    } else {
                        "即将开启“读取翻倍”：SPI 速率 18 MHz + 读取翻倍 → 读数据阶段 36 MHz。"
                    }
                }
                ReadBoostRiskAction::SelectSpiSpeed(_) => {
                    if is_ch347 {
                        "即将切换到 SPI 速率 30 MHz；当前已勾选“读取翻倍” → 读取阶段 60 MHz。"
                    } else {
                        "即将切换到 SPI 速率 18 MHz；当前已勾选“读取翻倍” → 读数据阶段 36 MHz。"
                    }
                }
            };
            let message = if is_ch347 {
                format!(
                    "{action_line}\n\nCH347T 在 60 MHz 读取时可能偶发 0→1 采样误码（实测 30 MHz 读取稳定，60 MHz 写入可用）。主机会在读取阶段使用 60 MHz，但不具备 XTW-5 的 1-bit 对齐补偿，是否接受风险？\n\n建议先运行自动训练验证 30 MHz + 读取翻倍阶段；若训练失败请保持 30 MHz 基础速率。"
                )
            } else {
                format!(
                    "{action_line}\n\n接近硬件时序极限，实测需要通过固件校正补偿，是否接受风险？\n\n确认后主机会在读取时自动探测 36 MHz 数据采样；若检测到 1-bit 延迟，则按每 8192 B 原始数据解码 8191 B 进行对齐补偿，末尾不足部分回退到未升档读取。补偿依赖板卡与芯片时序，仍可能失败。"
                )
            };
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
                        .max_height(260.0)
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
                .on_closed(context.callback(Message::ReadBoostRiskClosed));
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

    /// Selectable clock steps of the selected transport: XTW100 and CH347
    /// offer their eight native steps, XTW-5 the firmware-supported head of
    /// [`SpiSpeed::ALL`].
    fn spi_speed_catalog(&self) -> &'static [SpiSpeed] {
        match self.transport_index {
            5 => &SpiSpeed::XTW100_STEPS,
            6 => &SpiSpeed::CH347_STEPS,
            _ => &SpiSpeed::ALL[..self.spi_speed_step_count],
        }
    }

    fn spi_speed_selector_index(&self) -> usize {
        if self.spi_auto_train {
            0
        } else {
            self.spi_speed_index.min(self.spi_speed_catalog().len() - 1) + 1
        }
    }

    fn spi_transport_label(&self) -> &'static str {
        match self.transport_index {
            5 => "XTW100",
            6 => "CH347",
            9 => "EZP2025",
            _ => "XTW-5",
        }
    }

    /// XTW100 and CH347 start at 18 MHz / 15 MHz respectively; keep the menu
    /// and the device in step when switching interfaces.
    fn reset_spi_speed_for_transport(&mut self, previous: usize, next: usize) {
        let previous_selectable = matches!(previous, 4..=6 | 9);
        let next_selectable = matches!(next, 4..=6 | 9);
        if previous == next || (!previous_selectable && !next_selectable) {
            return;
        }
        let default_index = match next {
            5 => SpiSpeed::XTW100_STEPS
                .iter()
                .position(|speed| *speed == SpiSpeed::Mhz18)
                .unwrap_or(0),
            6 => SpiSpeed::CH347_STEPS
                .iter()
                .position(|speed| *speed == SpiSpeed::Mhz15)
                .unwrap_or(0),
            _ => 0,
        };
        self.spi_speed_index = default_index.min(7);
        self.spi_speed_applied_index = self.spi_speed_index;
        self.spi_speed_dirty = false;
        if !matches!(next, 4..=6 | 9) {
            self.spi_auto_train = false;
        }
    }

    /// Reset the SPI mode selector when leaving or entering a backend that
    /// supports runtime mode selection (currently CH347). Switching between
    /// devices of the same backend keeps the user's selected mode.
    fn reset_spi_mode_for_transport(&mut self, previous: usize, next: usize) {
        if previous == next || ((previous == 6) == (next == 6)) {
            return;
        }
        self.spi_mode_index = 0;
        self.spi_mode_applied_index = 0;
        self.spi_mode_dirty = false;
        self.spi_mode_supported = false;
    }

    /// Offer the leading `count` steps of [`SpiSpeed::ALL`]. A selection or
    /// applied mark that the new count no longer covers (the firmware changed
    /// after a 562.5/281.25 kHz selection) falls back to 18 MHz, the clock
    /// every XTW-5 firmware starts with, and is re-applied on connect.
    fn set_spi_speed_step_count(&mut self, count: usize) {
        let count = count.clamp(1, SpiSpeed::ALL.len());
        if self.spi_speed_index >= count || self.spi_speed_applied_index >= count {
            self.spi_speed_index = 0;
            self.spi_speed_applied_index = 0;
            self.spi_speed_dirty = true;
        }
        self.spi_speed_step_count = count;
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

    fn select_spi_auto_train(&mut self) {
        if !matches!(self.transport_index, 4..=6 | 9) || self.busy {
            return;
        }
        let label = self.spi_transport_label();
        if self.connected {
            let Some(chip) = self.selected_chip.as_ref() else {
                self.push_log(format!("{label} Auto train 需要先选择 SPI NOR 芯片"));
                return;
            };
            if chip.family != ChipFamily::SpiNor {
                self.push_log(format!("{label} Auto train 仅支持 SPI NOR 芯片"));
                return;
            }
        } else if self
            .selected_chip
            .as_ref()
            .is_some_and(|chip| chip.family != ChipFamily::SpiNor)
        {
            self.push_log(format!("{label} Auto train 仅支持 SPI NOR 芯片"));
            return;
        }
        self.spi_auto_train = true;
        self.read_boost_enabled = false;
        self.read_boost_applied = false;
        self.write_boost_enabled = false;
        self.write_boost_applied = false;
        if self.connected {
            if self.read_boost_supported {
                self.service.send(Command::SetReadBoost { enabled: false });
            }
            if self.write_boost_supported {
                self.service.send(Command::SetWriteBoost { enabled: false });
            }
            self.start_spi_training();
        } else {
            self.push_log(format!(
                "已切换到 {label} Auto train，连接并选择 SPI NOR 芯片后自动开始训练"
            ));
        }
    }

    fn start_spi_training(&mut self) {
        if self.busy
            || !matches!(self.transport_index, 4..=6 | 9)
            || !self.connected
            || self.firmware_updating
        {
            return;
        }
        let Some(chip) = self.selected_chip.as_ref() else {
            return;
        };
        if chip.family != ChipFamily::SpiNor {
            if self.spi_auto_train {
                self.spi_auto_train = false;
                let label = self.spi_transport_label();
                self.push_log(format!(
                    "{label} Auto train 仅支持 SPI NOR 芯片，已退出 Auto train"
                ));
            }
            return;
        }
        self.start_busy("SPI自动训练");
        self.service.send(Command::TrainSpi);
    }

    fn maybe_start_auto_train(&mut self) {
        if self.spi_auto_train {
            self.start_spi_training();
        }
    }

    fn apply_spi_speed_selection(&mut self, index: usize) {
        let Some(speed) = self.spi_speed_catalog().get(index).copied() else {
            return;
        };
        self.spi_speed_index = index;
        self.spi_speed_dirty = true;
        if self.connected && !self.busy {
            self.service.send(Command::SetSpiSpeed { speed });
        } else if !self.connected {
            self.push_log(format!(
                "已选择 {} SPI 速率 {}，连接后应用",
                match self.transport_index {
                    5 => "XTW100",
                    6 => "CH347",
                    _ => "XTW-5",
                },
                speed.label()
            ));
        }
    }

    fn apply_spi_mode_selection(&mut self, mode: SpiMode) {
        let index = mode.selector_index();
        self.spi_mode_index = index;
        self.spi_mode_dirty = true;
        if self.connected {
            self.push_log(format!("正在切换 CH347 SPI 模式: {}", mode.label()));
            self.service.send(Command::SetSpiMode { mode });
        } else {
            self.push_log(format!(
                "已选择 CH347 SPI 模式 {}，连接后应用",
                mode.label()
            ));
        }
    }

    fn apply_read_boost_selection(&mut self, enabled: bool) {
        if self.transport_index == 4 && enabled && !self.xtw_channel_allows_boost() {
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
            self.service.send(Command::SetReadBoost { enabled });
        } else {
            let label = if self.transport_index == 6 {
                "CH347"
            } else {
                "XTW-5"
            };
            self.push_log(format!(
                "已选择 {label} 读取翻倍{}，连接后应用",
                if enabled { "开启" } else { "关闭" }
            ));
        }
    }

    fn xtw3_socket_status_text(&self) -> String {
        match self.xtw3_socket_state {
            Some(state) if state.presence_known => format!(
                "CH1: {} · CH2: {}",
                i18n::tr(if state.available[0] {
                    "有芯片"
                } else {
                    "无芯片"
                }),
                i18n::tr(if state.available[1] {
                    "有芯片"
                } else {
                    "无芯片"
                })
            ),
            _ => i18n::tr("通道未检测").to_string(),
        }
    }

    fn xtw_channel_allows_boost(&self) -> bool {
        if self.connected && self.channel_supported {
            self.channel_active != Some(1)
        } else {
            self.channel_index != 2
        }
    }

    fn is_read_boost_risk_combo(&self, speed_index: usize, read_boost_enabled: bool) -> bool {
        if !read_boost_enabled {
            return false;
        }
        match self.transport_index {
            4 => {
                self.xtw_channel_allows_boost()
                    && SpiSpeed::ALL.get(speed_index).copied() == Some(SpiSpeed::Mhz18)
            }
            6 => SpiSpeed::CH347_STEPS.get(speed_index).copied() == Some(SpiSpeed::Mhz30),
            _ => false,
        }
    }

    /// Key handling shared by the query box, the dropdown button and the open
    /// candidate list. Preview events tunnel through the wrapping Borders, so
    /// whichever of them has focus routes Up/Down/Esc (while the list is open)
    /// and Enter here.
    fn chip_key_callback(&self, context: &ViewContext<Self>) -> RoutedCallback<KeyEventInfo> {
        let sender = context.sender();
        let list_can_navigate = self.chip_dropdown_open && !self.chips.is_empty();
        RoutedCallback::new(move |event: KeyEventInfo| match event.key {
            VirtualKey::UP | VirtualKey::DOWN | VirtualKey::ESCAPE if list_can_navigate => {
                let _ = sender.send(Message::ChipListKey(event.key));
                true
            }
            VirtualKey::ENTER => {
                let _ = sender.send(Message::ChipEnter);
                true
            }
            _ => false,
        })
    }

    /// Chip-name dropdown: a sidebar-width button that opens the candidate list
    /// in a transient flyout placed strictly below it. The flyout is windowed
    /// (`constrain_to_root_bounds(false)`), so WinUI anchors the below placement
    /// to the monitor work area instead of the window: even with the field near
    /// the window's bottom edge the list hangs below the button rather than
    /// flipping upward over the query box. `CHIP_LIST_MAX_HEIGHT` keeps it short
    /// enough that the work area below the button always has room, so the
    /// upward fallback is never taken. Transient mode opens the list without
    /// taking keyboard focus, so typing keeps going into the query box.
    fn chip_candidate_control(
        &self,
        context: &mut ViewContext<Self>,
        dark: bool,
        idle: bool,
        width: f64,
    ) -> View {
        let enabled = idle && !self.chips.is_empty();
        let selected = self
            .chip_index
            .and_then(|index| self.chips.get(index))
            .map(|row| i18n::string(&row.summary));
        let label = selected.clone().unwrap_or_else(|| {
            if self.chips.len() == self.chips_total {
                i18n::string(&format!("选择芯片（共 {}）", self.chips_total))
            } else {
                i18n::string(&format!(
                    "选择芯片（显示 {} / 共 {}）",
                    self.chips.len(),
                    self.chips_total
                ))
            }
        });
        let label_brush: Brush = if selected.is_some() {
            ThemeBrush::PrimaryText.into()
        } else {
            muted_color(dark).into()
        };
        let chip_keys = self.chip_key_callback(context);
        // Rows are given an explicit width so every row fills the list
        // (a full-width hover/highlight band and proper ellipsis) instead of
        // sizing to its own text inside the vertical ScrollView. When the
        // list scrolls, the last SCROLLBAR_GUTTER DIP stay free for the
        // overlay vertical scrollbar so it never covers the row text.
        let total = self.chips.len();
        let list_width = if total == 0 {
            CHIP_LIST_MIN_WIDTH
        } else {
            self.chip_list_width
        };
        let row_width = if total > CHIP_VISIBLE_ROWS {
            list_width - SCROLLBAR_GUTTER
        } else {
            list_width
        };
        let window_rows = total.min(CHIP_LIST_WINDOW_ROWS);
        let max_window_start = total.saturating_sub(window_rows);
        let window_start = self.chip_list_window_start.min(max_window_start);
        let window_end = window_start.saturating_add(window_rows).min(total);
        self.chip_list_scroll_bridge.borrow_mut().bounds =
            ChipWindowBounds::new(window_start, total);
        let mut rows: Vec<View> = Vec::with_capacity(window_rows + 2);
        if window_start > 0 {
            rows.push(
                Border::new()
                    .width(row_width)
                    .height(window_start as f64 * CHIP_ROW_HEIGHT)
                    .into(),
            );
        }
        for index in window_start..window_end {
            let row = &self.chips[index];
            let highlighted = self.chip_list_highlight == Some(index);
            let mut row_button = Button::new()
                .style(ButtonStyle::Subtle)
                .width(row_width)
                .height(CHIP_ROW_HEIGHT)
                .min_height(CHIP_ROW_HEIGHT)
                .padding(Thickness::new(0.0, 0.0, CHIP_ROW_RIGHT_PADDING, 0.0))
                .horizontal_content_alignment(HorizontalAlignment::Left)
                .vertical_content_alignment(VerticalAlignment::Center)
                .is_enabled(idle)
                .on_click(context.message(Message::ChipPicked(Some(index))))
                .content(
                    TextBlock::new()
                        .text(i18n::string(&row.summary))
                        .font_size(CHIP_ROW_FONT_SIZE)
                        .text_trimming(TextTrimming::CharacterEllipsis),
                );
            if highlighted {
                row_button = row_button
                    .resource_overrides(chip_row_highlight_overrides(dark))
                    .element_ref(&self.chip_list_focus);
            }
            rows.push(row_button.into());
        }
        if window_end < total {
            rows.push(
                Border::new()
                    .width(row_width)
                    .height((total - window_end) as f64 * CHIP_ROW_HEIGHT)
                    .into(),
            );
        }
        let list = ScrollView::new()
            .width(list_width)
            .max_height(CHIP_LIST_MAX_HEIGHT)
            .content_orientation(ScrollingContentOrientation::Vertical)
            .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Hidden)
            .element_ref(&self.chip_list_scroll)
            .content(StackPanel::new().width(row_width).children(rows));
        // WinUI's FlyoutPresenter reserves 16 DIP of content padding on all
        // sides, leaving dead bands above and beside the list; cancel all four
        // sides with a negative margin so the rows run to the popup edges.
        let flyout = Flyout::rich(
            Border::new()
                .margin(Thickness::new(-16.0, -16.0, -16.0, -16.0))
                .on_preview_key_down(chip_keys.clone())
                .content(list),
        )
        .placement(FlyoutPlacement::BottomEdgeAlignedLeft)
        .constrain_to_root_bounds(false)
        .transient(true)
        .is_open(self.chip_dropdown_open)
        .on_closed(context.callback(|()| Message::ChipListClosed));
        let button = Button::new()
            .automation_name(i18n::tr("芯片名称"))
            .height(CHIP_DROPDOWN_HEIGHT)
            .min_height(CHIP_DROPDOWN_HEIGHT)
            .width(width)
            .padding(Thickness::xy(10.0, 2.0))
            .horizontal_content_alignment(HorizontalAlignment::Stretch)
            .is_enabled(enabled)
            .on_click(context.message(Message::ChipDropdownClicked))
            .content(
                Grid::new()
                    .columns([GridLength::STAR, GridLength::Pixel(14.0)])
                    .children((
                        TextBlock::new()
                            .text(label)
                            .font_size(13.5)
                            .foreground(label_brush)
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
            .flyout_with(flyout);
        // The wrapping Border tunnels preview keys from the focused button.
        Border::new()
            .on_preview_key_down(chip_keys)
            .content(button)
            .into()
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
        view_key: String,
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
        let key = format!("{view_key}-single");
        let body: View = Grid::new().keyed_children([keyed(key, scroll)]).into();
        self.hex_focus_wrapper(context, body)
    }

    fn hex_body_view_dual(
        &self,
        context: &mut ViewContext<Self>,
        read_data: Arc<Vec<u8>>,
        write_data: Arc<Vec<u8>>,
        data_rev: u64,
        view_key: String,
    ) -> Border {
        let total_rows = read_data
            .len()
            .max(write_data.len())
            .div_ceil(HEX_ROW_BYTES);
        let start_row = self.hex_window_start_row.min(total_rows.saturating_sub(1));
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
            "{view_key}-dual-{}",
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
                let view_key = self.hex_scroll_view_key(&format!("sec{index}"), total_rows);
                self.hex_body_view(context, data, data_rev, view_key, start_row, total_rows)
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
                    .content(
                        TextBlock::new()
                            .text(i18n::tr("读出 → 写入"))
                            .font_size(11.5),
                    )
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
                let view_key =
                    self.hex_scroll_view_key(if spare_view { "spare" } else { "main" }, total_rows);
                self.hex_body_view_dual(context, read_data, write_data, data_rev, view_key)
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
            let view_key =
                self.hex_scroll_view_key(if spare_view { "spare" } else { "main" }, total_rows);
            self.hex_body_view(context, data, data_rev, view_key, start_row, total_rows)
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
    children.push(
        hex_dual_separator(dark)
            .grid_row_span(2)
            .grid_column(if show_ascii { 3 } else { 2 })
            .into(),
    );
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
        return "--.- KiB/s".to_string();
    };
    const UNITS: [(&str, f64); 4] = [
        ("GiB/s", 1024.0 * 1024.0 * 1024.0),
        ("MiB/s", 1024.0 * 1024.0),
        ("KiB/s", 1024.0),
        ("B/s", 1.0),
    ];
    for (unit, scale) in UNITS {
        if rate >= scale || unit == "B/s" {
            return format!("{:.1} {unit}", rate / scale);
        }
    }
    "--.- KiB/s".to_string()
}

/// Fixed-width clock used by the status bar (`MM:SS`); the ETA placeholder
/// uses en dashes with nearly the same advance width as digits so values do
/// not shift neighboring fields.
fn format_status_clock(ms: u64) -> String {
    let total_seconds = ms / 1000;
    format!("{:02}:{:02}", total_seconds / 60, total_seconds % 60)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProgressIoKind {
    Read,
    Write,
}

fn progress_io_kind(phase: &str, message: &str) -> Option<ProgressIoKind> {
    let message_read =
        message.contains("读取") || message.contains("校验") || message.contains("查空");
    let message_write = message.contains("写入")
        || message.contains("擦除")
        || message.contains("编程")
        || message.contains("RMW");
    match phase {
        "reading" | "reading backup" | "verifying" | "verifying firmware" | "reading SFDP"
        | "reading ONFI" | "checking blank" => Some(ProgressIoKind::Read),
        "erasing" | "programming" | "writing firmware" => Some(ProgressIoKind::Write),
        _ if message_write => Some(ProgressIoKind::Write),
        _ if message_read => Some(ProgressIoKind::Read),
        _ => None,
    }
}

fn progress_status_word_for_phase(phase: &str, message: &str) -> Option<&'static str> {
    match phase {
        "detecting" => Some("检测中"),
        "reading" | "reading backup" | "reading SFDP" | "reading ONFI" => Some("读取中"),
        "verifying" | "verifying firmware" => Some("校验中"),
        "erasing" => Some("擦除中"),
        "programming" | "writing firmware" => Some("写入中"),
        "checking blank" => Some("查空中"),
        "waiting for chip" => Some("等待芯片"),
        "waiting for programmer" => Some("等待设备"),
        "copying" => {
            if message.contains("校验") {
                Some("校验中")
            } else if message.contains("写入")
                || message.contains("擦除")
                || message.contains("RMW")
            {
                Some("写入中")
            } else if message.contains("读取") {
                Some("读取中")
            } else {
                Some("复制中")
            }
        }
        _ => None,
    }
}

fn status_word_from_label(label: &str) -> &'static str {
    if label.contains("自动探测") || label.contains("自动检测") {
        "自动检测"
    } else if label.contains("固件") {
        "写入固件中"
    } else if label.contains("校验") || label.contains("ID") {
        "校验中"
    } else if label.contains("查空") {
        "查空中"
    } else if label.contains("擦除") {
        "擦除中"
    } else if label.contains("写入") || label.contains("烧录") {
        "写入中"
    } else if label.contains("读取") || label.contains("读出") {
        "读取中"
    } else if label.contains("测速") {
        "测速中"
    } else if label.contains("复制") {
        "复制中"
    } else {
        "处理中"
    }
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

/// Display width of the widest item at `font_size`, using the same Segoe UI
/// metrics table as the chip candidate rows (scaled from 13.5 DIP) so compact
/// top-bar dropdowns do not reserve excess blank space. CJK glyphs remain
/// near-square.
fn fit_text_width(items: &[String], font_size: f64) -> f64 {
    let ascii_scale = font_size / CHIP_ROW_FONT_SIZE;
    let wide = font_size * 1.05;
    items
        .iter()
        .map(|item| {
            item.chars()
                .map(|ch| {
                    let code = ch as u32;
                    if (32..=126).contains(&code) {
                        CHIP_ROW_ASCII_WIDTHS[(code - 32) as usize] * ascii_scale
                    } else if ch == '\u{00B7}' {
                        2.93 * ascii_scale
                    } else if ch == '\u{2192}' {
                        11.65 * ascii_scale
                    } else if code >= 0x2E80 {
                        wide
                    } else {
                        font_size * 0.585
                    }
                })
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
    // Compact rows match the chip candidate list density (23-DIP rows).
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
    )
    .compact();
    let button = Button::new()
        .automation_name(automation)
        .height(25.0)
        .min_height(25.0)
        .width(dropdown_fit_width(items, TOP_BAR_FONT_SIZE))
        .padding(Thickness::xy(10.0, 2.0))
        .horizontal_content_alignment(HorizontalAlignment::Stretch)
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

/// Full-width sidebar selector using the same compact button geometry as the
/// chip-name dropdown (stock WinUI ComboBox keeps a ~34-DIP minimum height).
fn sidebar_dropdown_button(
    context: &mut ViewContext<OmniProgApp>,
    automation: &str,
    items: &[String],
    selected: usize,
    width: f64,
    enabled: bool,
    on_pick: impl Fn(usize) -> Message + 'static,
) -> View {
    let label = items.get(selected).cloned().unwrap_or_default();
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
    )
    .compact();
    Button::new()
        .automation_name(automation)
        .height(CHIP_DROPDOWN_HEIGHT)
        .min_height(CHIP_DROPDOWN_HEIGHT)
        .width(width)
        .padding(Thickness::xy(10.0, 2.0))
        .horizontal_content_alignment(HorizontalAlignment::Stretch)
        .is_enabled(enabled)
        .content(
            Grid::new()
                .columns([GridLength::STAR, GridLength::Pixel(14.0)])
                .children((
                    TextBlock::new()
                        .text(i18n::string(&label))
                        .font_size(CHIP_ROW_FONT_SIZE)
                        .foreground(ThemeBrush::PrimaryText)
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
        .menu(menu)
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
            .set(
                format!("{prefix}BorderBrushPointerOver"),
                palette.border_hover,
            )
            .set(
                format!("{prefix}BorderBrushPressed"),
                palette.border_pressed,
            )
            .set(
                format!("{prefix}BorderBrushDisabled"),
                palette.border_disabled,
            );
    }
    overrides
}

/// Fixed-width numbered box for switching between independent programmer
/// tabs. The selected box is green with a bold number, a non-selected slot
/// with a live real programmer detected is light blue, and unused slots stay
/// neutral (disabled while the active tab is busy).
fn programmer_tab_button(
    index: usize,
    tooltip: &str,
    active: bool,
    connected_programmer: bool,
    enabled: bool,
    dark: bool,
    callback: impl IntoUnitCallback,
) -> View {
    let label = (index + 1).to_string();
    let (
        background,
        hover,
        pressed,
        disabled_background,
        foreground,
        disabled_foreground,
        border,
        border_hover,
        border_pressed,
    ) = if active {
        if dark {
            (
                Color::rgb(24, 132, 56),
                Color::rgb(32, 150, 66),
                Color::rgb(16, 110, 44),
                Color::rgb(24, 132, 56),
                Color::rgb(255, 255, 255),
                Color::rgb(255, 255, 255),
                Color::rgb(18, 108, 45),
                Color::rgb(40, 164, 78),
                Color::rgb(12, 90, 34),
            )
        } else {
            (
                Color::rgb(16, 124, 16),
                Color::rgb(24, 140, 24),
                Color::rgb(12, 104, 12),
                Color::rgb(16, 124, 16),
                Color::rgb(255, 255, 255),
                Color::rgb(255, 255, 255),
                Color::rgb(13, 102, 13),
                Color::rgb(24, 140, 24),
                Color::rgb(10, 86, 10),
            )
        }
    } else if connected_programmer {
        if dark {
            (
                Color::rgb(116, 186, 240),
                Color::rgb(140, 201, 246),
                Color::rgb(96, 169, 228),
                Color::rgb(88, 144, 190),
                Color::rgb(10, 30, 52),
                Color::rgb(20, 40, 60),
                Color::rgb(72, 146, 208),
                Color::rgb(140, 201, 246),
                Color::rgb(60, 128, 188),
            )
        } else {
            (
                Color::rgb(173, 216, 255),
                Color::rgb(190, 226, 255),
                Color::rgb(152, 202, 248),
                Color::rgb(200, 224, 246),
                Color::rgb(10, 30, 52),
                Color::rgb(80, 100, 120),
                Color::rgb(92, 156, 214),
                Color::rgb(76, 144, 208),
                Color::rgb(64, 128, 192),
            )
        }
    } else if dark {
        (
            Color::transparent(),
            Color::rgb(55, 58, 66),
            Color::rgb(37, 39, 44),
            Color::transparent(),
            Color::rgb(130, 134, 142),
            Color::rgb(105, 109, 118),
            Color::rgb(78, 82, 92),
            Color::rgb(100, 106, 118),
            Color::rgb(70, 74, 84),
        )
    } else {
        (
            Color::transparent(),
            Color::rgb(236, 239, 243),
            Color::rgb(226, 230, 236),
            Color::transparent(),
            Color::rgb(130, 130, 130),
            Color::rgb(160, 163, 170),
            Color::rgb(196, 201, 210),
            Color::rgb(170, 178, 190),
            Color::rgb(150, 160, 175),
        )
    };
    let overrides = ResourceOverrides::new()
        .set("ButtonBackground", background)
        .set("ButtonBackgroundPointerOver", hover)
        .set("ButtonBackgroundPressed", pressed)
        .set("ButtonBackgroundDisabled", disabled_background)
        .set("ButtonForeground", foreground)
        .set("ButtonForegroundPointerOver", foreground)
        .set("ButtonForegroundPressed", foreground)
        .set("ButtonForegroundDisabled", disabled_foreground)
        .set("ButtonBorderBrush", border)
        .set("ButtonBorderBrushPointerOver", border_hover)
        .set("ButtonBorderBrushPressed", border_pressed)
        .set("ButtonBorderBrushDisabled", border);
    Button::new()
        .automation_name(format!("{} {}", i18n::tr("编程器标签页"), index + 1))
        .resource_overrides(overrides)
        .background(background)
        .width(PROGRAMMER_TAB_WIDTH)
        .height(25.0)
        .min_height(25.0)
        .padding(Thickness::xy(0.0, 0.0))
        .horizontal_content_alignment(HorizontalAlignment::Center)
        .vertical_content_alignment(VerticalAlignment::Center)
        .content(
            TextBlock::new()
                .text(&label)
                .font_size(TOP_BAR_FONT_SIZE)
                .font_weight(if active {
                    FontWeight::BOLD
                } else {
                    FontWeight::NORMAL
                })
                .foreground(if enabled {
                    foreground
                } else {
                    disabled_foreground
                })
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center),
        )
        .is_enabled(enabled)
        .on_click(callback)
        .tooltip(tooltip)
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
        5 => Some(DriverBackend::Xtw100),
        6 => Some(DriverBackend::Ch347),
        7 => Some(DriverBackend::Xtw3),
        8 => Some(DriverBackend::MinproI),
        9 => Some(DriverBackend::Ezp2025),
        _ => None,
    }
}

/// Tab selected for the next auto-probe candidate: a single detected
/// programmer connects to the current tab, while multiple programmers fill
/// tabs 1..=PROGRAMMER_TAB_COUNT in order.
fn auto_probe_next_tab(active_tab: usize, target_tab: usize, single: bool) -> usize {
    if single {
        active_tab.min(PROGRAMMER_TAB_COUNT - 1)
    } else {
        target_tab.min(PROGRAMMER_TAB_COUNT - 1)
    }
}

fn profiles_for_transport(transport_index: usize) -> &'static [omniprog_core::ProgrammerProfile] {
    // Single source of truth shared with the transport worker: Mock (index 0)
    // uses the CH341A profile list, every real interface resolves through its
    // DriverBackend.
    match transport_backend(transport_index) {
        Some(backend) => profiles_for_backend(backend),
        None => omniprog_transport::CH341A_PROFILES,
    }
}

/// Only CH341A and CH347 expose multiple hardware wiring/VCC declarations;
/// Mock has no board and XTW-5/XTW100/XTW-3 have a single fixed profile, so its
/// selector is hidden for those transports instead of showing a meaningless
/// one-entry dropdown.
fn transport_shows_profile_selector(transport_index: usize) -> bool {
    transport_index != 0 && profiles_for_transport(transport_index).len() > 1
}

/// Selecting a 1.8 V adapter profile does not switch target VCC in software
/// for CH341A or CH347: both are bus bridges that need a physical LDO/level
/// adapter. Warn before applying either profile.
fn one_point_eight_profile_id(transport_index: usize) -> Option<&'static str> {
    match transport_index {
        1..=3 => Some("ch341a_1v8_adapter"),
        6 => Some("ch347_1v8_adapter"),
        9 => Some("ezp2025_1v8_adapter"),
        _ => None,
    }
}

fn profile_requires_1v8_warning(transport_index: usize, profile_id: &str) -> bool {
    one_point_eight_profile_id(transport_index).is_some_and(|id| id == profile_id)
}

fn profile_display_name(id: &str) -> &'static str {
    match id {
        "ch341a_3v3" => "CH341A 3.3V 配置",
        "ch341a_5v" => "CH341A 5V 配置",
        "ch341a_1v8_adapter" => "CH341A 1.8V 适配器",
        "xtw5" => "XTW-5",
        "xtw100" => "XTW100 / XTW100PRO",
        "minproi" => "Minpro-I",
        "ezp2025_3v3" => "EZP2025 3.3V 配置",
        "ezp2025_1v8_adapter" => "EZP2025 1.8V 适配器",
        "ch347_3v3" => "CH347 3.3V 配置",
        "ch347_1v8_adapter" => "CH347 1.8V 适配器",
        "xtw3" => "XTW-3",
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

/// Keyboard-highlight fill for the focused chip candidate row (the same
/// selection tint the hex view uses), applied over the subtle button style.
fn chip_row_highlight_overrides(dark: bool) -> ResourceOverrides {
    let fill = hex_selection_bg(dark);
    // SubtleButtonStyle resolves its own SubtleButtonBackground* keys; the
    // regular ButtonBackground* keys would leave the highlighted row visually
    // unchanged.
    ResourceOverrides::new()
        .set("SubtleButtonBackground", fill)
        .set("SubtleButtonBackgroundPointerOver", fill)
        .set("SubtleButtonBackgroundPressed", fill)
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

fn validate_pattern_check_range(
    state: &PatternCheckDialogState,
    buffer_len: u64,
) -> Result<ByteRange, String> {
    if buffer_len == 0 {
        return Err("缓冲区不可用".into());
    }
    let (first, second) = match state.mode {
        RangeInputMode::OffsetLength => (&state.offset_text, &state.length_text),
        RangeInputMode::StartEnd => (&state.start_text, &state.end_text),
    };
    let range = parse_range_inputs(state.mode, first, second)?;
    range
        .validate(buffer_len, "图案检查")
        .map_err(|err| err.to_string())?;
    Ok(range)
}

fn validate_pattern_fill_range(
    state: &PatternFillDialogState,
    buffer_len: u64,
) -> Result<ByteRange, String> {
    if buffer_len == 0 {
        return Err("缓冲区不可用".into());
    }
    let (first, second) = match state.mode {
        RangeInputMode::OffsetLength => (&state.offset_text, &state.length_text),
        RangeInputMode::StartEnd => (&state.start_text, &state.end_text),
    };
    let range = parse_range_inputs(state.mode, first, second)?;
    range
        .validate(buffer_len, "Pattern 填充")
        .map_err(|err| err.to_string())?;
    Ok(range)
}

fn validate_pattern_fill_state(
    state: &PatternFillDialogState,
    buffer_len: u64,
) -> Result<(ByteRange, Vec<u8>), String> {
    let range = validate_pattern_fill_range(state, buffer_len)?;
    let pattern = parse_pattern_fill_bytes(&state.pattern_text)?;
    Ok((range, pattern))
}

fn parse_pattern_fill_bytes(text: &str) -> Result<Vec<u8>, String> {
    let mut hex = String::new();
    for token in
        text.split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ';' | '-' | ':' | '_'))
    {
        if token.is_empty() {
            continue;
        }
        let token = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
            .unwrap_or(token);
        if token.is_empty() || !token.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(format!("无效的 Pattern 字节: {token}"));
        }
        hex.push_str(token);
    }
    if hex.is_empty() {
        return Err("Pattern 不能为空".into());
    }
    if hex.len() % 2 != 0 {
        return Err("Pattern 字节必须为 1-2 位十六进制".into());
    }
    if hex.len() / 2 > 64 {
        return Err("Pattern 长度必须为 1-64 字节".into());
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().chunks(2) {
        let pair = std::str::from_utf8(pair).expect("ASCII hex");
        bytes.push(
            u8::from_str_radix(pair, 16).map_err(|_| format!("无效的 Pattern 字节: {pair}"))?,
        );
    }
    Ok(bytes)
}

fn pattern_preview(pattern: &[u8]) -> String {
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

fn parse_fill_word(text: &str) -> Result<u16, String> {
    let trimmed = text.trim();
    let value = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if value.is_empty() {
        return Err("填充字为空".to_string());
    }
    if value.len() > 4 || !value.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err("填充字必须为 1-4 位十六进制（如 FFFF 或 1234）".to_string());
    }
    u16::from_str_radix(value, 16).map_err(|_| "填充字无效".to_string())
}

fn effective_fill_range(
    range: ByteRange,
    pattern: FillPattern,
    region_len: u64,
) -> Option<ByteRange> {
    match pattern {
        FillPattern::Word(_) => {
            let start = range.offset & !1;
            let len = (range.len / 2) * 2;
            if len == 0 {
                return None;
            }
            let end = start.checked_add(len)?;
            if end > region_len {
                return None;
            }
            Some(ByteRange::new(start, len))
        }
        FillPattern::Byte(_) | FillPattern::Random => Some(range),
    }
}

fn parse_hex_bytes(text: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    for token in text.split(|ch: char| ch.is_whitespace() || ch == ',' || ch == ';') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let token = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
            .unwrap_or(token);
        if token.is_empty() || token.len() > 2 || !token.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(format!("无效的十六进制字节: {token}"));
        }
        bytes.push(u8::from_str_radix(token, 16).map_err(|_| "无效的十六进制字节".to_string())?);
    }
    Ok(bytes)
}

fn format_hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_u32_from_text(text: &str) -> Result<u32, String> {
    let value = parse_num(text)?;
    u32::try_from(value).map_err(|_| "序列号超出 32 位范围".to_string())
}

fn parse_bounded_hex_bytes(text: &str, label: &str) -> Result<Vec<u8>, String> {
    let data = parse_hex_bytes(text)?;
    if data.is_empty() || data.len() > 43 {
        return Err(format!("{label}数据长度必须为 1-43 字节"));
    }
    Ok(data)
}

fn validate_save_range(state: &SaveRangeDialogState, buffer_len: u64) -> Result<ByteRange, String> {
    if buffer_len == 0 {
        return Err("缓冲区不可用".into());
    }
    let (first, second) = match state.mode {
        RangeInputMode::OffsetLength => (&state.offset_text, &state.length_text),
        RangeInputMode::StartEnd => (&state.start_text, &state.end_text),
    };
    let range = parse_range_inputs(state.mode, first, second)?;
    range
        .validate(buffer_len, "保存")
        .map_err(|err| err.to_string())?;
    Ok(range)
}

fn validate_load_at_offset(
    state: &LoadAtOffsetDialogState,
    buffer_len: u64,
) -> Result<u64, String> {
    let offset = parse_num(&state.offset_text)?;
    if buffer_len == 0 {
        return Err("写入缓冲不可用".into());
    }
    if state.span_len == 0 {
        return Err("文件不包含数据".into());
    }
    if offset >= buffer_len {
        return Err(format!(
            "偏移 0x{offset:X} 超出写入缓冲长度 0x{buffer_len:X}"
        ));
    }
    if !state.insert {
        let end = offset
            .checked_add(state.span_len)
            .ok_or_else(|| "偏移 + 文件长度溢出".to_string())?;
        if end > buffer_len {
            return Err(format!(
                "文件范围 0x{offset:X}..0x{end:X} 超出写入缓冲长度 0x{buffer_len:X}"
            ));
        }
    }
    Ok(offset)
}

fn parse_num(text: &str) -> Result<u64, String> {
    let s = text.trim().replace('_', "");
    if s.is_empty() {
        return Err("数值为空".to_string());
    }
    let lower = s.to_ascii_lowercase();
    let strip_unit = |unit: &str| lower.strip_suffix(unit).map(|prefix| prefix.trim_end());
    let (number, multiplier) = if let Some(n) = strip_unit("kib").or_else(|| strip_unit("k")) {
        (n, 1024u64)
    } else if let Some(n) = strip_unit("mib").or_else(|| strip_unit("m")) {
        (n, 1024 * 1024)
    } else if let Some(n) = strip_unit("gib").or_else(|| strip_unit("g")) {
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
    fn status_clock_uses_zero_padded_mm_ss_without_units() {
        assert_eq!(format_status_clock(0), "00:00");
        assert_eq!(format_status_clock(59_999), "00:59");
        assert_eq!(format_status_clock(116_000), "01:56");
        assert_eq!(format_status_clock(6_000_000), "100:00");
    }

    #[test]
    fn status_words_and_rate_categories_follow_progress_phase() {
        assert_eq!(status_word_from_label("自动探测"), "自动检测");
        assert_eq!(status_word_from_label("读取"), "读取中");
        assert_eq!(status_word_from_label("差速写入"), "写入中");
        assert_eq!(status_word_from_label("擦除"), "擦除中");
        assert_eq!(status_word_from_label("校验"), "校验中");
        assert_eq!(progress_io_kind("reading", ""), Some(ProgressIoKind::Read));
        assert_eq!(
            progress_io_kind("verifying", ""),
            Some(ProgressIoKind::Read)
        );
        assert_eq!(
            progress_io_kind("programming", ""),
            Some(ProgressIoKind::Write)
        );
        assert_eq!(
            progress_io_kind("copying", "读取源芯片"),
            Some(ProgressIoKind::Read)
        );
        assert_eq!(
            progress_io_kind("copying", "目标 RMW 差分写入"),
            Some(ProgressIoKind::Write)
        );
        assert_eq!(
            progress_status_word_for_phase("copying", "校验目标芯片"),
            Some("校验中")
        );
        assert_eq!(
            progress_status_word_for_phase("copying", "目标 RMW 差分写入"),
            Some("写入中")
        );
    }

    #[test]
    fn chip_selection_updates_or_inserts_row_in_candidate_list() {
        let row = |id: usize| ChipRow {
            id,
            family: ChipFamily::SpiNor,
            size: 0,
            voltage: Voltage::V3_3,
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
        assert_eq!(parse_num("512KiB"), Ok(0x80000));
        assert_eq!(parse_num("1 MiB"), Ok(0x10_0000));
        assert_eq!(parse_num("0x10 KiB"), Ok(0x4000));
        assert_eq!(parse_num("2GiB"), Ok(2 * 1024 * 1024 * 1024));
        assert!(parse_num("1 2").is_err());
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
    fn pattern_fill_parser_accepts_byte_sequences_and_rejects_invalid() {
        assert_eq!(parse_pattern_fill_bytes("FF"), Ok(vec![0xFF]));
        assert_eq!(parse_pattern_fill_bytes("AA55"), Ok(vec![0xAA, 0x55]));
        assert_eq!(
            parse_pattern_fill_bytes("0xAA, 0x55-55:AA_01 02"),
            Ok(vec![0xAA, 0x55, 0x55, 0xAA, 0x01, 0x02])
        );
        assert!(parse_pattern_fill_bytes("").is_err());
        assert!(parse_pattern_fill_bytes("   ").is_err());
        assert!(parse_pattern_fill_bytes("GG").is_err());
        assert!(parse_pattern_fill_bytes("AA 55 A").is_err());
        assert!(parse_pattern_fill_bytes("A").is_err());
        assert!(parse_pattern_fill_bytes("AA".repeat(65).as_str()).is_err());
    }

    #[test]
    fn pattern_dialog_range_validation_syncs_pairs_and_checks_limits() {
        let fill = PatternFillDialogState {
            mode: RangeInputMode::StartEnd,
            offset_text: "0x10".into(),
            length_text: "0x20".into(),
            start_text: "0x10".into(),
            end_text: "0x30".into(),
            pattern_text: "AA 55".into(),
        };
        assert_eq!(
            validate_pattern_fill_state(&fill, 0x100),
            Ok((ByteRange::new(0x10, 0x20), vec![0xAA, 0x55]))
        );
        let invalid = PatternFillDialogState {
            end_text: "0x101".into(),
            ..fill.clone()
        };
        assert!(validate_pattern_fill_state(&invalid, 0x100).is_err());
        let check = PatternCheckDialogState {
            mode: RangeInputMode::OffsetLength,
            offset_text: "0x20".into(),
            length_text: "0x10".into(),
            start_text: "0x20".into(),
            end_text: "0x30".into(),
            dword: true,
            value_text: "12345678".into(),
        };
        assert_eq!(
            validate_pattern_check_range(&check, 0x100),
            Ok(ByteRange::new(0x20, 0x10))
        );
        assert_eq!(
            parse_range_inputs(RangeInputMode::StartEnd, &check.start_text, &check.end_text),
            Ok(ByteRange::new(0x20, 0x10))
        );
        let bad = PatternCheckDialogState {
            length_text: "0x0".into(),
            ..check
        };
        assert!(validate_pattern_check_range(&bad, 0x100).is_err());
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
    fn ch341a_and_ch347_1v8_profiles_require_warning() {
        for transport in 1..=3 {
            assert!(profile_requires_1v8_warning(
                transport,
                "ch341a_1v8_adapter"
            ));
            assert!(!profile_requires_1v8_warning(transport, "ch341a_3v3"));
            assert!(!profile_requires_1v8_warning(
                transport,
                "ch347_1v8_adapter"
            ));
        }
        assert!(profile_requires_1v8_warning(6, "ch347_1v8_adapter"));
        assert!(!profile_requires_1v8_warning(6, "ch347_3v3"));
        assert!(!profile_requires_1v8_warning(6, "ch341a_1v8_adapter"));
        assert!(!profile_requires_1v8_warning(0, "ch341a_1v8_adapter"));
        assert!(!profile_requires_1v8_warning(4, "ch347_1v8_adapter"));
        assert_eq!(one_point_eight_profile_id(0), None);
        for transport in 1..=3 {
            assert_eq!(
                one_point_eight_profile_id(transport),
                Some("ch341a_1v8_adapter")
            );
        }
        assert_eq!(one_point_eight_profile_id(6), Some("ch347_1v8_adapter"));
        assert_eq!(one_point_eight_profile_id(4), None);
        assert_eq!(one_point_eight_profile_id(7), None);
    }

    #[test]
    fn programmer_tab_strip_fits_four_fixed_width_boxes() {
        assert_eq!(PROGRAMMER_TAB_COUNT, 4);
        let boxes_width = PROGRAMMER_TAB_COUNT as f64 * PROGRAMMER_TAB_WIDTH
            + (PROGRAMMER_TAB_COUNT - 1) as f64 * PROGRAMMER_TAB_SPACING;
        assert!(PROGRAMMER_TAB_STRIP_WIDTH >= boxes_width + 4.0);
        assert!(PROGRAMMER_TAB_STRIP_WIDTH <= boxes_width + 8.0);
    }

    #[test]
    fn auto_probe_assigns_multi_devices_to_sequential_tabs() {
        // A single device stays in the tab the user is currently viewing.
        assert_eq!(auto_probe_next_tab(2, 0, true), 2);
        // Multiple devices fill tabs 1..4 sequentially regardless of the
        // tab that started the probe.
        assert_eq!(auto_probe_next_tab(3, 0, false), 0);
        assert_eq!(auto_probe_next_tab(3, 1, false), 1);
        assert_eq!(auto_probe_next_tab(0, 2, false), 2);
        assert_eq!(auto_probe_next_tab(0, 3, false), 3);
        assert_eq!(auto_probe_next_tab(0, 9, false), PROGRAMMER_TAB_COUNT - 1);
    }

    #[test]
    fn board_selector_only_shows_for_multi_profile_transports() {
        assert!(!transport_shows_profile_selector(0));
        assert!(transport_shows_profile_selector(1));
        assert!(transport_shows_profile_selector(2));
        assert!(transport_shows_profile_selector(3));
        assert!(!transport_shows_profile_selector(4));
        assert!(!transport_shows_profile_selector(5));
        assert!(transport_shows_profile_selector(6));
        assert!(!transport_shows_profile_selector(7));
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
        assert_eq!(profiles_for_transport(6)[0].id, "ch347_3v3");
        assert_eq!(profiles_for_transport(7)[0].id, "xtw3");
        assert!(!transport_shows_profile_selector(8));
        assert_eq!(transport_backend(6), Some(DriverBackend::Ch347));
        assert_eq!(transport_backend(7), Some(DriverBackend::Xtw3));
        assert_eq!(transport_backend(8), Some(DriverBackend::MinproI));
        assert_eq!(transport_backend(9), Some(DriverBackend::Ezp2025));
        assert_eq!(profiles_for_transport(8)[0].id, "minproi");
        assert_eq!(profiles_for_transport(9)[0].id, "ezp2025_3v3");
        for backend in DriverBackend::ALL {
            let index = backend_transport_index(backend);
            assert_eq!(transport_backend(index), Some(backend));
            assert_eq!(profiles_for_transport(index), profiles_for_backend(backend));
        }
        assert!(transport_shows_profile_selector(9));
        assert_eq!(one_point_eight_profile_id(9), Some("ezp2025_1v8_adapter"));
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

    #[test]
    fn chip_candidate_text_width_matches_segoe_metrics() {
        for (text, expected) in [
            (
                "XM25QW256C / XM25RH256C · SPI NOR · 32.00 MiB · 3.3 V",
                352.2,
            ),
            (
                "W25Q128.JW.DTR / W25Q128JWxM-DTR · SPI NOR · 16.00 MiB · 1.8 V",
                413.2,
            ),
            ("W25Q80 · SPI NOR · 1.00 MiB · 3.3 V", 214.4),
        ] {
            let measured = chip_row_text_width(text);
            assert!(
                (measured - expected).abs() < 1.5,
                "{text:?}: estimated {measured:.1} DIP vs measured {expected:.1} DIP"
            );
        }
    }

    #[test]
    fn ezp_speed_selector_maps_auto_train_and_vendor_indices() {
        assert_eq!(ezp_speed_selector_index(false, 0), 1);
        assert_eq!(ezp_speed_selector_index(false, 7), 8);
        assert_eq!(ezp_speed_selector_index(false, 99), 8);
        assert_eq!(ezp_speed_selector_index(true, 3), 0);

        assert_eq!(ezp_speed_index_from_selector(0), None);
        assert_eq!(ezp_speed_index_from_selector(1), Some(0));
        assert_eq!(ezp_speed_index_from_selector(8), Some(7));
        assert_eq!(ezp_speed_index_from_selector(99), Some(7));
        assert_eq!(EZP_SPEED_LABELS[0], "12MHz");
        assert_eq!(EZP_SPEED_LABELS[7], "95KHz");
    }
}
