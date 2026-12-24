// SPDX-License-Identifier: GPL-3.0-or-later
//! Colour and typography tokens for the workbench.
//!
//! Dark is the default workbench palette and matches the incumbent Windows
//! workbench: charcoal canvas, slightly lighter rounded panels, one-pixel
//! borders, light-blue selection, green reserved for auto/success, red for
//! erase/stop/error and amber for warnings. A light mapping is provided so the
//! painted surface can follow a future theme switch; native widgets keep their
//! platform shapes and pick up an equivalent palette.

#![allow(dead_code)] // Reusable API exercised by tests and reserved for engine wiring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    Dark,
    Light,
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    /// Application background behind panels.
    pub bg: Rgba,
    /// Rounded panel surface.
    pub panel: Rgba,
    /// Slightly lifted input / hover surface.
    pub panel_alt: Rgba,
    /// Native input base.
    pub input_bg: Rgba,
    /// One-pixel panel border.
    pub border: Rgba,
    /// Stronger separator / outline.
    pub border_strong: Rgba,
    pub ink: Rgba,
    pub ink_soft: Rgba,
    pub muted: Rgba,
    pub dim: Rgba,

    /// HEX canvas surface.
    pub hex_bg: Rgba,
    /// HEX column header strip.
    pub hex_header_bg: Rgba,
    pub hex_header_text: Rgba,
    /// HEX footer info strip.
    pub hex_info_bar: Rgba,
    /// Cursor row tint.
    pub hex_row_cursor: Rgba,
    /// Blue selection fill.
    pub selection_bg: Rgba,
    /// Cursor byte fill.
    pub selection_cursor: Rgba,
    pub selection_text: Rgba,
    /// Light-blue accent (selection, focus, links).
    pub accent: Rgba,
    pub accent_soft: Rgba,
    /// Active range tab pill.
    pub tab_active_bg: Rgba,
    pub tab_active_fg: Rgba,

    /// Green: auto program / success only.
    pub green: Rgba,
    pub green_hover: Rgba,
    pub green_pressed: Rgba,
    pub green_disabled_bg: Rgba,
    pub green_disabled_fg: Rgba,
    pub green_text: Rgba,

    /// Red: erase / stop / error.
    pub red: Rgba,
    pub red_hover: Rgba,
    pub red_pressed: Rgba,
    pub red_text: Rgba,
    pub red_disabled_fg: Rgba,
    /// Subtle red-tinted erase button surface.
    pub erase_bg: Rgba,
    pub erase_hover: Rgba,
    pub erase_border: Rgba,
    /// Filled stop button.
    pub stop_bg: Rgba,
    pub stop_hover: Rgba,
    pub stop_border: Rgba,
    pub stop_fg: Rgba,

    /// Amber: warnings, skip-blank, simulated badge.
    pub amber: Rgba,
    pub amber_text: Rgba,
    pub amber_soft_bg: Rgba,
    pub amber_border: Rgba,

    /// Diff accents (write side green, read side amber).
    pub diff_write_text: Rgba,
    pub diff_write_bg: Rgba,
    pub diff_read_text: Rgba,
    pub diff_read_bg: Rgba,

    pub progress_track: Rgba,
    pub progress_fill: Rgba,
    pub progress_fill_done: Rgba,
    pub scrollbar: Rgba,
    pub mock_badge_bg: Rgba,
    pub mock_badge_fg: Rgba,
    pub status_dot_off: Rgba,
}

pub const DARK: Palette = Palette {
    bg: Rgba::rgb(32, 32, 32),
    panel: Rgba::rgb(43, 43, 43),
    panel_alt: Rgba::rgb(56, 56, 56),
    input_bg: Rgba::rgb(27, 29, 33),
    border: Rgba::rgb(58, 61, 68),
    border_strong: Rgba::rgb(76, 80, 88),
    ink: Rgba::rgb(235, 235, 235),
    ink_soft: Rgba::rgb(210, 214, 222),
    muted: Rgba::rgb(170, 170, 170),
    dim: Rgba::rgb(118, 123, 133),

    hex_bg: Rgba::rgb(27, 29, 33),
    hex_header_bg: Rgba::rgb(43, 46, 53),
    hex_header_text: Rgba::rgb(122, 167, 255),
    hex_info_bar: Rgba::rgb(37, 39, 44),
    hex_row_cursor: Rgba::rgb(46, 44, 39),
    selection_bg: Rgba::rgb(45, 72, 105),
    selection_cursor: Rgba::rgb(64, 104, 154),
    selection_text: Rgba::rgb(255, 255, 255),
    accent: Rgba::rgb(122, 167, 255),
    accent_soft: Rgba::rgb(183, 215, 242),
    tab_active_bg: Rgba::rgb(183, 215, 242),
    tab_active_fg: Rgba::rgb(16, 24, 34),

    green: Rgba::rgb(24, 132, 56),
    green_hover: Rgba::rgb(32, 150, 66),
    green_pressed: Rgba::rgb(16, 110, 44),
    green_disabled_bg: Rgba::rgb(52, 76, 58),
    green_disabled_fg: Rgba::rgb(170, 196, 176),
    green_text: Rgba::rgb(108, 203, 95),

    red: Rgba::rgb(196, 43, 28),
    red_hover: Rgba::rgb(214, 58, 42),
    red_pressed: Rgba::rgb(164, 32, 20),
    red_text: Rgba::rgb(255, 110, 110),
    red_disabled_fg: Rgba::rgb(170, 120, 114),
    erase_bg: Rgba::rgb(52, 38, 36),
    erase_hover: Rgba::rgb(74, 42, 37),
    erase_border: Rgba::rgb(122, 64, 56),
    stop_bg: Rgba::rgb(94, 50, 45),
    stop_hover: Rgba::rgb(117, 58, 51),
    stop_border: Rgba::rgb(196, 43, 28),
    stop_fg: Rgba::rgb(255, 214, 208),

    amber: Rgba::rgb(255, 190, 60),
    amber_text: Rgba::rgb(255, 190, 102),
    amber_soft_bg: Rgba::rgb(51, 47, 35),
    amber_border: Rgba::rgb(138, 106, 44),

    diff_write_text: Rgba::rgb(130, 220, 140),
    diff_write_bg: Rgba::rgb(31, 58, 38),
    diff_read_text: Rgba::rgb(255, 190, 102),
    diff_read_bg: Rgba::rgb(62, 50, 32),

    progress_track: Rgba::rgb(43, 46, 53),
    progress_fill: Rgba::rgb(75, 140, 205),
    progress_fill_done: Rgba::rgb(52, 168, 83),
    scrollbar: Rgba::rgb(76, 80, 88),
    mock_badge_bg: Rgba::rgb(62, 50, 32),
    mock_badge_fg: Rgba::rgb(255, 190, 102),
    status_dot_off: Rgba::rgb(150, 154, 162),
};

/// Light mapping of the same semantic tokens (not the default workbench).
pub const LIGHT: Palette = Palette {
    bg: Rgba::rgb(243, 244, 246),
    panel: Rgba::rgb(255, 255, 255),
    panel_alt: Rgba::rgb(237, 241, 247),
    input_bg: Rgba::rgb(255, 255, 255),
    border: Rgba::rgb(205, 208, 214),
    border_strong: Rgba::rgb(170, 174, 182),
    ink: Rgba::rgb(20, 20, 20),
    ink_soft: Rgba::rgb(38, 42, 48),
    muted: Rgba::rgb(90, 90, 90),
    dim: Rgba::rgb(130, 134, 142),

    hex_bg: Rgba::rgb(255, 255, 255),
    hex_header_bg: Rgba::rgb(237, 241, 247),
    hex_header_text: Rgba::rgb(0, 51, 170),
    hex_info_bar: Rgba::rgb(247, 249, 252),
    hex_row_cursor: Rgba::rgb(247, 242, 218),
    selection_bg: Rgba::rgb(204, 228, 255),
    selection_cursor: Rgba::rgb(153, 204, 255),
    selection_text: Rgba::rgb(15, 25, 40),
    accent: Rgba::rgb(0, 51, 170),
    accent_soft: Rgba::rgb(153, 204, 255),
    tab_active_bg: Rgba::rgb(204, 228, 255),
    tab_active_fg: Rgba::rgb(10, 28, 52),

    green: Rgba::rgb(16, 124, 16),
    green_hover: Rgba::rgb(24, 140, 24),
    green_pressed: Rgba::rgb(12, 104, 12),
    green_disabled_bg: Rgba::rgb(204, 228, 204),
    green_disabled_fg: Rgba::rgb(68, 110, 68),
    green_text: Rgba::rgb(16, 124, 16),

    red: Rgba::rgb(196, 43, 28),
    red_hover: Rgba::rgb(214, 58, 42),
    red_pressed: Rgba::rgb(164, 32, 20),
    red_text: Rgba::rgb(160, 34, 22),
    red_disabled_fg: Rgba::rgb(132, 62, 54),
    erase_bg: Rgba::rgb(250, 232, 229),
    erase_hover: Rgba::rgb(245, 216, 212),
    erase_border: Rgba::rgb(206, 154, 148),
    stop_bg: Rgba::rgb(196, 43, 28),
    stop_hover: Rgba::rgb(214, 58, 42),
    stop_border: Rgba::rgb(160, 34, 22),
    stop_fg: Rgba::rgb(255, 255, 255),

    amber: Rgba::rgb(156, 78, 0),
    amber_text: Rgba::rgb(156, 78, 0),
    amber_soft_bg: Rgba::rgb(255, 244, 222),
    amber_border: Rgba::rgb(222, 184, 120),

    diff_write_text: Rgba::rgb(16, 124, 16),
    diff_write_bg: Rgba::rgb(224, 245, 228),
    diff_read_text: Rgba::rgb(156, 78, 0),
    diff_read_bg: Rgba::rgb(255, 238, 209),

    progress_track: Rgba::rgb(222, 226, 232),
    progress_fill: Rgba::rgb(0, 103, 192),
    progress_fill_done: Rgba::rgb(16, 124, 16),
    scrollbar: Rgba::rgb(170, 174, 182),
    mock_badge_bg: Rgba::rgb(255, 244, 222),
    mock_badge_fg: Rgba::rgb(156, 78, 0),
    status_dot_off: Rgba::rgb(145, 145, 145),
};

pub fn palette(theme: Theme) -> &'static Palette {
    match theme {
        Theme::Dark => &DARK,
        Theme::Light => &LIGHT,
    }
}

/// Families used by the painted canvas. On Linux the CJK family also carries
/// Latin glyphs; Windows/macOS use their system sans/mono families.
pub fn ui_font_family() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "Noto Sans CJK SC"
    }
    #[cfg(target_os = "windows")]
    {
        "Segoe UI"
    }
    #[cfg(target_os = "macos")]
    {
        "Helvetica Neue"
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        "sans-serif"
    }
}

pub fn mono_font_family() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "DejaVu Sans Mono"
    }
    #[cfg(target_os = "windows")]
    {
        "Cascadia Mono"
    }
    #[cfg(target_os = "macos")]
    {
        "Menlo"
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        "monospace"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_mapping_keeps_semantic_roles_distinct() {
        // Green/red/amber must stay distinguishable in both mappings.
        assert_ne!(LIGHT.green, LIGHT.red);
        assert_ne!(LIGHT.red, LIGHT.amber);
        assert_ne!(LIGHT.selection_bg, LIGHT.hex_bg);
        assert_ne!(DARK.selection_bg, DARK.hex_bg);
        assert_eq!(palette(Theme::Dark).hex_bg, DARK.hex_bg);
        assert_eq!(palette(Theme::Light).panel, LIGHT.panel);
    }
}
