// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure layout computation for the workbench window.
//!
//! Given the client size and a few model-derived flags, this produces every
//! painted region and native-widget rectangle. Keeping it free of Winio types
//! (other than geometry primitives) lets the tests verify the breakpoints,
//! compact modes and non-overlap at the two reference window sizes.

#![allow(dead_code)] // Reusable API exercised by tests and reserved for engine wiring.
use winio::primitive::{Point, Rect, Size};

use crate::i18n::Key;
use crate::model::{Action, Tool};

pub const OUTER: f64 = 8.0;
pub const COLUMN_GAP: f64 = 8.0;
pub const PANEL_GAP: f64 = 6.0;
pub const DUAL_HEX_MIN_WIDTH: f64 = 1128.0;
pub const NARROW_RIGHT_MIN_WIDTH: f64 = 900.0;
pub const MIN_WINDOW_WIDTH: f64 = 1024.0;
pub const MIN_WINDOW_HEIGHT: f64 = 680.0;

/// Convenience accessors for euclid's `Rect` (which exposes `origin`/`size`).
pub trait RectExt {
    fn x(&self) -> f64;
    fn y(&self) -> f64;
    fn right(&self) -> f64;
    fn bottom(&self) -> f64;
}

impl RectExt for Rect {
    fn x(&self) -> f64 {
        self.origin.x
    }
    fn y(&self) -> f64 {
        self.origin.y
    }
    fn right(&self) -> f64 {
        self.origin.x + self.size.width
    }
    fn bottom(&self) -> f64 {
        self.origin.y + self.size.height
    }
}

pub fn point_in(r: Rect, p: Point) -> bool {
    p.x >= r.x() && p.x < r.x() + r.width() && p.y >= r.y() && p.y < r.y() + r.height()
}

fn mk_rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect::new(Point::new(x, y), Size::new(w.max(0.0), h.max(0.0)))
}

fn inset(r: Rect, dx: f64, dy: f64) -> Rect {
    mk_rect(
        r.x() + dx,
        r.y() + dy,
        r.width() - 2.0 * dx,
        r.height() - 2.0 * dy,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BandMode {
    SingleRow,
    TwoRows,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayKind {
    None,
    More,
    Advanced,
    Confirm,
    Fill,
    Pattern,
    ReadBoostRisk,
    FirmwareConfirm,
    ChipDetails,
    HexMenu,
}

#[derive(Clone, Debug)]
pub struct LayoutFlags {
    pub busy: bool,
    pub xtw5: bool,
    pub force_single: bool,
    pub has_notice: bool,
    pub auto_panel: bool,
    pub security_view: bool,
    pub security_registers: usize,
    pub spare_available: bool,
    pub has_detection: bool,
    pub multiple_candidates: bool,
    pub overlay: OverlayKind,
    pub hex_menu: Option<(f64, f64)>,
}

impl Default for LayoutFlags {
    fn default() -> Self {
        Self {
            busy: false,
            xtw5: true,
            force_single: false,
            has_notice: false,
            auto_panel: false,
            security_view: false,
            security_registers: 0,
            spare_available: false,
            has_detection: false,
            multiple_candidates: false,
            overlay: OverlayKind::None,
            hex_menu: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ConnectionLayout {
    pub rect: Rect,
    pub mode: BandMode,
    pub interface_combo: Rect,
    pub profile_combo: Rect,
    pub device: Rect,
    pub auto: Rect,
    pub connect: Rect,
    pub disconnect: Rect,
    pub refresh: Rect,
    pub pin: Rect,
    pub channel_label: Rect,
    pub channel: Rect,
    pub speed_label: Rect,
    pub train: Rect,
    pub speed: Rect,
    pub read_boost: Rect,
    pub write_boost: Rect,
    pub vcc_label: Rect,
    pub vcc: Rect,
    pub firmware: Rect,
    pub lang: Rect,
    pub status: Rect,
}

#[derive(Clone, Debug)]
pub struct AutoPanelLayout {
    pub rect: Rect,
    pub title: Rect,
    pub check_id: Rect,
    pub check_erase: Rect,
    pub check_blank: Rect,
    pub check_write: Rect,
    pub check_verify: Rect,
    pub start: Rect,
}

#[derive(Clone, Debug)]
pub struct LeftLayout {
    pub rect: Rect,
    pub chip_panel: Rect,
    pub info_panel: Rect,
    pub options_panel: Rect,
    pub detect: Rect,
    pub chip_type: Rect,
    pub search: Rect,
    pub find: Rect,
    pub detect_nor: Rect,
    pub detect_nand: Rect,
    pub detect_i2c: Rect,
    pub detection_summary: Option<Rect>,
    pub detection_candidates: Option<Rect>,
    pub candidates_list: Rect,
    pub opt_verify: Rect,
    pub opt_diff: Rect,
    pub opt_skip: Rect,
    pub benchmark: Rect,
    pub chip_details: Rect,
    pub compact: bool,
}

#[derive(Clone, Debug)]
pub struct RangeLayout {
    pub rect: Rect,
    pub mode: Rect,
    pub offset: Rect,
    pub length: Rect,
    pub fill: Rect,
    pub jump: Rect,
    pub offset_label: Option<Rect>,
    pub length_label: Option<Rect>,
    pub view_toggle: Option<Rect>,
    pub labels: bool,
}

/// Tab row targets matching legacy `HexTab`: main storage, optional spare
/// plane and one tab per security register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabTarget {
    Main,
    Spare,
    Security(usize),
}

#[derive(Clone, Debug)]
pub struct SecurityActionRects {
    pub read: Rect,
    pub write: Rect,
    pub erase: Rect,
}

#[derive(Clone, Debug)]
pub struct TabStripLayout {
    pub rect: Rect,
    pub tabs: Vec<(TabTarget, Rect)>,
    pub copy_read_to_write: Rect,
    pub security_actions: Option<SecurityActionRects>,
}

#[derive(Clone, Debug)]
pub enum HexLayout {
    Dual { write: Rect, read: Rect },
    Single { rect: Rect },
}

impl HexLayout {
    pub fn contains(&self, r: Rect) -> bool {
        match self {
            Self::Dual { write, read } => *write == r || *read == r,
            Self::Single { rect: b } => *b == r,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BottomLayout {
    pub log: Rect,
    pub results: Rect,
    pub stacked: bool,
}

#[derive(Clone, Debug)]
pub struct RightLayout {
    pub rect: Rect,
    pub range: RangeLayout,
    pub tab_strip: TabStripLayout,
    pub hex: Rect,
    pub hex_layout: HexLayout,
    pub selection: Rect,
    pub bottom: BottomLayout,
    pub single_view: bool,
}

// Dialog layout variants carry many `Rect`s by value; they are built once per
// paint and not hot enough to justify boxed fields everywhere.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum OverlayLayout {
    None,
    More {
        panel: Rect,
        title: Rect,
        close: Rect,
        items: Vec<(Action, Rect)>,
    },
    Confirm {
        panel: Rect,
        title: Rect,
        body: Rect,
        info: Rect,
        accept: Rect,
        cancel: Rect,
    },
    Fill {
        panel: Rect,
        title: Rect,
        mode: Rect,
        pattern: Rect,
        target_hint: Rect,
        offset_label: Rect,
        offset: Rect,
        length_label: Rect,
        length: Rect,
        start_label: Rect,
        start: Rect,
        end_label: Rect,
        end: Rect,
        value_label: Rect,
        value: Rect,
        hint: Rect,
        summary: Rect,
        accept: Rect,
        cancel: Rect,
    },
    Pattern {
        panel: Rect,
        title: Rect,
        info: Rect,
        dword: Rect,
        value_label: Rect,
        value: Rect,
        hint: Rect,
        summary: Rect,
        accept: Rect,
        cancel: Rect,
    },
    Dialog {
        panel: Rect,
        title: Rect,
        body: Rect,
        accept: Rect,
        cancel: Rect,
    },
    ChipDetails {
        panel: Rect,
        title: Rect,
        body: Rect,
        close: Rect,
    },
    HexMenu {
        panel: Rect,
        fill: Rect,
        insert_paste: Rect,
        select_all: Rect,
    },
    Advanced {
        panel: Rect,
        title: Rect,
        close: Rect,
        items: Vec<(Action, Rect)>,
    },
}

/// Entries shown in the "Advanced settings" overlay.
pub const ADVANCED_ITEMS: &[(Action, Key, Key)] = &[
    (
        Action::ToggleErasePreserveOutside,
        Key::OptErasePreserveOutside,
        Key::OptErasePreserveOutsideHint,
    ),
    (
        Action::ToggleForceSlowVerify,
        Key::OptForceSlowVerify,
        Key::OptForceSlowVerifyHint,
    ),
];

/// Entries shown in the "More tools" overlay.
pub const MORE_ITEMS: &[(Action, Key)] = &[
    (Action::PreviewPlan, Key::MiPreviewPlan),
    (Action::PatternCheck, Key::MiPatternCheck),
    (Action::Benchmark, Key::Benchmark),
    (Action::DetectNor, Key::DetectNor),
    (Action::DetectNand, Key::DetectNand),
    (Action::ProbeI2c, Key::ProbeI2c),
    (Action::MassCopy, Key::MiMassCopy),
    (Action::ToggleCopyDirection, Key::MiCopyDirection),
    (Action::FirmwareUpgrade, Key::MiFwUpgrade),
    (Action::SaveSelection, Key::MiSaveSelection),
    (Action::SaveBackupDir, Key::MiSaveBackupDir),
    (Action::SaveReadBuffer, Key::MiSaveReadBuffer),
    (Action::CopyReadToWrite, Key::MiCopyReadToWrite),
    (Action::ClearRead, Key::MiClearRead),
    (Action::InsertPaste, Key::MiInsertPaste),
    (Action::FillDialog, Key::MiFillDialog),
    (Action::SelectAll, Key::MiSelectAll),
    (Action::DeviceDetails, Key::MiDeviceDetails),
    (Action::OpenChipDetails, Key::MiChipDetails),
    (Action::Advanced, Key::MiAdvanced),
    (Action::LoadDemo, Key::MiLoadDemo),
    (Action::ClearAll, Key::MiClearAll),
];

#[derive(Clone, Debug)]
pub struct Layout {
    pub size: Size,
    pub compact: bool,
    pub connection: ConnectionLayout,
    pub notice: Option<Rect>,
    pub toolbar: Rect,
    pub toolbar_buttons: Vec<(Tool, Rect)>,
    pub toolbar_separators: Vec<Rect>,
    pub auto_panel: Option<AutoPanelLayout>,
    pub left: LeftLayout,
    pub right: RightLayout,
    pub footer: Rect,
    pub content_width: f64,
    pub overlay: OverlayLayout,
}

impl Layout {
    pub fn compute(size: Size, flags: &LayoutFlags, tool_widths: &[f64; 12]) -> Self {
        let width = size.width.max(320.0);
        let height = size.height.max(320.0);
        let compact = height < 750.0;
        let band_h = 68.0;
        let notice_h = if compact { 24.0 } else { 26.0 };
        let toolbar_h = if compact { 34.0 } else { 36.0 };
        let footer_h = if compact { 30.0 } else { 32.0 };

        let mut y = OUTER;
        let connection_rect = mk_rect(OUTER, y, width - 2.0 * OUTER, band_h);
        y += band_h;

        let notice = if flags.has_notice {
            y += 4.0;
            let r = mk_rect(OUTER, y, width - 2.0 * OUTER, notice_h);
            y += notice_h;
            Some(r)
        } else {
            None
        };

        y += 4.0;
        let toolbar = mk_rect(OUTER, y, width - 2.0 * OUTER, toolbar_h);
        y += toolbar_h;

        let auto_panel = if flags.auto_panel {
            y += 4.0;
            let auto_h = if compact { 32.0 } else { 34.0 };
            let r = mk_rect(OUTER, y, width - 2.0 * OUTER, auto_h);
            y += auto_h;
            Some(compute_auto_panel(r))
        } else {
            None
        };
        let main_top = y + 6.0;

        let footer = mk_rect(
            OUTER,
            height - OUTER - footer_h,
            width - 2.0 * OUTER,
            footer_h,
        );
        let main_bottom = footer.y() - 6.0;
        let main_h = (main_bottom - main_top).max(0.0);

        let connection = compute_connection(connection_rect, flags.xtw5);
        let (toolbar_buttons, toolbar_separators) =
            compute_toolbar(toolbar, flags.busy, compact, tool_widths);

        let left_w = (width * 0.215).clamp(280.0, 328.0);
        let left_rect = mk_rect(OUTER, main_top, left_w, main_h);
        let left = compute_left(left_rect, flags);
        let right_x = OUTER + left_w + COLUMN_GAP;
        let right_w = (width - OUTER - right_x).max(0.0);
        let right_rect = mk_rect(right_x, main_top, right_w, main_h);
        let single_view = flags.force_single || width < DUAL_HEX_MIN_WIDTH;
        let right = compute_right(right_rect, compact, single_view, height, flags);
        let overlay = compute_overlay(Size::new(width, height), flags.overlay, flags);

        Self {
            size: Size::new(width, height),
            compact,
            connection,
            notice,
            toolbar,
            toolbar_buttons,
            toolbar_separators,
            auto_panel,
            left,
            right,
            footer,
            content_width: width - 2.0 * OUTER,
            overlay,
        }
    }

    /// Painted jump-to-mismatch button in the results pane header.
    pub fn results_jump_rect(&self) -> Rect {
        let r = self.right.bottom.results;
        let w = 142.0_f64.min((r.width() - 20.0).max(0.0));
        mk_rect(r.x() + r.width() - 10.0 - w, r.y() + 5.0, w, 20.0)
    }

    pub fn notice_close_rect(&self) -> Rect {
        let Some(r) = self.notice else {
            return mk_rect(0.0, 0.0, 0.0, 0.0);
        };
        let size = 22.0;
        mk_rect(
            r.x() + r.width() - 8.0 - size,
            r.y() + (r.height() - size) / 2.0,
            size,
            size,
        )
    }

    pub fn log_body_rect(&self) -> Rect {
        pane_body(self.right.bottom.log)
    }

    pub fn results_body_rect(&self) -> Rect {
        pane_body(self.right.bottom.results)
    }

    pub fn log_latest_rect(&self) -> Rect {
        let r = self.right.bottom.log;
        let w = 68.0_f64.min((r.width() - 20.0).max(0.0));
        mk_rect(r.x() + r.width() - 10.0 - w, r.y() + 4.0, w, 20.0)
    }

    pub fn results_latest_rect(&self, jump_visible: bool) -> Rect {
        let r = self.right.bottom.results;
        let w = 68.0_f64.min((r.width() - 20.0).max(0.0));
        let right = if jump_visible {
            (self.results_jump_rect().x() - 6.0).max(r.x() + 10.0 + w)
        } else {
            r.x() + r.width() - 10.0
        };
        mk_rect(right - w, r.y() + 4.0, w, 20.0)
    }

    pub fn log_scrollbar_rect(&self) -> Rect {
        pane_scrollbar(self.log_body_rect())
    }

    pub fn results_scrollbar_rect(&self) -> Rect {
        pane_scrollbar(self.results_body_rect())
    }

    pub fn footer_cancel_rect(&self) -> Rect {
        let r = self.footer;
        let w = 52.0;
        let h = 20.0;
        let cy = r.y() + r.height() / 2.0;
        mk_rect(r.x() + r.width() - 12.0 - w, cy - h / 2.0, w, h)
    }

    pub fn tool_at(&self, p: Point) -> Option<Tool> {
        self.toolbar_buttons
            .iter()
            .find(|(_, r)| point_in(*r, p))
            .map(|(t, _)| *t)
    }

    pub fn tab_at(&self, p: Point) -> Option<TabTarget> {
        self.right
            .tab_strip
            .tabs
            .iter()
            .find(|(_, r)| point_in(*r, p))
            .map(|(target, _)| *target)
    }

    pub fn tab_strip_action_at(&self, p: Point) -> Option<crate::model::UiAction> {
        if point_in(self.right.tab_strip.copy_read_to_write, p) {
            return Some(crate::model::UiAction::CopyReadToWrite);
        }
        None
    }

    pub fn range_action_at(&self, p: Point) -> Option<crate::model::UiAction> {
        let r = &self.right.range;
        if point_in(r.mode, p) {
            return Some(crate::model::UiAction::ToggleRangeMode);
        }
        if point_in(r.fill, p) {
            return Some(crate::model::UiAction::FillAll);
        }
        if point_in(r.jump, p) {
            return Some(crate::model::UiAction::Jump);
        }
        if let Some(t) = r.view_toggle
            && point_in(t, p)
        {
            return Some(crate::model::UiAction::ToggleView);
        }
        None
    }

    pub fn hex_panel_at(
        &self,
        p: Point,
        active_side: crate::hex::HexSide,
    ) -> Option<(crate::hex::HexSide, Rect)> {
        use crate::hex::HexSide;
        match &self.right.hex_layout {
            HexLayout::Dual { write, read } => {
                if point_in(*write, p) {
                    Some((HexSide::Write, *write))
                } else if point_in(*read, p) {
                    Some((HexSide::Read, *read))
                } else {
                    None
                }
            }
            HexLayout::Single { rect } => {
                if point_in(*rect, p) {
                    Some((active_side, *rect))
                } else {
                    None
                }
            }
        }
    }

    pub fn hex_panel_rect(&self, side: crate::hex::HexSide) -> Option<Rect> {
        use crate::hex::HexSide;
        match &self.right.hex_layout {
            HexLayout::Dual { write, read } => Some(match side {
                HexSide::Write => *write,
                HexSide::Read => *read,
            }),
            HexLayout::Single { rect } => Some(*rect),
        }
    }

    pub fn overlay_open(&self) -> bool {
        !matches!(self.overlay, OverlayLayout::None)
    }

    /// Scrollable body rect for dialogs that use the shared overlay scroller.
    pub fn overlay_body_rect(&self) -> Option<Rect> {
        match &self.overlay {
            OverlayLayout::Confirm { body, .. }
            | OverlayLayout::Dialog { body, .. }
            | OverlayLayout::ChipDetails { body, .. } => Some(*body),
            _ => None,
        }
    }

    pub fn more_action_at(&self, p: Point) -> Option<Action> {
        let items = match &self.overlay {
            OverlayLayout::More { items, .. } | OverlayLayout::Advanced { items, .. } => items,
            _ => return None,
        };
        items.iter().find(|(_, r)| point_in(*r, p)).map(|(a, _)| *a)
    }

    pub fn overlay_info_at(&self, p: Point) -> bool {
        match &self.overlay {
            OverlayLayout::Confirm { info, .. } => point_in(*info, p),
            _ => false,
        }
    }

    pub fn overlay_primary_at(&self, p: Point) -> bool {
        match &self.overlay {
            OverlayLayout::Confirm { accept, .. }
            | OverlayLayout::Fill { accept, .. }
            | OverlayLayout::Pattern { accept, .. }
            | OverlayLayout::Dialog { accept, .. } => point_in(*accept, p),
            _ => false,
        }
    }

    pub fn overlay_cancel_at(&self, p: Point) -> bool {
        match &self.overlay {
            OverlayLayout::Confirm { cancel, .. }
            | OverlayLayout::Fill { cancel, .. }
            | OverlayLayout::Pattern { cancel, .. }
            | OverlayLayout::Dialog { cancel, .. } => point_in(*cancel, p),
            _ => false,
        }
    }

    pub fn overlay_close_at(&self, p: Point) -> bool {
        match &self.overlay {
            OverlayLayout::More { close, .. }
            | OverlayLayout::Advanced { close, .. }
            | OverlayLayout::ChipDetails { close, .. } => point_in(*close, p),
            _ => false,
        }
    }

    pub fn hex_menu_action_at(&self, p: Point) -> Option<Action> {
        let OverlayLayout::HexMenu {
            fill,
            insert_paste,
            select_all,
            ..
        } = &self.overlay
        else {
            return None;
        };
        if point_in(*fill, p) {
            Some(Action::FillDialog)
        } else if point_in(*insert_paste, p) {
            Some(Action::InsertPaste)
        } else if point_in(*select_all, p) {
            Some(Action::SelectAll)
        } else {
            None
        }
    }

    pub fn fill_mode_at(&self, p: Point) -> bool {
        matches!(&self.overlay, OverlayLayout::Fill { mode, .. } if point_in(*mode, p))
    }

    pub fn fill_pattern_at(&self, p: Point) -> bool {
        matches!(&self.overlay, OverlayLayout::Fill { pattern, .. } if point_in(*pattern, p))
    }

    pub fn fill_field_at(&self, p: Point) -> Option<crate::model::FillField> {
        use crate::model::FillField;
        let OverlayLayout::Fill {
            offset,
            length,
            start,
            end,
            value,
            ..
        } = &self.overlay
        else {
            return None;
        };
        if point_in(*offset, p) {
            Some(FillField::Offset)
        } else if point_in(*length, p) {
            Some(FillField::Length)
        } else if point_in(*start, p) {
            Some(FillField::Start)
        } else if point_in(*end, p) {
            Some(FillField::End)
        } else if point_in(*value, p) {
            Some(FillField::Value)
        } else {
            None
        }
    }
}

fn compute_connection(rect: Rect, xtw5: bool) -> ConnectionLayout {
    // Two fixed rows keep every parity control visible without clipping at the
    // minimum 1024 px width.
    let row1_y = rect.y() + 5.0;
    let row2_y = rect.y() + 35.0;
    let h = 24.0;
    let inner_left = rect.x() + 9.0;
    let inner_right = rect.x() + rect.width() - 9.0;
    let gap = 5.0;

    // Row 1: interface, profile, device, probe/connect group, language, pin.
    let pin_w = 54.0;
    let pin = mk_rect(inner_right - pin_w, row1_y, pin_w, h);
    let lang_w = 50.0;
    let lang = mk_rect(pin.x() - gap - lang_w, row1_y, lang_w, h);
    let refresh_w = 66.0;
    let disconnect_w = 92.0;
    let connect_w = 74.0;
    let auto_w = 100.0;
    let right_group_w = auto_w + gap + connect_w + gap + disconnect_w + gap + refresh_w;
    let auto = mk_rect(lang.x() - gap - right_group_w, row1_y, auto_w, h);
    let connect = mk_rect(auto.right() + gap, row1_y, connect_w, h);
    let disconnect = mk_rect(connect.right() + gap, row1_y, disconnect_w, h);
    let refresh = mk_rect(disconnect.right() + gap, row1_y, refresh_w, h);
    let interface_w = 136.0;
    let profile_w = 136.0;
    let interface_combo = mk_rect(inner_left, row1_y, interface_w, h);
    let profile_combo = mk_rect(interface_combo.right() + gap, row1_y, profile_w, h);
    let device_x = profile_combo.right() + gap;
    let device_w = (auto.x() - gap - device_x).max(60.0);
    let device = mk_rect(device_x, row1_y, device_w, h);

    // Row 2: channel, speed/train/boosts, VCC, firmware, status. The XTW-5
    // controls only exist for the XTW-5 transport; other interfaces collapse
    // them and give the row to firmware/status.
    let zero = mk_rect(0.0, 0.0, 0.0, 0.0);
    let (
        channel_label,
        channel,
        speed_label,
        train,
        speed,
        read_boost,
        write_boost,
        vcc_label,
        vcc,
        firmware,
    ) = if xtw5 {
        // Row 2: channel, speed/train/boosts, VCC, firmware, status.
        let mut x = inner_left;
        let channel_label = mk_rect(x, row2_y, 50.0, h);
        x = channel_label.right() + 2.0;
        let channel = mk_rect(x, row2_y, 92.0, h);
        x = channel.right() + gap;
        let speed_label = mk_rect(x, row2_y, 44.0, h);
        x = speed_label.right() + 2.0;
        let train = mk_rect(x, row2_y, 86.0, h);
        x = train.right() + gap;
        let speed = mk_rect(x, row2_y, 92.0, h);
        x = speed.right() + gap;
        let read_boost = mk_rect(x, row2_y, 82.0, h);
        x = read_boost.right() + gap;
        let write_boost = mk_rect(x, row2_y, 82.0, h);
        x = write_boost.right() + gap;
        let vcc_label = mk_rect(x, row2_y, 28.0, h);
        x = vcc_label.right() + 2.0;
        let vcc = mk_rect(x, row2_y, 66.0, h);
        x = vcc.right() + gap;
        let firmware = mk_rect(x, row2_y, 86.0, h);
        (
            channel_label,
            channel,
            speed_label,
            train,
            speed,
            read_boost,
            write_boost,
            vcc_label,
            vcc,
            firmware,
        )
    } else {
        let firmware = mk_rect(inner_left, row2_y, 86.0, h);
        (
            zero, zero, zero, zero, zero, zero, zero, zero, zero, firmware,
        )
    };
    let x = firmware.right() + 6.0;
    let status = mk_rect(x, row2_y, (inner_right - x).max(0.0), h);

    ConnectionLayout {
        rect,
        mode: BandMode::TwoRows,
        interface_combo,
        profile_combo,
        device,
        auto,
        connect,
        disconnect,
        refresh,
        pin,
        channel_label,
        channel,
        speed_label,
        train,
        speed,
        read_boost,
        write_boost,
        vcc_label,
        vcc,
        firmware,
        lang,
        status,
    }
}

fn compute_auto_panel(rect: Rect) -> AutoPanelLayout {
    let h = 24.0;
    let cy = rect.y() + (rect.height() - h) / 2.0;
    let inner_left = rect.x() + 8.0;
    let inner_right = rect.x() + rect.width() - 8.0;
    let gap = 4.0;
    let start = mk_rect(inner_right - 98.0, cy, 98.0, h);
    let widths = [72.0, 68.0, 68.0, 68.0, 88.0]; // verify, write, blank, erase, id (right to left)
    let mut right = start.x() - 10.0;
    let mut rects = [mk_rect(0.0, 0.0, 0.0, 0.0); 5];
    for (i, w) in widths.iter().enumerate() {
        let x = right - w;
        rects[i] = mk_rect(x, cy, *w, h);
        right = x - gap;
    }
    let check_verify = rects[0];
    let check_write = rects[1];
    let check_blank = rects[2];
    let check_erase = rects[3];
    let check_id = rects[4];
    let title_w = (check_id.x() - 8.0 - inner_left).max(80.0);
    AutoPanelLayout {
        rect,
        title: mk_rect(inner_left, rect.y(), title_w, rect.height()),
        check_id,
        check_erase,
        check_blank,
        check_write,
        check_verify,
        start,
    }
}

fn compute_toolbar(
    toolbar: Rect,
    busy: bool,
    compact: bool,
    widths: &[f64; 12],
) -> (Vec<(Tool, Rect)>, Vec<Rect>) {
    let groups: &[&[Tool]] = if busy {
        &[
            &[Tool::Open, Tool::Save],
            &[Tool::Auto],
            &[
                Tool::Read,
                Tool::Blank,
                Tool::Verify,
                Tool::Program,
                Tool::Erase,
                Tool::Stop,
            ],
            &[Tool::Sfdp, Tool::BadBlock, Tool::More],
        ]
    } else {
        &[
            &[Tool::Open, Tool::Save],
            &[Tool::Auto],
            &[
                Tool::Read,
                Tool::Blank,
                Tool::Verify,
                Tool::Program,
                Tool::Erase,
            ],
            &[Tool::Sfdp, Tool::BadBlock, Tool::More],
        ]
    };
    const BTN_GAP: f64 = 4.0;
    const SEP_GAP: f64 = 8.0;
    let sep_total = 1.0 + 2.0 * SEP_GAP;
    let btn_total: f64 = groups
        .iter()
        .map(|g| {
            g.iter().map(|t| widths[t.index()]).sum::<f64>()
                + BTN_GAP * (g.len().saturating_sub(1)) as f64
        })
        .sum();
    let total = btn_total + sep_total * (groups.len() - 1) as f64;
    let avail = toolbar.width() - 4.0;
    let scale = if total > avail && total > 0.0 {
        avail / total
    } else {
        1.0
    };

    let scaled_total = total * scale;
    let mut x = toolbar.x() + ((toolbar.width() - scaled_total) / 2.0).max(2.0);
    let btn_h = if compact { 26.0 } else { 28.0 };
    let btn_y = toolbar.y() + (toolbar.height() - btn_h) / 2.0;
    let sep_h = if compact { 14.0 } else { 16.0 };
    let sep_y = toolbar.y() + (toolbar.height() - sep_h) / 2.0;

    let mut buttons = Vec::new();
    let mut separators = Vec::new();
    for (gi, group) in groups.iter().enumerate() {
        if gi > 0 {
            x += SEP_GAP * scale;
            separators.push(mk_rect(x, sep_y, 1.0, sep_h));
            x += scale + SEP_GAP * scale;
        }
        for (bi, &tool) in group.iter().enumerate() {
            if bi > 0 {
                x += BTN_GAP * scale;
            }
            let w = widths[tool.index()] * scale;
            buttons.push((tool, mk_rect(x, btn_y, w, btn_h)));
            x += w;
        }
    }
    (buttons, separators)
}

fn pane_body(r: Rect) -> Rect {
    let compact = r.height() < 80.0;
    let header_h = if compact { 20.0 } else { 24.0 };
    mk_rect(
        r.x() + 2.0,
        r.y() + header_h,
        r.width() - 4.0,
        (r.height() - header_h - 2.0).max(0.0),
    )
}

fn pane_scrollbar(body: Rect) -> Rect {
    mk_rect(
        body.x() + body.width() - 10.0,
        body.y() + 2.0,
        6.0,
        (body.height() - 4.0).max(0.0),
    )
}

fn compute_left(rect: Rect, flags: &LayoutFlags) -> LeftLayout {
    let left_compact = rect.height() < 500.0;
    let info_h = if left_compact { 66.0 } else { 88.0 };
    let options_h = if left_compact { 54.0 } else { 64.0 };
    let chip_h = (rect.height() - info_h - options_h - 2.0 * PANEL_GAP).max(160.0);
    let chip_panel = mk_rect(rect.x(), rect.y(), rect.width(), chip_h);
    let info_panel = mk_rect(
        rect.x(),
        chip_panel.y() + chip_panel.height() + PANEL_GAP,
        rect.width(),
        info_h,
    );
    let options_panel = mk_rect(
        rect.x(),
        info_panel.y() + info_panel.height() + PANEL_GAP,
        rect.width(),
        options_h,
    );

    let pad = 8.0;
    let inner_x = chip_panel.x() + pad;
    let inner_w = (chip_panel.width() - 2.0 * pad).max(40.0);
    let ctrl_h = if left_compact { 22.0 } else { 24.0 };
    let row_gap = 4.0;
    let header_y = if left_compact { 22.0 } else { 26.0 };
    let first_y = chip_panel.y() + header_y;

    // Row 1: type filter + content-sized Detect Chip.
    let detect_w = 92.0;
    let detect = mk_rect(inner_x + inner_w - detect_w, first_y, detect_w, ctrl_h);
    let chip_type = mk_rect(
        inner_x,
        first_y,
        (inner_w - detect_w - row_gap).max(40.0),
        ctrl_h,
    );

    // Row 2: search + Find.
    let search_y = first_y + ctrl_h + row_gap;
    let find_w = if left_compact { 46.0 } else { 50.0 };
    let search = mk_rect(
        inner_x,
        search_y,
        (inner_w - find_w - row_gap).max(40.0),
        ctrl_h,
    );
    let find = mk_rect(inner_x + inner_w - find_w, search_y, find_w, ctrl_h);

    // Row 3: family-specific detection, compact secondary buttons.
    let probe_y = search_y + ctrl_h + row_gap;
    let detect_h = if left_compact { 20.0 } else { 22.0 };
    let detect_gap = 4.0;
    let db_w = ((inner_w - 2.0 * detect_gap) / 3.0).max(30.0);
    let detect_nor = mk_rect(inner_x, probe_y, db_w, detect_h);
    let detect_nand = mk_rect(inner_x + db_w + detect_gap, probe_y, db_w, detect_h);
    let detect_i2c = mk_rect(
        inner_x + 2.0 * (db_w + detect_gap),
        probe_y,
        (inner_w - 2.0 * (db_w + detect_gap)).max(30.0),
        detect_h,
    );
    let mut yy = probe_y + detect_h + if left_compact { 6.0 } else { 8.0 };
    let (summary_h, summary_step, combo_h, combo_step) = if left_compact {
        (20.0, 22.0, 22.0, 24.0)
    } else {
        (26.0, 28.0, 24.0, 26.0)
    };
    let detection_summary = if flags.has_detection {
        let r = mk_rect(inner_x, yy, inner_w, summary_h);
        yy += summary_step;
        Some(r)
    } else {
        None
    };
    let detection_candidates = if flags.multiple_candidates {
        let r = mk_rect(inner_x, yy, inner_w, combo_h);
        yy += combo_step;
        Some(r)
    } else {
        None
    };
    let list_y = yy + 2.0;
    let list_h = (chip_panel.y() + chip_panel.height() - 8.0 - list_y).max(24.0);
    let candidates_list = mk_rect(inner_x, list_y, inner_w, list_h);

    let opt_pad = 8.0;
    let ox = options_panel.x() + opt_pad;
    let ow = (options_panel.width() - 2.0 * opt_pad).max(40.0);
    let benchmark_w = 92.0;
    let benchmark = if left_compact {
        mk_rect(
            options_panel.x() + options_panel.width() - 8.0 - benchmark_w,
            options_panel.y() + 3.0,
            benchmark_w,
            18.0,
        )
    } else {
        mk_rect(
            options_panel.x() + options_panel.width() - 8.0 - benchmark_w,
            options_panel.y() + 4.0,
            benchmark_w,
            20.0,
        )
    };
    // One row in both normal and compact modes; explanations live in tooltips.
    let row_h = if left_compact { 22.0 } else { 24.0 };
    let col_gap = 4.0;
    let col_w = ((ow - 2.0 * col_gap) / 3.0).max(40.0);
    let row_y = options_panel.y() + if left_compact { 30.0 } else { 34.0 };
    let opt_verify = mk_rect(ox, row_y, col_w, row_h);
    let opt_diff = mk_rect(ox + col_w + col_gap, row_y, col_w, row_h);
    let opt_skip = mk_rect(ox + 2.0 * (col_w + col_gap), row_y, col_w, row_h);

    let detail_w = if left_compact { 48.0 } else { 54.0 };
    let chip_details = if left_compact {
        mk_rect(
            info_panel.x() + info_panel.width() - 8.0 - detail_w,
            info_panel.y() + 2.0,
            detail_w,
            18.0,
        )
    } else {
        mk_rect(
            info_panel.x() + info_panel.width() - 8.0 - detail_w,
            info_panel.y() + 4.0,
            detail_w,
            20.0,
        )
    };

    LeftLayout {
        rect,
        chip_panel,
        info_panel,
        options_panel,
        detect,
        chip_type,
        search,
        find,
        detect_nor,
        detect_nand,
        detect_i2c,
        detection_summary,
        detection_candidates,
        candidates_list,
        opt_verify,
        opt_diff,
        opt_skip,
        benchmark,
        chip_details,
        compact: left_compact,
    }
}

fn compute_right(
    rect: Rect,
    compact: bool,
    single_view: bool,
    height: f64,
    flags: &LayoutFlags,
) -> RightLayout {
    let range_h = if compact { 36.0 } else { 38.0 };
    let range_rect = mk_rect(rect.x(), rect.y(), rect.width(), range_h);
    let narrow_r = rect.width() < NARROW_RIGHT_MIN_WIDTH;
    let labels = !narrow_r;
    let th = 26.0;
    let ty = range_rect.y() + (range_rect.height() - th) / 2.0;
    let mut x = range_rect.x() + 8.0;
    let mode_w = if narrow_r { 104.0 } else { 116.0 };
    let mode = mk_rect(x, ty, mode_w, th);
    x += mode_w;

    let mut offset_label = None;
    let mut length_label = None;
    let (offset, length, fill, jump) = if labels {
        x += 10.0;
        offset_label = Some(mk_rect(x, ty, 36.0, th));
        x += 36.0 + 4.0;
        let offset = mk_rect(x, ty, 92.0, th);
        x += 92.0 + 8.0;
        length_label = Some(mk_rect(x, ty, 36.0, th));
        x += 36.0 + 4.0;
        let length = mk_rect(x, ty, 92.0, th);
        x += 92.0 + 10.0;
        let fill = mk_rect(x, ty, 46.0, th);
        x += 46.0 + 6.0;
        let jump = mk_rect(x, ty, 46.0, th);
        x += 46.0;
        (offset, length, fill, jump)
    } else {
        x += 10.0;
        let offset = mk_rect(x, ty, 86.0, th);
        x += 86.0 + 6.0;
        let length = mk_rect(x, ty, 86.0, th);
        x += 86.0 + 10.0;
        let fill = mk_rect(x, ty, 44.0, th);
        x += 44.0 + 6.0;
        let jump = mk_rect(x, ty, 44.0, th);
        x += 44.0;
        (offset, length, fill, jump)
    };
    let view_toggle = (single_view && !flags.security_view).then(|| {
        let w = if labels {
            128.0
        } else {
            (rect.x() + rect.width() - 12.0 - (x + 8.0)).clamp(96.0, 124.0)
        };
        mk_rect((rect.x() + rect.width() - 8.0 - w).max(x + 8.0), ty, w, th)
    });
    let range = RangeLayout {
        rect: range_rect,
        mode,
        offset,
        length,
        fill,
        jump,
        offset_label,
        length_label,
        view_toggle,
        labels,
    };

    // Legacy hex tab row: main, optional spare and one per security register,
    // with copy-read-to-write or the security actions on the right edge.
    let strip_h = 34.0;
    let strip_rect = mk_rect(
        rect.x(),
        range_rect.y() + range_rect.height() + 6.0,
        rect.width(),
        strip_h,
    );
    let bh = 26.0;
    let by = strip_rect.y() + (strip_rect.height() - bh) / 2.0;
    let inner_right = strip_rect.x() + strip_rect.width() - 8.0;
    let erase = mk_rect(inner_right - 60.0, by, 60.0, bh);
    let write = mk_rect(erase.x() - 5.0 - 52.0, by, 52.0, bh);
    let read = mk_rect(write.x() - 5.0 - 64.0, by, 64.0, bh);
    let security_actions =
        (flags.security_registers > 0).then_some(SecurityActionRects { read, write, erase });
    let copy_read_to_write = mk_rect(inner_right - 78.0, by, 78.0, bh);

    let mut targets = vec![TabTarget::Main];
    if flags.spare_available {
        targets.push(TabTarget::Spare);
    }
    for index in 0..flags.security_registers {
        targets.push(TabTarget::Security(index));
    }
    let reserved = if flags.security_registers > 0 {
        194.0
    } else {
        78.0
    };
    let tabs_left = strip_rect.x() + 6.0;
    let tabs_right = inner_right - reserved - 8.0;
    let avail = (tabs_right - tabs_left).max(0.0);
    let gap = 4.0;
    let desired_width = |target: TabTarget| match target {
        TabTarget::Main => {
            if narrow_r {
                72.0
            } else {
                84.0
            }
        }
        TabTarget::Spare => {
            if narrow_r {
                62.0
            } else {
                74.0
            }
        }
        TabTarget::Security(_) => {
            if narrow_r {
                104.0
            } else {
                132.0
            }
        }
    };
    let n = targets.len() as f64;
    let total_gap = gap * (n - 1.0).max(0.0);
    let desired_sum: f64 = targets.iter().map(|t| desired_width(*t)).sum();
    let scale = if desired_sum > 0.0 && desired_sum + total_gap > avail {
        ((avail - total_gap).max(0.0) / desired_sum).min(1.0)
    } else {
        1.0
    };
    let mut tabs = Vec::new();
    let mut tx = tabs_left;
    for target in targets {
        let remaining = tabs_right - tx;
        if remaining < 24.0 {
            break;
        }
        let w = (desired_width(target) * scale).max(28.0).min(remaining);
        tabs.push((target, mk_rect(tx, by, w, bh)));
        tx += w + gap;
    }
    let tab_strip = TabStripLayout {
        rect: strip_rect,
        tabs,
        copy_read_to_write,
        security_actions,
    };

    finish_right(rect, range, tab_strip, compact, single_view, height)
}

fn finish_right(
    rect: Rect,
    range: RangeLayout,
    tab_strip: TabStripLayout,
    compact: bool,
    single_view: bool,
    height: f64,
) -> RightLayout {
    let narrow_r = rect.width() < NARROW_RIGHT_MIN_WIDTH;
    let hex_y = tab_strip.rect.y() + tab_strip.rect.height() + 6.0;
    let stacked = narrow_r;
    let pane_h = if stacked {
        if compact || height < 750.0 {
            62.0
        } else {
            82.0
        }
    } else {
        (rect.height() * 0.225).clamp(120.0, 150.0)
    };
    let bottom_h = if stacked { pane_h * 2.0 + 6.0 } else { pane_h };
    let bottom_y = rect.y() + rect.height() - bottom_h;
    let selection_h = if compact { 18.0 } else { 20.0 };
    let selection_y = bottom_y - 8.0 - selection_h;
    let selection = mk_rect(rect.x(), selection_y, rect.width(), selection_h);
    let hex_h = (selection_y - 4.0 - hex_y).max(80.0);
    let hex_rect = mk_rect(rect.x(), hex_y, rect.width(), hex_h);
    let hex_layout = if single_view {
        HexLayout::Single { rect: hex_rect }
    } else {
        let w = (rect.width() - 8.0) / 2.0;
        HexLayout::Dual {
            // Legacy order: read buffer on the left, write buffer on the right.
            read: mk_rect(rect.x(), hex_y, w, hex_h),
            write: mk_rect(rect.x() + w + 8.0, hex_y, w, hex_h),
        }
    };
    let bottom = if stacked {
        BottomLayout {
            log: mk_rect(rect.x(), bottom_y, rect.width(), pane_h),
            results: mk_rect(rect.x(), bottom_y + pane_h + 6.0, rect.width(), pane_h),
            stacked: true,
        }
    } else {
        let w = (rect.width() - 8.0) / 2.0;
        BottomLayout {
            log: mk_rect(rect.x(), bottom_y, w, bottom_h),
            results: mk_rect(rect.x() + w + 8.0, bottom_y, w, bottom_h),
            stacked: false,
        }
    };
    RightLayout {
        rect,
        range,
        tab_strip,
        hex: hex_rect,
        hex_layout,
        selection,
        bottom,
        single_view,
    }
}

fn centered_panel(size: Size, w: f64, h: f64) -> Rect {
    let panel_w = w.min(size.width - 24.0).max(240.0);
    let panel_h = h.min(size.height - 24.0).max(160.0);
    mk_rect(
        ((size.width - panel_w) / 2.0).max(0.0),
        ((size.height - panel_h) / 2.0).max(0.0),
        panel_w,
        panel_h,
    )
}

fn dialog_buttons(panel: Rect, accept_w: f64) -> (Rect, Rect) {
    let bh = 32.0;
    let by = panel.bottom() - 16.0 - bh;
    let cancel_w = 98.0;
    let accept = mk_rect(panel.right() - 16.0 - accept_w, by, accept_w, bh);
    let cancel = mk_rect(accept.x() - 10.0 - cancel_w, by, cancel_w, bh);
    (accept, cancel)
}

fn compute_overlay(size: Size, kind: OverlayKind, flags: &LayoutFlags) -> OverlayLayout {
    match kind {
        OverlayKind::None => OverlayLayout::None,
        OverlayKind::More => {
            let cols = 3usize;
            let rows = MORE_ITEMS.len().div_ceil(cols);
            let row_h = 32.0;
            let gap = 8.0;
            let w = 780.0_f64;
            let title_h = 46.0;
            let h = title_h + rows as f64 * row_h + (rows.saturating_sub(1)) as f64 * gap + 18.0;
            let panel = centered_panel(size, w, h);
            let title = mk_rect(
                panel.x() + 16.0,
                panel.y() + 10.0,
                panel.width() - 70.0,
                26.0,
            );
            let close = mk_rect(panel.right() - 40.0, panel.y() + 9.0, 28.0, 28.0);
            let inner_x = panel.x() + 16.0;
            let inner_w = panel.width() - 32.0;
            let item_w = (inner_w - gap * (cols as f64 - 1.0)) / cols as f64;
            let mut items = Vec::new();
            for (i, (action, _)) in MORE_ITEMS.iter().enumerate() {
                let col = i % cols;
                let row = i / cols;
                let x = inner_x + col as f64 * (item_w + gap);
                let y = panel.y() + title_h + row as f64 * (row_h + gap);
                items.push((*action, mk_rect(x, y, item_w, row_h)));
            }
            OverlayLayout::More {
                panel,
                title,
                close,
                items,
            }
        }
        OverlayKind::Advanced => {
            let row_h = 58.0;
            let gap = 8.0;
            let w = 560.0_f64;
            let title_h = 46.0;
            let rows = ADVANCED_ITEMS.len();
            let h = title_h + rows as f64 * row_h + rows.saturating_sub(1) as f64 * gap + 18.0;
            let panel = centered_panel(size, w, h);
            let title = mk_rect(
                panel.x() + 16.0,
                panel.y() + 10.0,
                panel.width() - 70.0,
                26.0,
            );
            let close = mk_rect(panel.right() - 40.0, panel.y() + 9.0, 28.0, 28.0);
            let inner_x = panel.x() + 16.0;
            let inner_w = panel.width() - 32.0;
            let mut items = Vec::new();
            for (i, (action, _, _)) in ADVANCED_ITEMS.iter().enumerate() {
                let y = panel.y() + title_h + i as f64 * (row_h + gap);
                items.push((*action, mk_rect(inner_x, y, inner_w, row_h)));
            }
            OverlayLayout::Advanced {
                panel,
                title,
                close,
                items,
            }
        }
        OverlayKind::Confirm => {
            let panel = centered_panel(size, 720.0, 430.0);
            let info = mk_rect(panel.right() - 18.0 - 24.0, panel.y() + 14.0, 24.0, 24.0);
            let title = mk_rect(
                panel.x() + 18.0,
                panel.y() + 14.0,
                (panel.width() - 36.0 - 32.0).max(80.0),
                26.0,
            );
            let (accept, cancel) = dialog_buttons(panel, 200.0);
            let body = mk_rect(
                panel.x() + 18.0,
                panel.y() + 50.0,
                panel.width() - 36.0,
                (cancel.y() - 12.0 - (panel.y() + 50.0)).max(40.0),
            );
            OverlayLayout::Confirm {
                panel,
                title,
                body,
                info,
                accept,
                cancel,
            }
        }
        OverlayKind::Fill => {
            let panel = centered_panel(size, 660.0, 320.0);
            let title = mk_rect(
                panel.x() + 18.0,
                panel.y() + 12.0,
                panel.width() - 36.0,
                24.0,
            );
            let target_hint = mk_rect(
                panel.x() + 18.0,
                panel.y() + 40.0,
                panel.width() - 36.0,
                18.0,
            );
            let mode = mk_rect(panel.x() + 18.0, panel.y() + 64.0, 150.0, 26.0);
            let pattern = mk_rect(mode.right() + 8.0, mode.y(), 190.0, 26.0);
            let col1_label_x = panel.x() + 18.0;
            let col1_edit_x = col1_label_x + 62.0;
            let edit_w = 190.0;
            let col2_label_x = panel.x() + 18.0 + 62.0 + edit_w + 24.0;
            let col2_edit_x = col2_label_x + 62.0;
            let edit_w2 = (panel.right() - 18.0 - col2_edit_x).max(120.0).min(edit_w);
            let row1 = panel.y() + 98.0;
            let row2 = row1 + 38.0;
            let eh = 28.0;
            // Both pair layouts share the first row: only the active pair is
            // visible at a time, matching the legacy dialog.
            let offset_label = mk_rect(col1_label_x, row1, 58.0, eh);
            let offset = mk_rect(col1_edit_x, row1, edit_w, eh);
            let length_label = mk_rect(col2_label_x, row1, 58.0, eh);
            let length = mk_rect(col2_edit_x, row1, edit_w2, eh);
            let start_label = mk_rect(col1_label_x, row1, 58.0, eh);
            let start = mk_rect(col1_edit_x, row1, edit_w, eh);
            let end_label = mk_rect(col2_label_x, row1, 58.0, eh);
            let end = mk_rect(col2_edit_x, row1, edit_w2, eh);
            let value_label = mk_rect(col1_label_x, row2, 92.0, eh);
            let value = mk_rect(col1_label_x + 96.0, row2, 120.0, eh);
            let hint = mk_rect(
                col2_label_x,
                row2,
                panel.right() - 18.0 - col2_label_x,
                28.0,
            );
            let summary = mk_rect(
                panel.x() + 18.0,
                panel.y() + 176.0,
                panel.width() - 36.0,
                60.0,
            );
            let (accept, cancel) = dialog_buttons(panel, 110.0);
            OverlayLayout::Fill {
                panel,
                title,
                mode,
                pattern,
                target_hint,
                offset_label,
                offset,
                length_label,
                length,
                start_label,
                start,
                end_label,
                end,
                value_label,
                value,
                hint,
                summary,
                accept,
                cancel,
            }
        }
        OverlayKind::Pattern => {
            let panel = centered_panel(size, 620.0, 310.0);
            let title = mk_rect(
                panel.x() + 18.0,
                panel.y() + 12.0,
                panel.width() - 36.0,
                24.0,
            );
            let info = mk_rect(
                panel.x() + 18.0,
                panel.y() + 44.0,
                panel.width() - 36.0,
                34.0,
            );
            let dword = mk_rect(panel.x() + 18.0, panel.y() + 86.0, 320.0, 24.0);
            let value_label = mk_rect(panel.x() + 18.0, panel.y() + 122.0, 112.0, 28.0);
            let value = mk_rect(value_label.right() + 4.0, panel.y() + 122.0, 150.0, 28.0);
            let hint = mk_rect(
                value.right() + 14.0,
                panel.y() + 116.0,
                panel.right() - 18.0 - (value.right() + 14.0),
                54.0,
            );
            let summary = mk_rect(
                panel.x() + 18.0,
                panel.y() + 174.0,
                panel.width() - 36.0,
                66.0,
            );
            let (accept, cancel) = dialog_buttons(panel, 110.0);
            OverlayLayout::Pattern {
                panel,
                title,
                info,
                dword,
                value_label,
                value,
                hint,
                summary,
                accept,
                cancel,
            }
        }
        OverlayKind::ReadBoostRisk => {
            let panel = centered_panel(size, 680.0, 400.0);
            let title = mk_rect(
                panel.x() + 18.0,
                panel.y() + 14.0,
                panel.width() - 36.0,
                26.0,
            );
            let (accept, cancel) = dialog_buttons(panel, 190.0);
            let body = mk_rect(
                panel.x() + 18.0,
                panel.y() + 50.0,
                panel.width() - 36.0,
                (cancel.y() - 12.0 - (panel.y() + 50.0)).max(60.0),
            );
            OverlayLayout::Dialog {
                panel,
                title,
                body,
                accept,
                cancel,
            }
        }
        OverlayKind::FirmwareConfirm => {
            let panel = centered_panel(size, 680.0, 350.0);
            let title = mk_rect(
                panel.x() + 18.0,
                panel.y() + 14.0,
                panel.width() - 36.0,
                26.0,
            );
            let (accept, cancel) = dialog_buttons(panel, 130.0);
            let body = mk_rect(
                panel.x() + 18.0,
                panel.y() + 50.0,
                panel.width() - 36.0,
                (cancel.y() - 12.0 - (panel.y() + 50.0)).max(60.0),
            );
            OverlayLayout::Dialog {
                panel,
                title,
                body,
                accept,
                cancel,
            }
        }
        OverlayKind::ChipDetails => {
            let panel = centered_panel(size, 760.0, 560.0);
            let title = mk_rect(
                panel.x() + 20.0,
                panel.y() + 12.0,
                panel.width() - 40.0,
                26.0,
            );
            let close = mk_rect(
                panel.right() - 116.0,
                panel.bottom() - 16.0 - 32.0,
                100.0,
                32.0,
            );
            let body = mk_rect(
                panel.x() + 20.0,
                panel.y() + 48.0,
                panel.width() - 40.0,
                (close.y() - 12.0 - (panel.y() + 48.0)).max(80.0),
            );
            OverlayLayout::ChipDetails {
                panel,
                title,
                body,
                close,
            }
        }
        OverlayKind::HexMenu => {
            let (mx, my) = flags
                .hex_menu
                .unwrap_or((size.width * 0.5, size.height * 0.5));
            let w = 196.0_f64.min((size.width - 12.0).max(120.0));
            let item_h = 30.0;
            let pad = 6.0;
            let sep = 8.0;
            let h = pad * 2.0 + item_h * 3.0 + sep;
            let x = mx.min(size.width - w - 6.0).max(6.0);
            let y = my.min(size.height - h - 6.0).max(6.0);
            let panel = mk_rect(x, y, w, h);
            let fill = mk_rect(x + pad, y + pad, w - 2.0 * pad, item_h);
            let insert_paste = mk_rect(x + pad, fill.bottom(), w - 2.0 * pad, item_h);
            let select_all = mk_rect(x + pad, insert_paste.bottom() + sep, w - 2.0 * pad, item_h);
            OverlayLayout::HexMenu {
                panel,
                fill,
                insert_paste,
                select_all,
            }
        }
    }
}

/// Estimate button widths from text lengths when real measurements are not
/// available (used by layout tests and as a startup fallback).
pub fn estimate_tool_widths(lang: crate::i18n::Lang) -> [f64; 12] {
    use crate::i18n::{Lang, tr};
    let mut out = [0.0; 12];
    for tool in Tool::ALL {
        let label = tr(lang, tool.label_key());
        let units: f64 = label
            .chars()
            .map(|c| if c.is_ascii() { 8.4 } else { 15.5 })
            .sum();
        out[tool.index()] = (units + 32.0).max(56.0);
    }
    let _ = Lang::Zh;
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hex::HexSide;
    use crate::i18n::Lang;

    fn l(w: f64, h: f64, flags: LayoutFlags, lang: Lang) -> Layout {
        Layout::compute(Size::new(w, h), &flags, &estimate_tool_widths(lang))
    }

    fn wide() -> Layout {
        l(
            1440.0,
            900.0,
            LayoutFlags {
                has_notice: true,
                has_detection: true,
                multiple_candidates: true,
                ..Default::default()
            },
            Lang::Zh,
        )
    }

    fn narrow() -> Layout {
        l(
            1024.0,
            680.0,
            LayoutFlags {
                has_notice: true,
                has_detection: true,
                multiple_candidates: true,
                ..Default::default()
            },
            Lang::Zh,
        )
    }

    fn overlaps(a: Rect, b: Rect) -> bool {
        let eps = 0.01;
        a.x() + eps < b.x() + b.width()
            && b.x() + eps < a.x() + a.width()
            && a.y() + eps < b.y() + b.height()
            && b.y() + eps < a.y() + a.height()
    }

    fn assert_no_overlap(label: &str, rects: &[(&str, Rect)]) {
        for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                assert!(
                    !overlaps(rects[i].1, rects[j].1),
                    "{label}: {} overlaps {} ({:?} vs {:?})",
                    rects[i].0,
                    rects[j].0,
                    rects[i].1,
                    rects[j].1
                );
            }
        }
    }

    fn assert_inside(outer: Rect, inner: Rect, label: &str) {
        let eps = 0.01;
        assert!(
            inner.x() >= outer.x() - eps
                && inner.y() >= outer.y() - eps
                && inner.x() + inner.width() <= outer.x() + outer.width() + eps
                && inner.y() + inner.height() <= outer.y() + outer.height() + eps,
            "{label}: {:?} not inside {:?}",
            inner,
            outer
        );
    }

    fn connection_rects(c: &ConnectionLayout) -> Vec<(&'static str, Rect)> {
        vec![
            ("conn.interface", c.interface_combo),
            ("conn.profile", c.profile_combo),
            ("conn.device", c.device),
            ("conn.auto", c.auto),
            ("conn.connect", c.connect),
            ("conn.disconnect", c.disconnect),
            ("conn.refresh", c.refresh),
            ("conn.pin", c.pin),
            ("conn.channel", c.channel),
            ("conn.train", c.train),
            ("conn.speed", c.speed),
            ("conn.read_boost", c.read_boost),
            ("conn.write_boost", c.write_boost),
            ("conn.vcc", c.vcc),
            ("conn.firmware", c.firmware),
            ("conn.lang", c.lang),
        ]
    }

    fn all_native_rects(layout: &Layout) -> Vec<(&'static str, Rect)> {
        let c = &layout.connection;
        let lf = &layout.left;
        let r = &layout.right.range;
        let mut v = connection_rects(c);
        v.extend([
            ("left.detect", lf.detect),
            ("left.type", lf.chip_type),
            ("left.search", lf.search),
            ("left.find", lf.find),
            ("left.detect_nor", lf.detect_nor),
            ("left.detect_nand", lf.detect_nand),
            ("left.detect_i2c", lf.detect_i2c),
            ("left.list", lf.candidates_list),
            ("left.opt_verify", lf.opt_verify),
            ("left.opt_diff", lf.opt_diff),
            ("left.opt_skip", lf.opt_skip),
            ("left.benchmark", lf.benchmark),
            ("left.chip_details", lf.chip_details),
            ("range.mode", r.mode),
            ("range.offset", r.offset),
            ("range.length", r.length),
            ("range.fill", r.fill),
            ("range.jump", r.jump),
        ]);
        if let Some(t) = r.view_toggle {
            v.push(("range.toggle", t));
        }
        if let Some(l) = lf.detection_summary {
            v.push(("left.detection_summary", l));
        }
        if let Some(l) = lf.detection_candidates {
            v.push(("left.detection_candidates", l));
        }
        if let Some(bar) = &layout.right.tab_strip.security_actions {
            v.push(("sec.read", bar.read));
            v.push(("sec.write", bar.write));
            v.push(("sec.erase", bar.erase));
        }
        if let Some(auto) = &layout.auto_panel {
            v.push(("auto.id", auto.check_id));
            v.push(("auto.erase", auto.check_erase));
            v.push(("auto.blank", auto.check_blank));
            v.push(("auto.write", auto.check_write));
            v.push(("auto.verify", auto.check_verify));
            v.push(("auto.start", auto.start));
        }
        v
    }

    #[test]
    fn compact_options_use_one_row_with_comfortable_spacing() {
        let layout = narrow();
        assert!(layout.left.compact);
        let r = &layout.left;
        let verify = r.opt_verify;
        let diff = r.opt_diff;
        let skip = r.opt_skip;
        assert!((verify.y() - diff.y()).abs() < 0.01);
        assert!((verify.y() - skip.y()).abs() < 0.01);
        assert!(diff.x() - (verify.x() + verify.width()) >= 4.0);
        assert!(skip.x() - (diff.x() + diff.width()) >= 4.0);
        assert!(verify.y() >= r.benchmark.y() + r.benchmark.height());
        for cb in [verify, diff, skip] {
            assert!(cb.width() >= 80.0);
            assert_inside(r.options_panel, cb, "compact option checkbox");
        }
    }

    #[test]
    fn compact_option_labels_fit_minimum_width_in_both_languages() {
        // Approximate glyph widths at the compact checkbox font plus the Qt
        // Fusion indicator/spacing allowance; all labels must fit their column.
        fn estimated_width(text: &str) -> f64 {
            text.chars()
                .map(|c| if c.is_ascii() { 5.5 } else { 11.0 })
                .sum::<f64>()
                + 26.0
        }
        for lang in [Lang::Zh, Lang::En] {
            let layout = l(1024.0, 680.0, LayoutFlags::default(), lang);
            let columns = [
                (layout.left.opt_verify, Key::OptVerifyCompact),
                (layout.left.opt_diff, Key::OptDiffCompact),
                (layout.left.opt_skip, Key::OptSkipCompact),
            ];
            for (col, key) in columns {
                let text = match lang {
                    Lang::Zh => key.zh(),
                    Lang::En => key.en(),
                };
                assert!(
                    estimated_width(text) <= col.width() + 0.01,
                    "{lang:?} label {text:?} ({:.1}) exceeds column width {:.1}",
                    estimated_width(text),
                    col.width()
                );
            }
        }
    }

    #[test]
    fn non_compact_options_share_one_row() {
        let layout = wide();
        assert!(!layout.left.compact);
        let r = &layout.left;
        assert!((r.opt_verify.y() - r.opt_diff.y()).abs() < 0.01);
        assert!((r.opt_diff.y() - r.opt_skip.y()).abs() < 0.01);
        assert!(r.opt_diff.x() - (r.opt_verify.x() + r.opt_verify.width()) >= 4.0);
        assert!(r.opt_skip.x() - (r.opt_diff.x() + r.opt_diff.width()) >= 4.0);
        assert!(r.opt_verify.y() >= r.benchmark.y() + r.benchmark.height());
    }

    #[test]
    fn confirm_overlay_has_non_overlapping_info_button() {
        for (w, h) in [(1440.0, 900.0), (1024.0, 680.0)] {
            let layout = l(
                w,
                h,
                LayoutFlags {
                    overlay: OverlayKind::Confirm,
                    ..Default::default()
                },
                Lang::En,
            );
            let OverlayLayout::Confirm {
                panel,
                title,
                info,
                body,
                accept,
                cancel,
            } = &layout.overlay
            else {
                panic!("expected confirm overlay");
            };
            assert!(point_in(*panel, Point::new(info.x(), info.y())));
            assert!(!overlaps(*title, *info));
            assert!(!overlaps(*info, *body));
            assert!(!overlaps(*info, *accept));
            assert!(!overlaps(*info, *cancel));
            assert!(layout.overlay_info_at(Point::new(info.x() + 2.0, info.y() + 2.0)));
            assert!(!layout.overlay_primary_at(Point::new(info.x() + 2.0, info.y() + 2.0)));
        }
    }

    #[test]
    fn detect_button_is_content_sized_and_shares_type_row() {
        for layout in [wide(), narrow()] {
            let r = &layout.left;
            // Content-sized for English "Detect Chip" at the minimum width.
            assert!(r.detect.width() <= 96.0);
            assert!(r.detect.width() < r.chip_type.width());
            assert!((r.detect.y() - r.chip_type.y()).abs() < 0.01);
            assert!(r.detect.x() >= r.chip_type.x() + r.chip_type.width());
            assert!((r.search.y() - (r.chip_type.y() + r.chip_type.height())).abs() >= 3.0);
            assert!(r.detect_nor.y() > r.search.y());
        }
    }

    #[test]
    fn wide_layout_is_dual_and_keeps_everything_inside() {
        let layout = wide();
        assert!(!layout.compact);
        assert_eq!(layout.connection.mode, BandMode::TwoRows);
        assert!(!layout.right.single_view);
        assert!(!layout.left.compact);
        assert!(!layout.right.bottom.stacked);

        let mut main = vec![
            ("connection", layout.connection.rect),
            ("toolbar", layout.toolbar),
            ("left", layout.left.rect),
            ("right", layout.right.rect),
            ("footer", layout.footer),
        ];
        if let Some(n) = layout.notice {
            main.push(("notice", n));
        }
        assert_no_overlap("wide regions", &main);
        for (_, b) in &layout.toolbar_buttons {
            assert_inside(layout.toolbar, *b, "toolbar button");
        }
        assert_inside(layout.left.rect, layout.left.chip_panel, "chip panel");
        assert_inside(layout.left.rect, layout.left.info_panel, "info panel");
        assert_inside(layout.left.rect, layout.left.options_panel, "options panel");
        assert_no_overlap(
            "left panels",
            &[
                ("chip", layout.left.chip_panel),
                ("info", layout.left.info_panel),
                ("options", layout.left.options_panel),
            ],
        );
        assert_inside(layout.left.chip_panel, layout.left.candidates_list, "list");
        assert!(layout.left.candidates_list.height() >= 60.0);
        assert_inside(layout.right.rect, layout.right.range.rect, "range");
        assert_inside(layout.right.rect, layout.right.hex, "hex");
        assert_inside(layout.right.rect, layout.right.selection, "selection");
        assert_inside(layout.right.rect, layout.right.bottom.log, "log");
        assert_inside(layout.right.rect, layout.right.bottom.results, "results");
        assert_no_overlap(
            "right regions",
            &[
                ("range", layout.right.range.rect),
                ("hex", layout.right.hex),
                ("selection", layout.right.selection),
                ("log", layout.right.bottom.log),
                ("results", layout.right.bottom.results),
            ],
        );
        assert!(layout.right.selection.y() > layout.right.hex.bottom());
        assert!(layout.right.selection.bottom() < layout.right.bottom.log.y());
        if let HexLayout::Dual { write, read } = layout.right.hex_layout {
            assert_inside(layout.right.hex, write, "hex write");
            assert_inside(layout.right.hex, read, "hex read");
            assert!(!overlaps(write, read));
        } else {
            panic!("expected dual hex layout on wide window");
        }
        let natives = all_native_rects(&layout);
        for (name, r) in &natives {
            let parent = if name.starts_with("conn.") {
                layout.connection.rect
            } else if name.starts_with("left.") {
                if name.starts_with("left.detect")
                    || name.starts_with("left.type")
                    || name.starts_with("left.search")
                    || name.starts_with("left.find")
                    || name.starts_with("left.list")
                {
                    layout.left.chip_panel
                } else if name.starts_with("left.opt") || name == &"left.benchmark" {
                    layout.left.options_panel
                } else {
                    layout.left.info_panel
                }
            } else if name.starts_with("sec.") {
                layout.right.tab_strip.rect
            } else {
                layout.right.range.rect
            };
            assert_inside(parent, *r, name);
        }
        assert_no_overlap("native rects", &natives);
    }

    #[test]
    fn narrow_layout_stacks_and_compacts_without_clipping() {
        let layout = narrow();
        assert!(layout.compact);
        assert_eq!(layout.connection.mode, BandMode::TwoRows);
        assert!(layout.right.single_view);
        assert!(layout.left.compact);
        assert!(layout.right.bottom.stacked);

        let mut main = vec![
            ("connection", layout.connection.rect),
            ("toolbar", layout.toolbar),
            ("left", layout.left.rect),
            ("right", layout.right.rect),
            ("footer", layout.footer),
        ];
        if let Some(n) = layout.notice {
            main.push(("notice", n));
        }
        assert_no_overlap("narrow regions", &main);
        assert!(layout.footer.y() >= layout.left.rect.y() + layout.left.rect.height());
        assert_inside(layout.left.rect, layout.left.options_panel, "options panel");
        assert!(layout.left.candidates_list.height() >= 48.0);
        assert_no_overlap(
            "narrow left panels",
            &[
                ("chip", layout.left.chip_panel),
                ("info", layout.left.info_panel),
                ("options", layout.left.options_panel),
            ],
        );
        assert!(matches!(layout.right.hex_layout, HexLayout::Single { .. }));
        assert_no_overlap(
            "narrow right regions",
            &[
                ("range", layout.right.range.rect),
                ("hex", layout.right.hex),
                ("selection", layout.right.selection),
                ("log", layout.right.bottom.log),
                ("results", layout.right.bottom.results),
            ],
        );
        assert!(layout.right.selection.y() > layout.right.hex.bottom());
        assert!(layout.right.selection.bottom() < layout.right.bottom.log.y());
        assert!(layout.right.hex.height() >= 180.0);
        assert!(layout.right.range.view_toggle.is_some());
        let natives = all_native_rects(&layout);
        for (name, r) in &natives {
            let parent = if name.starts_with("conn.") {
                layout.connection.rect
            } else if name.starts_with("left.") {
                if name.starts_with("left.detect")
                    || name.starts_with("left.type")
                    || name.starts_with("left.search")
                    || name.starts_with("left.find")
                    || name.starts_with("left.list")
                {
                    layout.left.chip_panel
                } else if name.starts_with("left.opt") || name == &"left.benchmark" {
                    layout.left.options_panel
                } else {
                    layout.left.info_panel
                }
            } else if name.starts_with("sec.") {
                layout.right.tab_strip.rect
            } else {
                layout.right.range.rect
            };
            assert_inside(parent, *r, name);
        }
        assert_no_overlap("narrow native rects", &natives);
        let c = &layout.connection;
        assert!(c.status.width() >= 120.0);
        let r = &layout.right.range;
        let toggle = r.view_toggle.unwrap();
        assert!(r.jump.x() + r.jump.width() <= toggle.x());
    }

    #[test]
    fn chip_list_starts_directly_below_filters_without_count_header() {
        let layout = wide();
        let list = layout.left.candidates_list;
        let combo = layout
            .left
            .detection_candidates
            .expect("wide layout has detection candidates combo");
        assert!(list.y() >= combo.bottom());
        assert!(list.y() - combo.bottom() <= 4.0);
        assert_inside(layout.left.chip_panel, list, "list");
        assert!(list.height() >= 60.0);
    }

    #[test]
    fn breakpoint_switches_dual_hex_at_1128() {
        let flags = LayoutFlags {
            has_notice: true,
            ..Default::default()
        };
        let below = l(1127.0, 900.0, flags.clone(), Lang::Zh);
        assert!(below.right.single_view);
        assert!(matches!(below.right.hex_layout, HexLayout::Single { .. }));
        let at = l(1128.0, 900.0, flags, Lang::Zh);
        assert!(!at.right.single_view);
        assert!(matches!(at.right.hex_layout, HexLayout::Dual { .. }));
    }

    #[test]
    fn force_single_collapses_wide_view_and_shows_toggle() {
        let layout = l(
            1440.0,
            900.0,
            LayoutFlags {
                force_single: true,
                has_notice: true,
                ..Default::default()
            },
            Lang::Zh,
        );
        assert!(layout.right.single_view);
        let toggle = layout.right.range.view_toggle.expect("toggle shown");
        assert_inside(layout.right.range.rect, toggle, "toggle");
        let r = &layout.right.range;
        assert!(r.jump.x() + r.jump.width() <= toggle.x());
    }

    #[test]
    fn auto_panel_and_security_tabs_shift_content_without_overlap() {
        let flags = LayoutFlags {
            auto_panel: true,
            security_view: true,
            security_registers: 3,
            ..Default::default()
        };
        let layout = l(1440.0, 900.0, flags.clone(), Lang::Zh);
        assert!(layout.auto_panel.is_some());
        assert!(layout.right.tab_strip.security_actions.is_some());
        assert!(layout.right.hex.y() > layout.right.tab_strip.rect.bottom());
        assert_eq!(layout.right.tab_strip.tabs.len(), 4);
        let barrier = layout.auto_panel.as_ref().unwrap();
        assert!(barrier.rect.y() > layout.toolbar.bottom());
        assert_inside(barrier.rect, barrier.start, "auto start");
    }

    #[test]
    fn busy_toolbar_adds_contextual_stop_without_overlapping() {
        let idle = l(1440.0, 900.0, LayoutFlags::default(), Lang::Zh);
        let busy = l(
            1440.0,
            900.0,
            LayoutFlags {
                busy: true,
                ..Default::default()
            },
            Lang::Zh,
        );
        assert_eq!(busy.toolbar_buttons.len(), idle.toolbar_buttons.len() + 1);
        assert!(busy.toolbar_buttons.iter().any(|(t, _)| *t == Tool::Stop));
        let mut rects: Vec<(&str, Rect)> = busy
            .toolbar_buttons
            .iter()
            .map(|(_, r)| ("button", *r))
            .collect();
        for s in &busy.toolbar_separators {
            rects.push(("sep", *s));
        }
        assert_no_overlap("busy toolbar", &rects);
        let en_busy = l(
            1024.0,
            680.0,
            LayoutFlags {
                busy: true,
                ..Default::default()
            },
            Lang::En,
        );
        for (_, r) in &en_busy.toolbar_buttons {
            assert_inside(en_busy.toolbar, *r, "en busy button");
        }
    }

    #[test]
    fn notice_strip_shifts_main_content_without_overlap() {
        let with_notice = l(
            1440.0,
            900.0,
            LayoutFlags {
                has_notice: true,
                ..Default::default()
            },
            Lang::Zh,
        );
        let without = l(1440.0, 900.0, LayoutFlags::default(), Lang::Zh);
        assert!(with_notice.notice.is_some());
        assert!(without.notice.is_none());
        assert!(without.toolbar.y() < with_notice.toolbar.y());
        assert_eq!(without.footer, with_notice.footer);
    }

    #[test]
    fn footer_is_single_row_with_cancel_centered() {
        for layout in [wide(), narrow()] {
            assert!(layout.footer.height() <= 32.0);
            let cancel = layout.footer_cancel_rect();
            assert_inside(layout.footer, cancel, "footer cancel");
            let footer_cy = layout.footer.y() + layout.footer.height() / 2.0;
            let cancel_cy = cancel.y() + cancel.height() / 2.0;
            assert!((footer_cy - cancel_cy).abs() < 0.01);
        }
    }

    #[test]
    fn hex_panel_lookup_matches_layout_mode() {
        let wide = wide();
        let w = wide.hex_panel_rect(HexSide::Write).unwrap();
        let r = wide.hex_panel_rect(HexSide::Read).unwrap();
        assert_eq!(r.x(), wide.right.rect.x());
        assert!(w.x() > r.x());
        let narrow = narrow();
        assert_eq!(
            narrow.hex_panel_rect(HexSide::Write),
            narrow.hex_panel_rect(HexSide::Read)
        );
    }
}
