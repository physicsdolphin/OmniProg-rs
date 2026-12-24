// SPDX-License-Identifier: GPL-3.0-or-later
//! Virtualized HEX document model: selection, editing, clipboard and hit
//! testing. Pure data, no Winio types, so it is fully unit-testable.

#![allow(dead_code)] // Reusable API exercised by tests and reserved for engine wiring.
pub const HEX_ROW_BYTES: usize = 16;
pub const HEX_ROW_H: f64 = 22.0;
pub const HEX_TITLE_H: f64 = 30.0;
pub const HEX_COL_HEADER_H: f64 = 22.0;
pub const HEX_INFO_H: f64 = 24.0;
pub const HEX_ROWS_TOP: f64 = HEX_TITLE_H + HEX_COL_HEADER_H;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HexSide {
    Write = 0,
    Read = 1,
}

impl HexSide {
    pub fn index(self) -> usize {
        self as usize
    }

    pub fn other(self) -> Self {
        match self {
            Self::Write => Self::Read,
            Self::Read => Self::Write,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HexBuffer {
    pub file_name: Option<String>,
    pub bytes: Vec<u8>,
    pub dirty: bool,
    pub read_only: bool,
    pub simulated: bool,
    pub read_time: Option<String>,
}

impl HexBuffer {
    pub fn empty(read_only: bool) -> Self {
        Self {
            file_name: None,
            bytes: Vec::new(),
            dirty: false,
            read_only,
            simulated: false,
            read_time: None,
        }
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn clear(&mut self) {
        self.bytes.clear();
        self.dirty = false;
        self.read_time = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: usize,
    pub focus: usize,
}

impl Selection {
    pub fn new(anchor: usize, focus: usize) -> Self {
        Self { anchor, focus }
    }

    pub fn start(&self) -> usize {
        self.anchor.min(self.focus)
    }

    pub fn end_inclusive(&self) -> usize {
        self.anchor.max(self.focus)
    }

    pub fn end_exclusive(&self) -> usize {
        self.end_inclusive().saturating_add(1)
    }

    pub fn len(&self) -> usize {
        self.end_exclusive() - self.start()
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn contains(&self, index: usize) -> bool {
        (self.start()..self.end_exclusive()).contains(&index)
    }

    pub fn single(index: usize) -> Self {
        Self::new(index, index)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nibble {
    High,
    Low,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SideCursor {
    pub pos: usize,
    pub nibble: Nibble,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavKey {
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditOutcome {
    Changed {
        addr: usize,
        value: u8,
        became_dirty: bool,
    },
    Unchanged {
        addr: usize,
    },
    /// First hex nibble is staged; the byte is not modified until the low
    /// nibble arrives (legacy pending-nibble editing).
    Staged {
        addr: usize,
        high: u8,
    },
    ReadOnly,
    Empty,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasteOutcome {
    Pasted {
        written: usize,
        addr: usize,
        became_dirty: bool,
    },
    Invalid,
    ReadOnly,
    Empty,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FillOutcome {
    Filled {
        bytes: usize,
        changed: usize,
        addr: usize,
        became_dirty: bool,
    },
    ReadOnly,
    Empty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitArea {
    Hex,
    Ascii,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HexHit {
    pub side: HexSide,
    pub index: usize,
    pub nibble: Nibble,
    pub area: HitArea,
}

/// Pixel metrics of one HEX panel, derived from the measured monospace char
/// width and the panel's available inner width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HexMetrics {
    pub width: f64,
    pub char_w: f64,
    pub cell_w: f64,
    pub addr_x: f64,
    pub hex_x: f64,
    pub ascii_x: f64,
    pub show_ascii: bool,
    pub title_h: f64,
    pub header_h: f64,
    pub info_h: f64,
    pub row_h: f64,
    pub right_gutter: f64,
}

impl HexMetrics {
    pub fn compute(char_w: f64, panel_w: f64) -> Self {
        let pad_x = 10.0;
        let addr_x = pad_x;
        let hex_x = pad_x + 8.0 * char_w + 12.0;
        let byte_gap = 0.35 * char_w;
        let cell_w = 2.0 * char_w + byte_gap;
        let hex_total = HEX_ROW_BYTES as f64 * cell_w - byte_gap;
        let ascii_x = hex_x + hex_total + 12.0;
        let right_gutter = 18.0; // right padding + scrollbar overlay gutter
        let full_need = ascii_x + HEX_ROW_BYTES as f64 * char_w + right_gutter;
        let show_ascii = full_need <= panel_w;
        Self {
            width: panel_w,
            char_w,
            cell_w,
            addr_x,
            hex_x,
            ascii_x,
            show_ascii,
            title_h: HEX_TITLE_H,
            header_h: HEX_COL_HEADER_H,
            info_h: HEX_INFO_H,
            row_h: HEX_ROW_H,
            right_gutter,
        }
    }

    pub fn rows_top(&self) -> f64 {
        self.title_h + self.header_h
    }

    pub fn rows_height(&self, panel_h: f64) -> f64 {
        (panel_h - self.rows_top() - self.info_h).max(0.0)
    }

    pub fn view_rows(&self, panel_h: f64) -> usize {
        (self.rows_height(panel_h) / self.row_h).floor().max(0.0) as usize
    }

    pub fn cell_x(&self, col: usize) -> f64 {
        self.hex_x + col as f64 * self.cell_w
    }

    pub fn ascii_x_for(&self, col: usize) -> f64 {
        self.ascii_x + col as f64 * self.char_w
    }

    /// Full rendered width needed for the compact / full layouts (test aid).
    pub fn needed_width(char_w: f64, show_ascii: bool) -> f64 {
        let m = Self::compute(char_w, f64::INFINITY);
        if show_ascii {
            m.ascii_x + HEX_ROW_BYTES as f64 * m.char_w + m.right_gutter
        } else {
            m.hex_x + HEX_ROW_BYTES as f64 * m.cell_w + m.right_gutter
        }
    }
}

#[derive(Clone, Debug)]
pub struct HexWorkspace {
    pub buffers: [HexBuffer; 2],
    pub active: HexSide,
    pub selection: [Option<Selection>; 2],
    pub cursor: [Option<SideCursor>; 2],
    pub scroll_rows: [usize; 2],
    pub sync_scroll: bool,
    pub view_rows: usize,
    pub dragging: bool,
    pub drag_side: Option<HexSide>,
    pub clipboard: Vec<u8>,
    /// Staged high nibble per side: `(byte offset, high nibble)`.
    pub pending: [Option<(usize, u8)>; 2],
    /// Dual-pane layout (legacy `dual_buffer_layout`): selections, navigation
    /// and jumping operate on the longer of the two panes.
    pub dual: bool,
}

impl HexWorkspace {
    pub fn new(write: HexBuffer, read: HexBuffer) -> Self {
        Self {
            buffers: [write, read],
            active: HexSide::Write,
            selection: [None, None],
            cursor: [None, None],
            scroll_rows: [0, 0],
            sync_scroll: true,
            view_rows: 16,
            dragging: false,
            drag_side: None,
            clipboard: Vec::new(),
            pending: [None, None],
            dual: true,
        }
    }

    pub fn empty() -> Self {
        Self::new(
            HexBuffer::empty(false),
            HexBuffer {
                read_only: true,
                ..HexBuffer::empty(true)
            },
        )
    }

    pub fn buffer(&self, side: HexSide) -> &HexBuffer {
        &self.buffers[side.index()]
    }

    pub fn buffer_mut(&mut self, side: HexSide) -> &mut HexBuffer {
        &mut self.buffers[side.index()]
    }

    pub fn active_buffer(&self) -> &HexBuffer {
        self.buffer(self.active)
    }

    pub fn active_buffer_mut(&mut self) -> &mut HexBuffer {
        self.buffer_mut(self.active)
    }

    pub fn max_len(&self) -> usize {
        self.buffers[0].len().max(self.buffers[1].len())
    }

    /// Length used for selection/navigation/jump, matching legacy
    /// `active_view_len`: the longer buffer in dual-pane mode, otherwise the
    /// active buffer.
    pub fn view_len(&self) -> usize {
        if self.dual {
            self.max_len()
        } else {
            self.buffer(self.active).len()
        }
    }

    pub fn row_count(&self, side: HexSide) -> usize {
        self.buffer(side).len().div_ceil(HEX_ROW_BYTES)
    }

    pub fn view_rows(&self) -> usize {
        self.view_rows.max(1)
    }

    pub fn set_view_rows(&mut self, rows: usize) {
        self.view_rows = rows.max(1);
        for side in [HexSide::Write, HexSide::Read] {
            self.clamp_scroll(side);
        }
    }

    pub fn max_scroll(&self, side: HexSide) -> usize {
        if self.dual {
            self.row_count(HexSide::Write)
                .max(self.row_count(HexSide::Read))
                .saturating_sub(self.view_rows())
        } else {
            self.row_count(side).saturating_sub(self.view_rows())
        }
    }

    pub fn clamp_scroll(&mut self, side: HexSide) {
        let max = self.max_scroll(side);
        let clamped = self.scroll_rows[side.index()].min(max);
        self.scroll_rows[side.index()] = clamped;
        if self.sync_scroll {
            self.scroll_rows[side.other().index()] = clamped.min(self.max_scroll(side.other()));
        }
    }

    pub fn scroll(&self, side: HexSide) -> usize {
        self.scroll_rows[side.index()]
    }

    /// Jump to a row for a side (scrollbar drag). Returns true if changed.
    pub fn scroll_to(&mut self, side: HexSide, row: usize) -> bool {
        let clamped = row.min(self.max_scroll(side));
        let before = self.scroll_rows;
        self.scroll_rows[side.index()] = clamped;
        if self.sync_scroll {
            self.scroll_rows[side.other().index()] = clamped.min(self.max_scroll(side.other()));
        }
        self.scroll_rows != before
    }

    /// Scroll by a number of rows (positive scrolls down). Returns true if the
    /// visible scroll position changed.
    pub fn scroll_by(&mut self, side: Option<HexSide>, delta_rows: i32) -> bool {
        let side = side.unwrap_or(self.active);
        let cur = self.scroll_rows[side.index()] as i32;
        let target = (cur + delta_rows).max(0) as usize;
        let clamped = target.min(self.max_scroll(side));
        let before = self.scroll_rows;
        self.scroll_rows[side.index()] = clamped;
        if self.sync_scroll {
            self.scroll_rows[side.other().index()] = clamped.min(self.max_scroll(side.other()));
        }
        self.scroll_rows != before
    }

    fn ensure_visible(&mut self, side: HexSide, pos: usize) {
        let row = pos / HEX_ROW_BYTES;
        let visible = self.view_rows();
        let cur = self.scroll_rows[side.index()];
        let target = if row < cur {
            row
        } else if row >= cur + visible {
            row + 1 - visible
        } else {
            cur
        };
        let clamped = target.min(self.max_scroll(side));
        self.scroll_rows[side.index()] = clamped;
        if self.sync_scroll {
            self.scroll_rows[side.other().index()] = clamped.min(self.max_scroll(side.other()));
        }
    }

    pub fn selection(&self, side: HexSide) -> Option<Selection> {
        let len = self.view_len();
        if len == 0 {
            return None;
        }
        self.selection[side.index()].map(|s| {
            let max = len - 1;
            Selection::new(s.anchor.min(max), s.focus.min(max))
        })
    }

    pub fn cursor_pos(&self, side: HexSide) -> Option<usize> {
        self.cursor[side.index()].map(|c| c.pos)
    }

    pub fn cancel_pending_nibble(&mut self) {
        self.pending = [None, None];
        for cursor in self.cursor.iter_mut().flatten() {
            cursor.nibble = Nibble::High;
        }
    }

    pub fn clear_pending(&mut self, _side: HexSide) {
        self.pending = [None, None];
    }

    pub fn clear_all_pending(&mut self) {
        self.pending = [None, None];
    }

    pub fn pending_nibble(&self) -> Option<(usize, u8)> {
        self.pending[self.active.index()]
    }

    pub fn pending_nibble_for(&self, side: HexSide) -> Option<(usize, u8)> {
        self.pending[side.index()]
    }

    pub fn cursor_nibble(&self, side: HexSide) -> Nibble {
        self.cursor[side.index()]
            .map(|c| c.nibble)
            .unwrap_or(Nibble::High)
    }

    pub fn selected_range(&self, side: HexSide) -> Option<(usize, usize)> {
        let sel = self.selection(side)?;
        let len = self.buffer(side).len();
        if len == 0 {
            return None;
        }
        Some((sel.start(), sel.end_exclusive().min(len)))
    }

    pub fn selected_bytes(&self, side: HexSide) -> Option<&[u8]> {
        let (start, end) = self.selected_range(side)?;
        self.buffer(side).bytes.get(start..end)
    }

    pub fn set_active(&mut self, side: HexSide) {
        self.active = side;
    }

    /// Legacy keeps one HEX selection/cursor shared by both read and write
    /// views (dual panes highlight the same offsets). Mirror the selection to
    /// both sides, clamping per-buffer lengths.
    pub fn set_shared_selection(&mut self, anchor: usize, focus: usize, nibble: Nibble) {
        let len = self.view_len();
        if len == 0 {
            self.selection = [None, None];
            self.cursor = [None, None];
            return;
        }
        let max = len - 1;
        let selection = Selection::new(anchor.min(max), focus.min(max));
        let cursor = SideCursor {
            pos: focus.min(max),
            nibble,
        };
        self.selection = [Some(selection), Some(selection)];
        self.cursor = [Some(cursor), Some(cursor)];
    }

    fn set_shared_pending(&mut self, pending: Option<(usize, u8)>) {
        self.pending = [pending, pending];
    }

    /// Begin a mouse click / drag on a byte.
    pub fn begin_click(&mut self, side: HexSide, index: usize, nibble: Nibble) {
        self.begin_click_with(side, index, nibble, false);
    }

    /// Begin a click, optionally extending the existing selection anchor
    /// (legacy Shift+click behavior).
    pub fn begin_click_with(&mut self, side: HexSide, index: usize, _nibble: Nibble, extend: bool) {
        let len = self.view_len();
        if len == 0 {
            return;
        }
        let index = index.min(len - 1);
        self.active = side;
        let anchor = if extend {
            self.selection(side).map(|s| s.anchor.min(len - 1))
        } else {
            None
        };
        let anchor = anchor.unwrap_or(index);
        // Legacy has byte selection only; the first digit always stages the
        // high nibble regardless of which half of the cell was clicked.
        self.set_shared_selection(anchor, index, Nibble::High);
        self.set_shared_pending(None);
        self.dragging = true;
        self.drag_side = Some(side);
        self.ensure_visible(side, index);
    }

    /// Extend the drag selection to a byte (clamped into the buffer).
    pub fn drag_to(&mut self, side: HexSide, index: usize) -> bool {
        if !self.dragging || self.drag_side != Some(side) {
            return false;
        }
        let len = self.view_len();
        if len == 0 {
            return false;
        }
        let index = index.min(len - 1);
        let anchor = self.selection[side.index()]
            .map(|s| s.anchor)
            .unwrap_or(index);
        let nibble = self.cursor_nibble(side);
        let before = self.selection[side.index()];
        self.set_shared_selection(anchor, index, nibble);
        self.set_shared_pending(None);
        before != self.selection[side.index()]
    }

    pub fn end_drag(&mut self) {
        self.dragging = false;
        self.drag_side = None;
    }

    pub fn select_all(&mut self, _side: HexSide) -> bool {
        let len = self.view_len();
        if len == 0 {
            return false;
        }
        self.set_shared_selection(0, len - 1, Nibble::High);
        self.set_shared_pending(None);
        true
    }

    pub fn clear_selection(&mut self, _side: HexSide) -> bool {
        let had = self.selection.iter().any(Option::is_some)
            || self.cursor.iter().any(Option::is_some)
            || self.pending.iter().any(Option::is_some);
        self.selection = [None, None];
        self.cursor = [None, None];
        self.pending = [None, None];
        had
    }

    /// Select a byte and scroll it into view (used by diff jump/fill).
    pub fn jump_to(&mut self, side: HexSide, index: usize) -> bool {
        let len = self.view_len();
        if len == 0 {
            return false;
        }
        let index = index.min(len - 1);
        self.active = side;
        self.set_shared_selection(index, index, Nibble::High);
        self.set_shared_pending(None);
        self.ensure_visible(side, index);
        true
    }

    /// Jump-to positions the target row at the top of the HEX viewport
    /// (legacy `jump_hex_view`).
    pub fn jump_to_top(&mut self, side: HexSide, index: usize) -> bool {
        if !self.jump_to(side, index) {
            return false;
        }
        let row = index.min(self.view_len() - 1) / HEX_ROW_BYTES;
        self.scroll_to(side, row);
        true
    }

    /// Keyboard navigation for the active view. `extend` keeps the selection
    /// anchor (Shift+Arrow) and moves the focus.
    pub fn navigate(&mut self, key: NavKey, extend: bool) -> bool {
        self.navigate_with(key, extend, false)
    }

    /// Keyboard navigation with Ctrl modifier: Ctrl+Home/Ctrl+End jump to the
    /// whole-buffer start/end, matching the legacy workbench.
    pub fn navigate_with(&mut self, key: NavKey, extend: bool, control: bool) -> bool {
        let side = self.active;
        let len = self.view_len();
        if len == 0 {
            return false;
        }
        let cur = self.cursor[side.index()]
            .map(|c| c.pos)
            .min(Some(len - 1))
            .or_else(|| self.selection(side).map(|s| s.focus.min(len - 1)))
            .unwrap_or(0);
        let row_start = (cur / HEX_ROW_BYTES) * HEX_ROW_BYTES;
        let row_end = (row_start + HEX_ROW_BYTES - 1).min(len - 1);
        let target = match key {
            NavKey::Left => cur.saturating_sub(1),
            NavKey::Right => (cur + 1).min(len - 1),
            NavKey::Up => cur.saturating_sub(HEX_ROW_BYTES),
            NavKey::Down => (cur + HEX_ROW_BYTES).min(len - 1),
            NavKey::PageUp => cur.saturating_sub(10 * HEX_ROW_BYTES),
            NavKey::PageDown => (cur + 10 * HEX_ROW_BYTES).min(len - 1),
            NavKey::Home if control => 0,
            NavKey::End if control => len - 1,
            NavKey::Home => row_start,
            NavKey::End => row_end,
        };
        let anchor = if extend {
            self.selection(side)
                .map(|s| s.anchor.min(len - 1))
                .unwrap_or(cur)
        } else {
            target
        };
        self.set_shared_selection(anchor, target, Nibble::High);
        self.set_shared_pending(None);
        self.ensure_visible(side, target);
        self.end_drag();
        true
    }

    pub fn scroll_to_byte(&mut self, side: HexSide, index: usize) {
        let len = self.buffer(side).len();
        if len == 0 {
            return;
        }
        let index = index.min(len - 1);
        self.ensure_visible(side, index);
    }

    /// Type a hex digit (0..=15) into the write buffer.
    ///
    /// Matching the legacy workbench, the first nibble is staged and shown in
    /// the byte cell without modifying the buffer. The second nibble commits
    /// the byte and advances the selection to the following byte.
    pub fn edit_hex_digit(&mut self, digit: u8) -> EditOutcome {
        let side = self.active;
        if side != HexSide::Write || self.buffer(side).read_only {
            return EditOutcome::ReadOnly;
        }
        let len = self.buffer(side).len();
        if len == 0 {
            return EditOutcome::Empty;
        }
        let target = self
            .selection(side)
            .map(|s| s.start().min(len - 1))
            .unwrap_or_else(|| {
                self.cursor[side.index()]
                    .map(|c| c.pos.min(len - 1))
                    .unwrap_or(0)
            });
        self.edit_hex_digit_at_target(target, digit)
    }

    /// Type a hex digit at an explicit byte offset (legacy `hex_handle_char`
    /// falls back to offset 0 when there is no selection).
    pub fn edit_hex_digit_at(&mut self, target: usize, digit: u8) -> EditOutcome {
        let side = self.active;
        if side != HexSide::Write || self.buffer(side).read_only {
            return EditOutcome::ReadOnly;
        }
        let len = self.buffer(side).len();
        if len == 0 {
            return EditOutcome::Empty;
        }
        let target = target.min(len - 1);
        self.edit_hex_digit_at_target(target, digit)
    }

    fn edit_hex_digit_at_target(&mut self, target: usize, digit: u8) -> EditOutcome {
        let side = self.active;
        let len = self.buffer(side).len();
        let digit = digit & 0x0F;
        if let Some((pending_offset, high)) = self.pending[side.index()]
            && pending_offset == target
        {
            let old = self.buffer(side).bytes[target];
            let new = (high << 4) | digit;
            self.set_shared_pending(None);
            let became_dirty = new != old && !self.buffer(side).dirty;
            if new != old {
                self.buffer_mut(side).bytes[target] = new;
                self.buffer_mut(side).dirty = true;
            }
            let next = (target + 1).min(len - 1);
            self.set_shared_selection(next, next, Nibble::High);
            self.ensure_visible(side, next);
            if new != old {
                EditOutcome::Changed {
                    addr: target,
                    value: new,
                    became_dirty,
                }
            } else {
                EditOutcome::Unchanged { addr: target }
            }
        } else {
            self.set_shared_pending(Some((target, digit)));
            self.set_shared_selection(target, target, Nibble::Low);
            self.ensure_visible(side, target);
            EditOutcome::Staged {
                addr: target,
                high: digit,
            }
        }
    }

    /// Copy the current selection (or the cursor byte) from the active buffer.
    pub fn copy_text(&mut self) -> Option<(Vec<u8>, String)> {
        let side = self.active;
        let len = self.buffer(side).len();
        if len == 0 {
            return None;
        }
        let (start, end) = match self.selection(side) {
            Some(sel) => (sel.start().min(len - 1), sel.end_exclusive().min(len)),
            None => {
                let pos = self.cursor[side.index()].map(|c| c.pos.min(len - 1))?;
                (pos, pos + 1)
            }
        };
        let bytes = self.buffer(side).bytes[start..end].to_vec();
        if bytes.is_empty() {
            return None;
        }
        self.clipboard = bytes.clone();
        let text = encode_hex(&bytes);
        Some((bytes, text))
    }

    pub fn copy_selection_bytes(&mut self) -> Option<Vec<u8>> {
        self.copy_text().map(|(bytes, _)| bytes)
    }

    pub fn paste_bytes(&mut self, bytes: &[u8]) -> PasteOutcome {
        if self.active != HexSide::Write || self.buffer(HexSide::Write).read_only {
            return PasteOutcome::ReadOnly;
        }
        let len = self.buffer(HexSide::Write).len();
        if len == 0 {
            return PasteOutcome::Empty;
        }
        if bytes.is_empty() {
            return PasteOutcome::Invalid;
        }
        let target = self
            .selection(HexSide::Write)
            .map(|s| s.start())
            .unwrap_or_else(|| {
                self.cursor[HexSide::Write.index()]
                    .map(|c| c.pos)
                    .unwrap_or(0)
            });
        self.paste_bytes_at(bytes, target, false)
    }

    /// Insert bytes at the selection/cursor start, shifting the existing tail
    /// toward higher addresses and clipping at the buffer length.
    pub fn paste_bytes_insert(&mut self, bytes: &[u8]) -> PasteOutcome {
        if self.active != HexSide::Write || self.buffer(HexSide::Write).read_only {
            return PasteOutcome::ReadOnly;
        }
        let len = self.buffer(HexSide::Write).len();
        if len == 0 {
            return PasteOutcome::Empty;
        }
        if bytes.is_empty() {
            return PasteOutcome::Invalid;
        }
        let target = self
            .selection(HexSide::Write)
            .map(|s| s.start())
            .unwrap_or_else(|| {
                self.cursor[HexSide::Write.index()]
                    .map(|c| c.pos)
                    .unwrap_or(0)
            });
        self.paste_bytes_at(bytes, target, true)
    }

    /// Paste/insert bytes at an explicit offset (legacy `hex_paste` computes
    /// the offset from the selection or the range inputs).
    pub fn paste_bytes_at(&mut self, bytes: &[u8], target: usize, insert: bool) -> PasteOutcome {
        if self.active != HexSide::Write || self.buffer(HexSide::Write).read_only {
            return PasteOutcome::ReadOnly;
        }
        let len = self.buffer(HexSide::Write).len();
        if len == 0 {
            return PasteOutcome::Empty;
        }
        if bytes.is_empty() {
            return PasteOutcome::Invalid;
        }
        if target >= len {
            return PasteOutcome::Pasted {
                written: 0,
                addr: target,
                became_dirty: false,
            };
        }
        let written = bytes.len().min(len - target);
        if insert {
            let write = &mut self.buffers[HexSide::Write.index()];
            let mut became_dirty = false;
            if !write.dirty {
                became_dirty = true;
                write.dirty = true;
            }
            let tail_end = write.bytes.len();
            let tail_start = tail_end.saturating_sub(written);
            let mut new_bytes = Vec::with_capacity(tail_end - target);
            new_bytes.extend_from_slice(&bytes[..written]);
            if target < tail_start {
                new_bytes.extend_from_slice(&write.bytes[target..tail_start]);
            }
            write.bytes[target..].copy_from_slice(&new_bytes);
            let end = target + written - 1;
            self.set_shared_pending(None);
            self.set_shared_selection(target, end, Nibble::High);
            self.ensure_visible(HexSide::Write, end);
            PasteOutcome::Pasted {
                written,
                addr: target,
                became_dirty,
            }
        } else {
            let mut became_dirty = false;
            for (offset, &b) in bytes[..written].iter().enumerate() {
                let idx = target + offset;
                if self.buffers[HexSide::Write.index()].bytes[idx] != b {
                    if !self.buffers[HexSide::Write.index()].dirty {
                        became_dirty = true;
                    }
                    self.buffers[HexSide::Write.index()].bytes[idx] = b;
                    self.buffers[HexSide::Write.index()].dirty = true;
                }
            }
            let end = target + written - 1;
            self.set_shared_selection(target, end, Nibble::High);
            self.set_shared_pending(None);
            self.ensure_visible(HexSide::Write, end);
            PasteOutcome::Pasted {
                written,
                addr: target,
                became_dirty,
            }
        }
    }

    pub fn paste_text(&mut self, text: &str) -> PasteOutcome {
        match parse_hex(text) {
            Some(bytes) if !bytes.is_empty() => self.paste_bytes(&bytes),
            _ => {
                if self.active != HexSide::Write {
                    PasteOutcome::ReadOnly
                } else {
                    PasteOutcome::Invalid
                }
            }
        }
    }

    pub fn paste_internal(&mut self) -> PasteOutcome {
        let bytes = self.clipboard.clone();
        self.paste_bytes(&bytes)
    }

    /// Fill the selected range (or the whole active write buffer when nothing
    /// is selected) with `value`.
    pub fn fill(&mut self, value: u8) -> FillOutcome {
        if self.active != HexSide::Write || self.buffer(HexSide::Write).read_only {
            return FillOutcome::ReadOnly;
        }
        let len = self.buffer(HexSide::Write).len();
        if len == 0 {
            return FillOutcome::Empty;
        }
        let (start, end) = self.selected_range(HexSide::Write).unwrap_or((0, len));
        let mut changed = 0usize;
        let mut became_dirty = false;
        for byte in &mut self.buffers[HexSide::Write.index()].bytes[start..end] {
            if *byte != value {
                if !self.buffers[HexSide::Write.index()].dirty {
                    became_dirty = true;
                }
                *byte = value;
                self.buffers[HexSide::Write.index()].dirty = true;
                changed += 1;
            }
        }
        self.set_shared_pending(None);
        // Collapse a multi-byte selection to the filled range start for editing.
        if let Some(sel) = self.selection(HexSide::Write)
            && sel.len() > 1
        {
            self.set_shared_selection(start, end - 1, Nibble::High);
        }
        FillOutcome::Filled {
            bytes: end - start,
            changed,
            addr: start,
            became_dirty,
        }
    }

    pub fn diff_count(&self) -> usize {
        let a = &self.buffers[HexSide::Write.index()].bytes;
        let b = &self.buffers[HexSide::Read.index()].bytes;
        a.iter().zip(b.iter()).filter(|(x, y)| x != y).count()
    }

    pub fn first_diff(&self) -> Option<usize> {
        let a = &self.buffers[HexSide::Write.index()].bytes;
        let b = &self.buffers[HexSide::Read.index()].bytes;
        a.iter().zip(b.iter()).position(|(x, y)| x != y)
    }

    pub fn diff_at(&self, index: usize) -> bool {
        let w = &self.buffers[HexSide::Write.index()].bytes;
        let r = &self.buffers[HexSide::Read.index()].bytes;
        matches!((w.get(index), r.get(index)), (Some(a), Some(b)) if a != b)
    }

    /// Replace write buffer contents (used by "copy readout to write buffer").
    pub fn replace_write(&mut self, mut buffer: HexBuffer) {
        buffer.read_only = false;
        self.buffers[HexSide::Write.index()] = buffer;
        self.selection[HexSide::Write.index()] = None;
        self.cursor[HexSide::Write.index()] = None;
        self.pending[HexSide::Write.index()] = None;
        self.scroll_rows[HexSide::Write.index()] = 0;
        if self.sync_scroll {
            self.scroll_rows[HexSide::Read.index()] = 0;
        }
    }

    pub fn replace_read(&mut self, mut buffer: HexBuffer) {
        buffer.read_only = true;
        self.buffers[HexSide::Read.index()] = buffer;
        self.selection[HexSide::Read.index()] = None;
        self.cursor[HexSide::Read.index()] = None;
        self.pending[HexSide::Read.index()] = None;
        self.scroll_rows[HexSide::Read.index()] = 0;
        if self.sync_scroll {
            self.scroll_rows[HexSide::Write.index()] = 0;
        }
    }

    /// Hit test a point in panel-local coordinates (origin = panel top-left).
    /// Coordinates in the title, column header, info bar or gutters miss.
    pub fn hit_test(
        &self,
        side: HexSide,
        m: &HexMetrics,
        x: f64,
        y: f64,
        panel_h: f64,
    ) -> Option<HexHit> {
        let len = self.buffer(side).len();
        if len == 0 {
            return None;
        }
        let rows_top = m.rows_top();
        let rows_h = m.rows_height(panel_h);
        if y < rows_top || y >= rows_top + rows_h || rows_h <= 0.0 {
            return None;
        }
        let row_off = ((y - rows_top) / m.row_h).floor() as usize;
        if row_off >= m.view_rows(panel_h).max(1) {
            return None;
        }
        let (col, nibble, area) = self.column_at(m, x)?;
        let index = (self.scroll(side) + row_off) * HEX_ROW_BYTES + col;
        if index >= len {
            return None;
        }
        Some(HexHit {
            side,
            index,
            nibble,
            area,
        })
    }

    fn column_at(&self, m: &HexMetrics, x: f64) -> Option<(usize, Nibble, HitArea)> {
        let hex_end = m.hex_x + HEX_ROW_BYTES as f64 * m.cell_w;
        if x >= m.hex_x && x < hex_end {
            let rel = (x - m.hex_x) / m.cell_w;
            let col = (rel.floor() as usize).min(HEX_ROW_BYTES - 1);
            let within = x - (m.hex_x + col as f64 * m.cell_w);
            let nibble = if within >= m.char_w {
                Nibble::Low
            } else {
                Nibble::High
            };
            return Some((col, nibble, HitArea::Hex));
        }
        if m.show_ascii {
            let ascii_end = m.ascii_x + HEX_ROW_BYTES as f64 * m.char_w;
            if x >= m.ascii_x && x < ascii_end {
                let col = (((x - m.ascii_x) / m.char_w).floor() as usize).min(HEX_ROW_BYTES - 1);
                return Some((col, Nibble::High, HitArea::Ascii));
            }
        }
        None
    }
}

pub fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&format!("{b:02X}"));
    }
    out
}

/// Parse pasted hex text ("AA BB CC", "0xAABBCC", comma/space/newline separated).
/// Returns `None` for non-hex characters or an odd number of nibbles.
pub fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let mut nibbles: Vec<u8> = Vec::new();
    let bytes_chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < bytes_chars.len() {
        let ch = bytes_chars[i];
        if ch.is_whitespace() || matches!(ch, ',' | ';' | ':' | '-' | '_') {
            i += 1;
            continue;
        }
        if ch == '0' && i + 1 < bytes_chars.len() && matches!(bytes_chars[i + 1], 'x' | 'X') {
            i += 2;
            continue;
        }
        let d = ch.to_digit(16)? as u8;
        nibbles.push(d);
        if nibbles.len() > 2 * 1024 * 1024 {
            return None;
        }
        i += 1;
    }
    if nibbles.is_empty() || !nibbles.len().is_multiple_of(2) {
        return None;
    }
    Some(
        nibbles
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| (p[0] << 4) | p[1])
            .collect(),
    )
}

/// Parse clipboard text as hex bytes when it consists solely of hex digits
/// and common separators (`0x` prefixes allowed); otherwise use the trimmed
/// UTF-8 text bytes (legacy `clipboard::parse_clipboard_bytes`).
pub fn parse_clipboard_bytes(text: &str) -> Option<Vec<u8>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut digits = String::with_capacity(chars.len());
    let mut hex_like = true;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_ascii_whitespace() || matches!(ch, ',' | ';' | ':' | '-') {
            index += 1;
            continue;
        }
        if ch == '0'
            && chars
                .get(index + 1)
                .is_some_and(|next| matches!(next, 'x' | 'X'))
        {
            index += 2;
            continue;
        }
        if ch.is_ascii_hexdigit() {
            digits.push(ch);
            index += 1;
            continue;
        }
        hex_like = false;
        break;
    }
    if hex_like && !digits.is_empty() && digits.len().is_multiple_of(2) {
        let mut bytes = Vec::with_capacity(digits.len() / 2);
        let raw = digits.as_bytes();
        let (chunks, remainder) = raw.as_chunks::<2>();
        debug_assert!(remainder.is_empty());
        for chunk in chunks {
            let high = (chunk[0] as char).to_digit(16)?;
            let low = (chunk[1] as char).to_digit(16)?;
            bytes.push(((high << 4) | low) as u8);
        }
        return Some(bytes);
    }
    Some(trimmed.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CW: f64 = 7.8;

    fn sample_ws() -> HexWorkspace {
        let mut bytes: Vec<u8> = (0..256u32).map(|i| (i & 0xFF) as u8).collect();
        let mut read = bytes.clone();
        read[0x12] = 0xAA;
        read[0x80] = 0x55;
        bytes[0x12] = 0xBB;
        let write = HexBuffer {
            file_name: Some("demo.bin".into()),
            bytes,
            dirty: false,
            read_only: false,
            simulated: true,
            read_time: None,
        };
        let read = HexBuffer {
            file_name: None,
            bytes: read,
            dirty: false,
            read_only: true,
            simulated: true,
            read_time: Some("12:04:21".into()),
        };
        let mut ws = HexWorkspace::new(write, read);
        ws.set_view_rows(8);
        ws
    }

    #[test]
    fn metrics_pick_full_or_compact_layout_from_width() {
        let wide = HexMetrics::compute(CW, 549.0);
        assert!(wide.show_ascii, "wide panel should show ASCII");
        let compact = HexMetrics::compute(CW, 426.0);
        assert!(
            !compact.show_ascii,
            "narrow panel must drop ASCII rather than clip"
        );
        let needed_full = HexMetrics::needed_width(CW, true);
        let needed_compact = HexMetrics::needed_width(CW, false);
        assert!(needed_compact < 426.0);
        assert!(needed_full > 426.0 && needed_full <= 549.0);
    }

    #[test]
    fn hit_test_maps_hex_nibbles_and_ascii_columns() {
        let mut ws = sample_ws();
        let m = HexMetrics::compute(CW, 560.0);
        let panel_h = 400.0;
        ws.scroll_rows[0] = 2;
        // Row 0 of the viewport is buffer row 2 (0x20..0x2F).
        let y = m.rows_top() + 5.0;
        let hit_col3 = ws
            .hit_test(
                HexSide::Write,
                &m,
                m.hex_x + 3.0 * m.cell_w + 1.0,
                y,
                panel_h,
            )
            .expect("hex hit");
        assert_eq!(hit_col3.index, 0x23);
        assert_eq!(hit_col3.nibble, Nibble::High);
        assert_eq!(hit_col3.area, HitArea::Hex);
        let hit_low = ws
            .hit_test(
                HexSide::Write,
                &m,
                m.hex_x + 3.0 * m.cell_w + m.char_w + 2.0,
                y,
                panel_h,
            )
            .unwrap();
        assert_eq!(hit_low.nibble, Nibble::Low);
        assert_eq!(hit_low.index, 0x23);
        // ASCII column maps to the same byte.
        let hit_ascii = ws
            .hit_test(HexSide::Write, &m, m.ascii_x + 3.5 * m.char_w, y, panel_h)
            .unwrap();
        assert_eq!(hit_ascii.index, 0x23);
        assert_eq!(hit_ascii.area, HitArea::Ascii);
        // Address column and header miss.
        assert!(ws.hit_test(HexSide::Write, &m, 4.0, y, panel_h).is_none());
        assert!(
            ws.hit_test(HexSide::Write, &m, m.hex_x + 5.0, 10.0, panel_h)
                .is_none()
        );
    }

    #[test]
    fn hit_test_respects_last_partial_row_and_empty_buffer() {
        let mut ws = sample_ws();
        ws.buffers[0].bytes.truncate(0x23 + 1);
        let m = HexMetrics::compute(CW, 560.0);
        let y = m.rows_top() + 2.0 * m.row_h + 3.0;
        // Row 2 col 3 is the last valid byte; col 4 is out of range.
        assert!(
            ws.hit_test(HexSide::Write, &m, m.hex_x + 3.0 * m.cell_w + 1.0, y, 400.0)
                .is_some()
        );
        assert!(
            ws.hit_test(HexSide::Write, &m, m.hex_x + 4.0 * m.cell_w + 1.0, y, 400.0)
                .is_none()
        );
        ws.buffers[0].bytes.clear();
        assert!(
            ws.hit_test(HexSide::Write, &m, m.hex_x + 1.0, m.rows_top() + 2.0, 400.0)
                .is_none()
        );
    }

    #[test]
    fn drag_beyond_visible_rows_extends_selection_without_scrolling() {
        let mut ws = sample_ws();
        ws.set_view_rows(4);
        assert!(ws.scroll_to(HexSide::Write, 4));
        let start = ws.scroll(HexSide::Write) * HEX_ROW_BYTES + 2;
        ws.begin_click(HexSide::Write, start, Nibble::High);
        let end = ws.view_len() - 1;
        assert!(ws.drag_to(HexSide::Write, end));
        assert_eq!(ws.scroll(HexSide::Write), 4);
        assert_eq!(
            ws.selection(HexSide::Write),
            Some(Selection::new(start, end))
        );
        assert_eq!(ws.selection(HexSide::Read), ws.selection(HexSide::Write));
        ws.end_drag();
    }

    #[test]
    fn click_drag_and_shift_navigation_build_selection_ranges() {
        let mut ws = sample_ws();
        ws.begin_click(HexSide::Write, 0x10, Nibble::High);
        assert_eq!(ws.active, HexSide::Write);
        assert_eq!(ws.selection(HexSide::Write), Some(Selection::single(0x10)));
        assert!(ws.drag_to(HexSide::Write, 0x18));
        assert_eq!(
            ws.selection(HexSide::Write),
            Some(Selection::new(0x10, 0x18))
        );
        ws.end_drag();
        assert!(!ws.drag_to(HexSide::Write, 0x20));
        assert_eq!(ws.selected_range(HexSide::Write), Some((0x10, 0x19)));
        // Reverse drag normalizes.
        let sel = Selection::new(0x20, 0x10);
        assert_eq!(sel.start(), 0x10);
        assert_eq!(sel.end_inclusive(), 0x20);
        assert_eq!(sel.len(), 17);
        assert!(sel.contains(0x10) && sel.contains(0x20) && !sel.contains(0x21));

        // Cursor moves with arrows, Shift extends from the anchor.
        ws.cursor[0] = Some(SideCursor {
            pos: 0x10,
            nibble: Nibble::High,
        });
        ws.selection[0] = Some(Selection::single(0x10));
        ws.navigate(NavKey::Right, true);
        ws.navigate(NavKey::Right, true);
        assert_eq!(
            ws.selection(HexSide::Write),
            Some(Selection::new(0x10, 0x12))
        );
        // Without Shift collapses to the new cursor.
        ws.navigate(NavKey::Down, false);
        assert_eq!(ws.selection(HexSide::Write), Some(Selection::single(0x22)));
        assert_eq!(ws.cursor_pos(HexSide::Write), Some(0x22));
    }

    #[test]
    fn navigation_clamps_and_scrolls_to_keep_cursor_visible() {
        let mut ws = sample_ws();
        ws.set_view_rows(4);
        ws.jump_to(HexSide::Write, 0x00);
        ws.navigate(NavKey::End, false);
        assert_eq!(ws.cursor_pos(HexSide::Write), Some(0x0F));
        ws.navigate(NavKey::Home, false);
        assert_eq!(ws.cursor_pos(HexSide::Write), Some(0x00));
        ws.navigate(NavKey::PageDown, false);
        assert_eq!(ws.cursor_pos(HexSide::Write), Some(0xA0));
        assert_eq!(ws.scroll(HexSide::Write), 0xA0 / 16 + 1 - 4);
        // Both panels stay in sync by default.
        assert_eq!(ws.scroll(HexSide::Read), ws.scroll(HexSide::Write));
        ws.jump_to(HexSide::Read, 0xFF);
        assert_eq!(ws.active, HexSide::Read);
        assert_eq!(ws.cursor_pos(HexSide::Read), Some(0xFF));
        assert!(ws.scroll(HexSide::Read) > 0);
        assert_eq!(ws.scroll(HexSide::Write), ws.scroll(HexSide::Read));
    }

    #[test]
    fn sync_scroll_can_be_disabled() {
        let mut ws = sample_ws();
        ws.sync_scroll = false;
        ws.set_view_rows(4);
        ws.scroll_by(Some(HexSide::Write), 3);
        assert_eq!(ws.scroll(HexSide::Write), 3);
        assert_eq!(ws.scroll(HexSide::Read), 0);
        ws.sync_scroll = true;
        ws.scroll_by(Some(HexSide::Write), 1);
        assert_eq!(ws.scroll(HexSide::Read), 4);
    }

    #[test]
    fn nibble_edit_stages_high_nibble_then_commits_and_advances() {
        let mut ws = sample_ws();
        ws.buffers[0].bytes[0x10] = 0x12;
        ws.begin_click(HexSide::Write, 0x10, Nibble::High);
        ws.end_drag();
        // First digit only stages; the buffer stays untouched until the low
        // nibble arrives (legacy pending-nibble semantics).
        let r1 = ws.edit_hex_digit(0xA);
        assert_eq!(
            r1,
            EditOutcome::Staged {
                addr: 0x10,
                high: 0xA
            }
        );
        assert_eq!(ws.buffer(HexSide::Write).bytes[0x10], 0x12);
        assert!(!ws.buffer(HexSide::Write).dirty);
        assert_eq!(ws.cursor_pos(HexSide::Write), Some(0x10));
        assert_eq!(ws.pending_nibble(), Some((0x10, 0xA)));
        let r2 = ws.edit_hex_digit(0x4);
        assert_eq!(
            r2,
            EditOutcome::Changed {
                addr: 0x10,
                value: 0xA4,
                became_dirty: true
            }
        );
        assert!(ws.buffer(HexSide::Write).dirty);
        assert_eq!(ws.buffer(HexSide::Write).bytes[0x10], 0xA4);
        assert_eq!(ws.pending_nibble(), None);
        assert_eq!(ws.cursor_pos(HexSide::Write), Some(0x11));
        assert_eq!(ws.cursor_nibble(HexSide::Write), Nibble::High);
        // Typing the same byte again reports Unchanged once committed.
        ws.jump_to(HexSide::Write, 0x10);
        assert_eq!(
            ws.edit_hex_digit(0xA),
            EditOutcome::Staged {
                addr: 0x10,
                high: 0xA
            }
        );
        assert_eq!(
            ws.edit_hex_digit(0x4),
            EditOutcome::Unchanged { addr: 0x10 }
        );
        assert_eq!(ws.cursor_pos(HexSide::Write), Some(0x11));
    }

    #[test]
    fn pending_nibble_is_cleared_by_escape_click_and_navigation() {
        let mut ws = sample_ws();
        ws.begin_click(HexSide::Write, 0x10, Nibble::High);
        ws.end_drag();
        assert!(matches!(
            ws.edit_hex_digit(0x1),
            EditOutcome::Staged {
                addr: 0x10,
                high: 1
            }
        ));
        ws.cancel_pending_nibble();
        assert_eq!(ws.pending_nibble(), None);
        assert_eq!(ws.buffer(HexSide::Write).bytes[0x10], 0x10);

        assert!(matches!(
            ws.edit_hex_digit(0x2),
            EditOutcome::Staged {
                addr: 0x10,
                high: 2
            }
        ));
        ws.navigate(NavKey::Right, false);
        assert_eq!(ws.pending_nibble(), None);
        assert_eq!(ws.buffer(HexSide::Write).bytes[0x10], 0x10);

        assert!(matches!(
            ws.edit_hex_digit(0x3),
            EditOutcome::Staged {
                addr: 0x11,
                high: 3
            }
        ));
        ws.begin_click(HexSide::Write, 0x14, Nibble::High);
        ws.end_drag();
        assert_eq!(ws.pending_nibble(), None);
        assert!(matches!(
            ws.edit_hex_digit(0x4),
            EditOutcome::Staged {
                addr: 0x14,
                high: 4
            }
        ));
        assert_eq!(ws.pending_nibble(), Some((0x14, 4)));
    }

    #[test]
    fn editing_selection_starts_at_first_selected_byte_and_read_side_is_read_only() {
        let mut ws = sample_ws();
        ws.begin_click(HexSide::Write, 0x10, Nibble::High);
        ws.drag_to(HexSide::Write, 0x13);
        ws.end_drag();
        let r = ws.edit_hex_digit(0x9);
        // The first nibble stages at the first selected byte without editing.
        assert_eq!(
            r,
            EditOutcome::Staged {
                addr: 0x10,
                high: 9
            }
        );
        assert_eq!(ws.buffer(HexSide::Write).bytes[0x10], 0x10);
        assert_eq!(ws.selection(HexSide::Write), Some(Selection::single(0x10)));
        let r = ws.edit_hex_digit(0x5);
        assert_eq!(
            r,
            EditOutcome::Changed {
                addr: 0x10,
                value: 0x95,
                became_dirty: true
            }
        );
        assert_eq!(ws.buffer(HexSide::Write).bytes[0x10], 0x95);

        ws.set_active(HexSide::Read);
        ws.begin_click(HexSide::Read, 0x10, Nibble::High);
        ws.end_drag();
        assert_eq!(ws.edit_hex_digit(0x1), EditOutcome::ReadOnly);
        assert!(!ws.buffer(HexSide::Read).dirty);
        let before = ws.buffer(HexSide::Read).bytes[0x10];
        assert_eq!(ws.paste_bytes(&[1, 2, 3]), PasteOutcome::ReadOnly);
        assert_eq!(ws.fill(0xFF), FillOutcome::ReadOnly);
        assert_eq!(ws.buffer(HexSide::Read).bytes[0x10], before);
    }

    #[test]
    fn copy_encode_and_parse_pasted_hex() {
        let mut ws = sample_ws();
        ws.begin_click(HexSide::Write, 0x10, Nibble::High);
        ws.drag_to(HexSide::Write, 0x13);
        ws.end_drag();
        let (bytes, text) = ws.copy_text().expect("copy");
        assert_eq!(bytes, vec![0x10, 0x11, 0xBB, 0x13]);
        assert_eq!(text, "10 11 BB 13");
        assert_eq!(ws.clipboard, bytes);

        assert_eq!(
            parse_hex("AA BB\ncc, 0xDD"),
            Some(vec![0xAA, 0xBB, 0xCC, 0xDD])
        );
        assert_eq!(parse_hex("0xDEADBEEF"), Some(vec![0xDE, 0xAD, 0xBE, 0xEF]));
        assert_eq!(parse_hex("A B C"), None);
        assert_eq!(parse_hex("GG"), None);
        assert_eq!(parse_hex("   "), None);

        // Paste overwrites from the selection start and selects what was pasted.
        ws.selection[0] = Some(Selection::single(0x20));
        ws.cursor[0] = Some(SideCursor {
            pos: 0x20,
            nibble: Nibble::High,
        });
        ws.buffers[0].dirty = false;
        let outcome = ws.paste_text("DE AD BE EF");
        assert_eq!(
            outcome,
            PasteOutcome::Pasted {
                written: 4,
                addr: 0x20,
                became_dirty: true
            }
        );
        assert_eq!(
            &ws.buffer(HexSide::Write).bytes[0x20..0x24],
            &[0xDE, 0xAD, 0xBE, 0xEF]
        );
        assert_eq!(ws.selected_range(HexSide::Write), Some((0x20, 0x24)));
        assert!(ws.buffer(HexSide::Write).dirty);
        // Paste near the end is clamped to the buffer length.
        ws.selection[0] = Some(Selection::single(0xFE));
        ws.paste_bytes(&[1, 2, 3, 4]);
        assert_eq!(&ws.buffer(HexSide::Write).bytes[0xFE..], &[1, 2]);
    }

    #[test]
    fn fill_selection_marks_clean_bytes_dirty_only_when_changed() {
        let mut ws = sample_ws();
        ws.buffers[0].dirty = false;
        for b in &mut ws.buffers[0].bytes[0x10..0x20] {
            *b = 0x12;
        }
        ws.buffers[0].bytes[0x12] = 0xBB;
        ws.begin_click(HexSide::Write, 0x10, Nibble::High);
        ws.drag_to(HexSide::Write, 0x1F);
        ws.end_drag();
        // Filling with 0x12 changes only the one byte that differs (0x12 = 0xBB).
        let outcome = ws.fill(0x12);
        match outcome {
            FillOutcome::Filled {
                bytes,
                changed,
                addr,
                became_dirty,
            } => {
                assert_eq!(bytes, 16);
                assert_eq!(changed, 1);
                assert_eq!(addr, 0x10);
                assert!(became_dirty);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(ws.buffer(HexSide::Write).dirty);
        // Selection stays on the filled range.
        assert_eq!(ws.selected_range(HexSide::Write), Some((0x10, 0x20)));
        // Filling again with the same value changes nothing and keeps dirty.
        match ws.fill(0x12) {
            FillOutcome::Filled {
                changed,
                became_dirty,
                ..
            } => {
                assert_eq!(changed, 0);
                assert!(!became_dirty);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn diff_helpers_locate_first_mismatch() {
        let ws = sample_ws();
        assert_eq!(ws.diff_count(), 2);
        assert_eq!(ws.first_diff(), Some(0x12));
        assert!(ws.diff_at(0x12));
        assert!(ws.diff_at(0x80));
        assert!(!ws.diff_at(0x13));
        assert!(!ws.diff_at(0xFFFF));
    }
}
