// SPDX-License-Identifier: GPL-3.0-or-later
//! Colour and typography tokens for the workbench.
//!
//! The workbench follows the desktop colour scheme. Dark and light palettes
//! share one semantic map: neutral charcoal/surface hierarchy, one blue accent
//! for selection/focus/primary actions, green for success, red for destructive
//! or error states and amber for warnings. Native widgets receive an
//! equivalent palette from the platform shim.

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
    /// Panel surface.
    pub panel: Rgba,
    /// Secondary / hover surface.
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
    /// Selection fill.
    pub selection_bg: Rgba,
    /// Cursor byte fill.
    pub selection_cursor: Rgba,
    pub selection_text: Rgba,
    /// Accent (selection, focus, primary actions).
    pub accent: Rgba,
    /// Foreground on accent-filled controls.
    pub accent_fg: Rgba,
    pub accent_soft: Rgba,
    /// Active range tab surface.
    pub tab_active_bg: Rgba,
    pub tab_active_fg: Rgba,

    /// Green: success / connected only.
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
    /// Neutral erase button surface with a red cue on hover.
    pub erase_bg: Rgba,
    pub erase_hover: Rgba,
    pub erase_border: Rgba,
    /// Filled stop button.
    pub stop_bg: Rgba,
    pub stop_hover: Rgba,
    pub stop_border: Rgba,
    pub stop_fg: Rgba,

    /// Amber: warnings and simulated badges.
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
    bg: Rgba::rgb(27, 29, 32),
    panel: Rgba::rgb(35, 38, 42),
    panel_alt: Rgba::rgb(44, 48, 53),
    input_bg: Rgba::rgb(21, 23, 26),
    border: Rgba::rgb(58, 63, 69),
    border_strong: Rgba::rgb(76, 83, 92),
    ink: Rgba::rgb(230, 233, 236),
    ink_soft: Rgba::rgb(185, 192, 200),
    muted: Rgba::rgb(138, 146, 156),
    dim: Rgba::rgb(102, 112, 123),

    hex_bg: Rgba::rgb(21, 23, 26),
    hex_header_bg: Rgba::rgb(44, 48, 53),
    hex_header_text: Rgba::rgb(134, 193, 242),
    hex_info_bar: Rgba::rgb(28, 31, 35),
    hex_row_cursor: Rgba::rgb(48, 46, 40),
    selection_bg: Rgba::rgb(36, 64, 96),
    selection_cursor: Rgba::rgb(55, 103, 150),
    selection_text: Rgba::rgb(255, 255, 255),
    accent: Rgba::rgb(95, 168, 232),
    accent_fg: Rgba::rgb(13, 24, 34),
    accent_soft: Rgba::rgb(134, 193, 242),
    tab_active_bg: Rgba::rgb(44, 48, 53),
    tab_active_fg: Rgba::rgb(230, 233, 236),

    green: Rgba::rgb(63, 185, 80),
    green_hover: Rgba::rgb(85, 200, 100),
    green_pressed: Rgba::rgb(50, 160, 65),
    green_disabled_bg: Rgba::rgb(38, 58, 45),
    green_disabled_fg: Rgba::rgb(120, 150, 128),
    green_text: Rgba::rgb(100, 210, 115),

    red: Rgba::rgb(240, 106, 92),
    red_hover: Rgba::rgb(255, 125, 110),
    red_pressed: Rgba::rgb(205, 85, 74),
    red_text: Rgba::rgb(255, 130, 118),
    red_disabled_fg: Rgba::rgb(142, 104, 100),
    erase_bg: Rgba::rgb(44, 48, 53),
    erase_hover: Rgba::rgb(60, 42, 40),
    erase_border: Rgba::rgb(110, 74, 68),
    stop_bg: Rgba::rgb(190, 63, 52),
    stop_hover: Rgba::rgb(215, 78, 66),
    stop_border: Rgba::rgb(240, 106, 92),
    stop_fg: Rgba::rgb(255, 238, 234),

    amber: Rgba::rgb(217, 168, 78),
    amber_text: Rgba::rgb(230, 185, 100),
    amber_soft_bg: Rgba::rgb(48, 43, 33),
    amber_border: Rgba::rgb(120, 95, 48),

    diff_write_text: Rgba::rgb(120, 210, 140),
    diff_write_bg: Rgba::rgb(26, 53, 36),
    diff_read_text: Rgba::rgb(230, 185, 100),
    diff_read_bg: Rgba::rgb(55, 45, 32),

    progress_track: Rgba::rgb(44, 48, 53),
    progress_fill: Rgba::rgb(80, 150, 215),
    progress_fill_done: Rgba::rgb(63, 185, 80),
    scrollbar: Rgba::rgb(86, 94, 104),
    mock_badge_bg: Rgba::rgb(48, 43, 33),
    mock_badge_fg: Rgba::rgb(230, 185, 100),
    status_dot_off: Rgba::rgb(102, 112, 123),
};

pub const LIGHT: Palette = Palette {
    bg: Rgba::rgb(241, 242, 244),
    panel: Rgba::rgb(255, 255, 255),
    panel_alt: Rgba::rgb(232, 234, 238),
    input_bg: Rgba::rgb(255, 255, 255),
    border: Rgba::rgb(207, 211, 217),
    border_strong: Rgba::rgb(174, 181, 191),
    ink: Rgba::rgb(27, 29, 32),
    ink_soft: Rgba::rgb(68, 75, 84),
    muted: Rgba::rgb(104, 113, 124),
    dim: Rgba::rgb(139, 147, 157),

    hex_bg: Rgba::rgb(255, 255, 255),
    hex_header_bg: Rgba::rgb(232, 234, 238),
    hex_header_text: Rgba::rgb(31, 111, 178),
    hex_info_bar: Rgba::rgb(246, 247, 249),
    hex_row_cursor: Rgba::rgb(244, 241, 232),
    selection_bg: Rgba::rgb(207, 226, 245),
    selection_cursor: Rgba::rgb(175, 209, 238),
    selection_text: Rgba::rgb(21, 26, 32),
    accent: Rgba::rgb(31, 111, 178),
    accent_fg: Rgba::rgb(255, 255, 255),
    accent_soft: Rgba::rgb(75, 138, 190),
    tab_active_bg: Rgba::rgb(232, 234, 238),
    tab_active_fg: Rgba::rgb(27, 29, 32),

    green: Rgba::rgb(30, 123, 60),
    green_hover: Rgba::rgb(36, 145, 73),
    green_pressed: Rgba::rgb(24, 104, 51),
    green_disabled_bg: Rgba::rgb(205, 225, 210),
    green_disabled_fg: Rgba::rgb(95, 130, 106),
    green_text: Rgba::rgb(30, 123, 60),

    red: Rgba::rgb(179, 38, 30),
    red_hover: Rgba::rgb(205, 52, 43),
    red_pressed: Rgba::rgb(150, 31, 24),
    red_text: Rgba::rgb(170, 36, 28),
    red_disabled_fg: Rgba::rgb(150, 110, 106),
    erase_bg: Rgba::rgb(232, 234, 238),
    erase_hover: Rgba::rgb(240, 222, 220),
    erase_border: Rgba::rgb(190, 130, 124),
    stop_bg: Rgba::rgb(179, 38, 30),
    stop_hover: Rgba::rgb(205, 52, 43),
    stop_border: Rgba::rgb(150, 31, 24),
    stop_fg: Rgba::rgb(255, 255, 255),

    amber: Rgba::rgb(138, 90, 0),
    amber_text: Rgba::rgb(138, 90, 0),
    amber_soft_bg: Rgba::rgb(252, 245, 229),
    amber_border: Rgba::rgb(203, 172, 111),

    diff_write_text: Rgba::rgb(30, 123, 60),
    diff_write_bg: Rgba::rgb(219, 241, 225),
    diff_read_text: Rgba::rgb(138, 90, 0),
    diff_read_bg: Rgba::rgb(251, 238, 209),

    progress_track: Rgba::rgb(220, 224, 229),
    progress_fill: Rgba::rgb(31, 111, 178),
    progress_fill_done: Rgba::rgb(30, 123, 60),
    scrollbar: Rgba::rgb(170, 178, 188),
    mock_badge_bg: Rgba::rgb(252, 245, 229),
    mock_badge_fg: Rgba::rgb(138, 90, 0),
    status_dot_off: Rgba::rgb(139, 147, 157),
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

    fn luminance(c: Rgba) -> f64 {
        let channel = |v: u8| {
            let s = f64::from(v) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b)
    }

    fn contrast(a: Rgba, b: Rgba) -> f64 {
        let (l1, l2) = (luminance(a), luminance(b));
        (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
    }

    #[test]
    fn both_palettes_share_semantic_roles_and_contrast() {
        for theme in [Theme::Dark, Theme::Light] {
            let p = palette(theme);
            assert_ne!(p.green, p.red);
            assert_ne!(p.red, p.amber);
            assert_ne!(p.selection_bg, p.hex_bg);
            assert_ne!(p.ink, p.ink_soft);
            // Body text and primary/accent controls remain legible.
            assert!(contrast(p.ink, p.panel) >= 4.5, "{theme:?} ink/panel");
            assert!(contrast(p.ink_soft, p.panel) >= 3.5, "{theme:?} soft/panel");
            assert!(
                contrast(p.accent_fg, p.accent) >= 4.5,
                "{theme:?} accent_fg/accent"
            );
            assert!(
                contrast(p.selection_text, p.selection_bg) >= 4.5,
                "{theme:?} selection"
            );
            assert!(contrast(p.red_text, p.panel) >= 3.0, "{theme:?} red/panel");
            assert!(
                contrast(p.green_text, p.panel) >= 3.0,
                "{theme:?} green/panel"
            );
        }
        // The two surfaces stay on opposite sides of the luminance scale.
        assert!(luminance(DARK.panel) < luminance(LIGHT.panel));
    }
}
