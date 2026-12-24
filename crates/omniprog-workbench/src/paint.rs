// SPDX-License-Identifier: GPL-3.0-or-later
//! Canvas painting for every non-native part of the workbench.
//!
//! Native Winio widgets (combos, edits, buttons, checkboxes, list) are laid
//! out by `app.rs` on top of this canvas. Everything else — panels, toolbar,
//! range pills, the virtualized HEX grid, log/results panes and the footer —
//! is drawn here with measured text so nothing clips at the reference sizes.

use winio::prelude::*;

use crate::hex::{HexMetrics, HexSide, HexWorkspace, Selection};
use crate::i18n::{Key, Lang, Severity, fmt_addr, fmt_bytes, tr};
use crate::layout::{
    ADVANCED_ITEMS, HexLayout, Layout, MORE_ITEMS, OverlayLayout, RectExt, TabTarget,
};
use crate::model::{
    Action, OpKind, Overlay, RangeMode, RegionTab, SecurityRegView, Tool, WorkbenchState,
};
use crate::theme::{Palette, Rgba, Theme, mono_font_family, palette, ui_font_family};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HoverTarget {
    #[default]
    None,
    Tool(Tool),
    Tab(RegionTab),
    RangeMode,
    RangeFill,
    RangeJump,
    RangeToggle,
    RangeCopyReadToWrite,
    JumpResults,
    LogLatest,
    ResultsLatest,
    FooterCancel,
    NoticeClose,
    Hex(HexSide, usize),
    SecurityTab(usize),
    OverlayMore(Action),
    OverlayPrimary,
    OverlayCancel,
    OverlayClose,
    FillMode,
}

#[derive(Clone, Copy, Debug)]
pub struct PaintState {
    pub theme: Theme,
    pub hover: HoverTarget,
    pub pressed_tool: Option<Tool>,
}

impl Default for PaintState {
    fn default() -> Self {
        Self {
            theme: Theme::Dark,
            hover: HoverTarget::None,
            pressed_tool: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn to_color(c: Rgba) -> Color {
    Color::new(c.r, c.g, c.b, c.a)
}

fn brush(c: Rgba) -> SolidColorBrush {
    SolidColorBrush::new(to_color(c))
}

fn pen(c: Rgba, width: f64) -> BrushPen<SolidColorBrush> {
    BrushPen::new(SolidColorBrush::new(to_color(c)), width)
}

fn blend(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let f = |x: u8, y: u8| -> u8 {
        ((x as f32) * (1.0 - t) + (y as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgba::rgb(f(a.r, b.r), f(a.g, b.g), f(a.b, b.b))
}

fn darken(c: Rgba, t: f32) -> Rgba {
    blend(c, Rgba::rgb(0, 0, 0), t)
}

fn lighten(c: Rgba, t: f32) -> Rgba {
    blend(c, Rgba::rgb(255, 255, 255), t)
}

fn ui(size: f64, bold: bool) -> Font {
    Font::builder()
        .family(ui_font_family())
        .size(size)
        .bold(bold)
        .build()
}

fn mono(size: f64, bold: bool) -> Font {
    Font::builder()
        .family(mono_font_family())
        .size(size)
        .bold(bold)
        .build()
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect::new(Point::new(x, y), Size::new(w.max(0.0), h.max(0.0)))
}

fn shrink(r: Rect, dx: f64, dy: f64) -> Rect {
    rect(
        r.x() + dx,
        r.y() + dy,
        r.width() - 2.0 * dx,
        r.height() - 2.0 * dy,
    )
}

fn measure_w(ctx: &DrawingContext, font: &Font, text: &str) -> f64 {
    ctx.measure_str(font.clone(), text)
        .map(|s| s.width)
        .unwrap_or(0.0)
}

fn measure_size(ctx: &DrawingContext, font: &Font, text: &str) -> Size {
    ctx.measure_str(font.clone(), text)
        .unwrap_or(Size::new(0.0, 0.0))
}

fn put(
    ctx: &mut DrawingContext,
    text: &str,
    x: f64,
    y: f64,
    font: Font,
    color: Rgba,
) -> winio::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    ctx.draw_str(
        brush(color),
        font,
        RelativePoint::zero(),
        Point::new(x, y),
        text,
    )
}

/// Draw text inside `r` with relative alignment (0.0 = start, 0.5 = center,
/// 1.0 = end). Text is drawn as-is; use `fit_text` first when clipping is a
/// risk.
fn put_in(
    ctx: &mut DrawingContext,
    text: &str,
    r: Rect,
    font: Font,
    color: Rgba,
    ax: f64,
    ay: f64,
) -> winio::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let sz = measure_size(ctx, &font, text);
    let x = r.x() + (r.width() - sz.width) * ax;
    let y = r.y() + (r.height() - sz.height) * ay;
    put(ctx, text, x, y, font, color)
}

/// Shrink the font from `base` down to `min` until `text` fits `max_w`; if it
/// still does not fit at `min`, truncate with an ellipsis. This is the main
/// guarantee that labels never clip, including in the English catalog.
fn fit_text(
    ctx: &DrawingContext,
    family: &str,
    bold: bool,
    base: f64,
    min: f64,
    text: &str,
    max_w: f64,
) -> (Font, String) {
    let max_w = max_w.max(4.0);
    let mut size = base;
    while size > min {
        let font = Font::builder().family(family).size(size).bold(bold).build();
        if measure_w(ctx, &font, text) <= max_w {
            return (font, text.to_string());
        }
        size = (size - 0.4).max(min);
        if (size - min).abs() < 0.001 {
            break;
        }
    }
    let font = Font::builder().family(family).size(min).bold(bold).build();
    if measure_w(ctx, &font, text) <= max_w {
        return (font, text.to_string());
    }
    let mut chars: Vec<char> = text.chars().collect();
    while chars.len() > 1 {
        chars.pop();
        let mut s: String = chars.iter().collect();
        s.push('…');
        if measure_w(ctx, &font, &s) <= max_w {
            return (font, s);
        }
    }
    (font, text.chars().take(1).collect())
}

/// Draw fitted text inside `r`, aligned by ax/ay, shrinking if needed.
#[allow(clippy::too_many_arguments)]
fn put_fit(
    ctx: &mut DrawingContext,
    text: &str,
    r: Rect,
    family: &str,
    bold: bool,
    base: f64,
    min: f64,
    color: Rgba,
    ax: f64,
    ay: f64,
) -> winio::Result<()> {
    if text.is_empty() || r.width() <= 2.0 {
        return Ok(());
    }
    let (font, fitted) = fit_text(ctx, family, bold, base, min, text, r.width());
    put_in(ctx, &fitted, r, font, color, ax, ay)
}

fn wrap_text(ctx: &DrawingContext, font: &Font, text: &str, max_w: f64) -> Vec<String> {
    let max_w = max_w.max(30.0);
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let candidate = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if measure_w(ctx, font, &candidate) <= max_w {
            cur = candidate;
            continue;
        }
        if !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
        }
        if measure_w(ctx, font, word) <= max_w {
            cur = word.to_string();
        } else {
            let mut chunk = String::new();
            for ch in word.chars() {
                let mut trial = chunk.clone();
                trial.push(ch);
                if !chunk.is_empty() && measure_w(ctx, font, &trial) > max_w {
                    lines.push(std::mem::take(&mut chunk));
                    chunk.push(ch);
                } else {
                    chunk = trial;
                }
            }
            cur = chunk;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

fn panel(ctx: &mut DrawingContext, r: Rect, p: &Palette) -> winio::Result<()> {
    ctx.fill_round_rect(brush(p.panel), r, Size::new(8.0, 8.0))?;
    ctx.draw_round_rect(pen(p.border, 1.0), shrink(r, 0.5, 0.5), Size::new(8.0, 8.0))
}

fn draw_button(
    ctx: &mut DrawingContext,
    r: Rect,
    label: &str,
    bg: Rgba,
    border: Rgba,
    fg: Rgba,
    font: Font,
) -> winio::Result<()> {
    let radius = 6.0;
    ctx.fill_round_rect(brush(bg), r, Size::new(radius, radius))?;
    ctx.draw_round_rect(
        pen(border, 1.0),
        shrink(r, 0.5, 0.5),
        Size::new(radius, radius),
    )?;
    put_in(ctx, label, r, font, fg, 0.5, 0.5)
}

fn draw_pill(
    ctx: &mut DrawingContext,
    r: Rect,
    text: &str,
    bg: Rgba,
    border: Rgba,
    fg: Rgba,
    font: Font,
) -> winio::Result<()> {
    let radius = r.height() / 2.0;
    ctx.fill_round_rect(brush(bg), r, Size::new(radius, radius))?;
    ctx.draw_round_rect(
        pen(border, 0.8),
        shrink(r, 0.4, 0.4),
        Size::new(radius, radius),
    )?;
    put_in(ctx, text, r, font, fg, 0.5, 0.5)
}

fn fill_poly(ctx: &mut DrawingContext, color: Rgba, pts: &[(f64, f64)]) -> winio::Result<()> {
    if pts.is_empty() {
        return Ok(());
    }
    let mut b = ctx.create_path_builder(Point::new(pts[0].0, pts[0].1))?;
    for &(x, y) in &pts[1..] {
        b.add_line(Point::new(x, y))?;
    }
    let path = b.build(true)?;
    ctx.fill_path(brush(color), &path)
}

fn stroke_poly(
    ctx: &mut DrawingContext,
    color: Rgba,
    width: f64,
    pts: &[(f64, f64)],
) -> winio::Result<()> {
    if pts.len() < 2 {
        return Ok(());
    }
    let mut b = ctx.create_path_builder(Point::new(pts[0].0, pts[0].1))?;
    for &(x, y) in &pts[1..] {
        b.add_line(Point::new(x, y))?;
    }
    let path = b.build(false)?;
    ctx.draw_path(pen(color, width), &path)
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub fn paint(
    ctx: &mut DrawingContext,
    size: Size,
    state: &WorkbenchState,
    layout: &Layout,
    metrics: &HexMetrics,
    ps: &PaintState,
) -> winio::Result<()> {
    let p = palette(ps.theme);
    // Canvas background.
    ctx.fill_rect(brush(p.bg), rect(0.0, 0.0, size.width, size.height))?;

    paint_connection(ctx, state, layout, p, ps)?;
    if let Some(notice) = layout.notice {
        paint_notice(ctx, state, layout, notice, p, ps)?;
    }
    paint_toolbar(ctx, state, layout, p, ps)?;
    if let Some(auto) = &layout.auto_panel {
        paint_auto_panel(ctx, state, auto, p)?;
    }
    paint_left(ctx, state, layout, p)?;
    paint_range_bar(ctx, state, layout, p, ps)?;
    paint_tab_strip(ctx, state, layout, p, ps)?;
    paint_hex(ctx, state, layout, metrics, p, ps)?;
    paint_log(ctx, state, layout, p, ps)?;
    paint_results(ctx, state, layout, p, ps)?;
    paint_footer(ctx, state, layout, p, ps)?;
    if state.source_details_open && state.source_details_available() && !layout.overlay_open() {
        paint_source_popup(ctx, state, layout, p)?;
    }
    if layout.overlay_open() {
        paint_overlay(ctx, size, state, layout, p, ps)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Connection band
// ---------------------------------------------------------------------------

fn paint_connection(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    layout: &Layout,
    p: &Palette,
    ps: &PaintState,
) -> winio::Result<()> {
    let c = &layout.connection;
    panel(ctx, c.rect, p)?;

    // Painted labels next to the native channel/speed combos (XTW-5 only).
    let lang = state.lang;
    if c.channel_label.width() > 0.0 {
        put_fit(
            ctx,
            tr(lang, Key::Channel),
            c.channel_label,
            ui_font_family(),
            false,
            11.8,
            9.5,
            p.muted,
            0.0,
            0.5,
        )?;
        put_fit(
            ctx,
            tr(lang, Key::Speed),
            c.speed_label,
            ui_font_family(),
            false,
            11.8,
            9.5,
            p.muted,
            0.0,
            0.5,
        )?;
        put_fit(
            ctx,
            tr(lang, Key::Vcc),
            c.vcc_label,
            ui_font_family(),
            false,
            11.8,
            9.5,
            p.muted,
            0.0,
            0.5,
        )?;
    }

    // Painted status: dot + text left-aligned in the two-row band.
    let status_rect = c.status;
    let dot_color = if state.uncertain {
        p.red
    } else if state.op.busy() {
        if state.op.stopping { p.red } else { p.accent }
    } else if state.connecting {
        p.accent
    } else if !state.connected {
        p.status_dot_off
    } else if state.notice().is_some() {
        p.amber
    } else {
        p.green
    };
    let _ = ps;
    let status_text = state.status_text(lang);
    let right_aligned = false;
    let dot_space = 14.0;
    let max_text_w = (status_rect.width() - dot_space - 4.0).max(20.0);
    let (font, fitted) = fit_text(
        ctx,
        ui_font_family(),
        false,
        11.8,
        10.0,
        &status_text,
        max_text_w,
    );
    let sz = measure_size(ctx, &font, &fitted);
    let (dot_x, text_x) = if right_aligned {
        let tx = status_rect.x() + status_rect.width() - sz.width;
        (tx - dot_space, tx)
    } else {
        (status_rect.x() + 2.0, status_rect.x() + 2.0 + dot_space)
    };
    let cy = status_rect.y() + status_rect.height() / 2.0;
    let dot = rect(dot_x, cy - 4.0, 8.0, 8.0);
    ctx.fill_ellipse(brush(dot_color), dot)?;
    let ty = status_rect.y() + (status_rect.height() - sz.height) / 2.0;
    let fg = if state.uncertain {
        p.red_text
    } else {
        p.ink_soft
    };
    put(ctx, &fitted, text_x, ty, font, fg)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Auto panel
// ---------------------------------------------------------------------------

fn paint_auto_panel(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    auto: &crate::layout::AutoPanelLayout,
    p: &Palette,
) -> winio::Result<()> {
    let lang = state.lang;
    panel(ctx, auto.rect, p)?;
    put_fit(
        ctx,
        tr(lang, Key::AutoPanelTitle),
        auto.title,
        ui_font_family(),
        true,
        11.8,
        9.4,
        p.ink_soft,
        0.0,
        0.5,
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Notice strip
// ---------------------------------------------------------------------------

fn paint_notice(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    layout: &Layout,
    r: Rect,
    p: &Palette,
    ps: &PaintState,
) -> winio::Result<()> {
    let Some(notice) = state.visible_notice() else {
        return Ok(());
    };
    let notice_text = state.notice_text(state.lang).unwrap_or_default();
    let error = notice.is_error();
    let (bg, border, fg) = if error {
        (p.erase_bg, p.red, p.red_text)
    } else {
        (p.amber_soft_bg, p.amber_border, p.amber_text)
    };
    ctx.fill_round_rect(brush(bg), r, Size::new(6.0, 6.0))?;
    ctx.draw_round_rect(pen(border, 1.0), shrink(r, 0.5, 0.5), Size::new(6.0, 6.0))?;

    // Banner icon: filled circle with "!".
    let icon = rect(r.x() + 10.0, r.y() + (r.height() - 16.0) / 2.0, 16.0, 16.0);
    ctx.fill_ellipse(brush(border), icon)?;
    let mark_font = ui(11.0, true);
    put_in(ctx, "!", icon, mark_font, p.bg, 0.5, 0.5)?;

    let close = layout.notice_close_rect();
    let text_rect = rect(
        r.x() + 34.0,
        r.y(),
        (close.x() - 8.0 - r.x() - 34.0).max(40.0),
        r.height(),
    );
    put_fit(
        ctx,
        &notice_text,
        text_rect,
        ui_font_family(),
        false,
        12.2,
        10.0,
        fg,
        0.0,
        0.5,
    )?;
    if ps.hover == HoverTarget::NoticeClose {
        ctx.fill_round_rect(brush(border), close, Size::new(5.0, 5.0))?;
    }
    let (xfont, xfit) = fit_text(
        ctx,
        ui_font_family(),
        true,
        11.0,
        9.0,
        "×",
        close.width() - 6.0,
    );
    put_in(
        ctx,
        &xfit,
        close,
        xfont,
        if ps.hover == HoverTarget::NoticeClose {
            p.bg
        } else {
            fg
        },
        0.5,
        0.5,
    )
}

// ---------------------------------------------------------------------------
// Toolbar
// ---------------------------------------------------------------------------

fn tool_colors(
    tool: Tool,
    enabled: bool,
    hovered: bool,
    pressed: bool,
    stopping: bool,
    p: &Palette,
) -> (Rgba, Rgba, Rgba) {
    let white = Rgba::rgb(255, 255, 255);
    match tool {
        Tool::Auto => {
            if !enabled {
                (
                    p.green_disabled_bg,
                    p.green_disabled_bg,
                    p.green_disabled_fg,
                )
            } else if pressed {
                (p.green_pressed, p.green_pressed, white)
            } else if hovered {
                (p.green_hover, p.green_hover, white)
            } else {
                (p.green, p.green, white)
            }
        }
        Tool::Erase => {
            if !enabled {
                (
                    blend(p.panel, p.erase_bg, 0.55),
                    blend(p.border, p.erase_border, 0.45),
                    p.red_disabled_fg,
                )
            } else if pressed {
                (darken(p.erase_hover, 0.18), p.erase_border, p.red_text)
            } else if hovered {
                (p.erase_hover, p.erase_border, p.red_text)
            } else {
                (p.erase_bg, p.erase_border, p.red_text)
            }
        }
        Tool::Stop => {
            if stopping {
                (p.stop_bg, p.stop_border, blend(p.stop_fg, p.stop_bg, 0.3))
            } else if pressed {
                (darken(p.stop_hover, 0.18), p.stop_border, p.stop_fg)
            } else if hovered {
                (p.stop_hover, p.stop_border, p.stop_fg)
            } else {
                (p.stop_bg, p.stop_border, p.stop_fg)
            }
        }
        _ => {
            if !enabled {
                (blend(p.panel, p.panel_alt, 0.35), p.border, p.dim)
            } else if pressed {
                (p.hex_header_bg, p.border_strong, p.ink)
            } else if hovered {
                (p.border_strong, p.border_strong, p.ink)
            } else {
                (p.panel_alt, p.border_strong, p.ink)
            }
        }
    }
}

fn paint_toolbar(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    layout: &Layout,
    p: &Palette,
    ps: &PaintState,
) -> winio::Result<()> {
    let lang = state.lang;
    panel(ctx, layout.toolbar, p)?;
    for sep in &layout.toolbar_separators {
        ctx.fill_rect(brush(p.border), *sep)?;
    }
    for (tool, r) in &layout.toolbar_buttons {
        let enabled = state.tool_enabled(*tool);
        let hovered = ps.hover == HoverTarget::Tool(*tool);
        let pressed = ps.pressed_tool == Some(*tool);
        let stopping = state.op.stopping;
        let (bg, border, fg) = tool_colors(*tool, enabled, hovered, pressed, stopping, p);
        let label = match tool {
            Tool::Stop if stopping => tr(lang, Key::ToolStopping),
            t => tr(lang, t.label_key()),
        };
        let radius = 6.0;
        ctx.fill_round_rect(brush(bg), *r, Size::new(radius, radius))?;
        ctx.draw_round_rect(
            pen(border, 1.0),
            shrink(*r, 0.5, 0.5),
            Size::new(radius, radius),
        )?;

        // Icon on the left (14 px), label after a 5 px gap, 6-7 px padding.
        let icon_cx = r.x() + 6.0 + 7.0;
        let icon_cy = r.y() + r.height() / 2.0;
        let icon_color = fg;
        draw_tool_icon(ctx, *tool, icon_cx, icon_cy, icon_color)?;

        let label_rect = rect(
            r.x() + 6.0 + 14.0 + 5.0,
            r.y(),
            r.width() - 25.0,
            r.height(),
        );
        let (font, fitted) = fit_text(
            ctx,
            ui_font_family(),
            true,
            12.2,
            9.8,
            label,
            label_rect.width(),
        );
        let sz = measure_size(ctx, &font, &fitted);
        let tx = label_rect.x();
        let ty = label_rect.y() + (label_rect.height() - sz.height) / 2.0;
        put(ctx, &fitted, tx, ty, font, fg)?;
    }
    Ok(())
}

fn draw_tool_icon(
    ctx: &mut DrawingContext,
    tool: Tool,
    cx: f64,
    cy: f64,
    c: Rgba,
) -> winio::Result<()> {
    let w = 1.5;
    match tool {
        Tool::Open => {
            // Folder silhouette.
            fill_poly(
                ctx,
                c,
                &[
                    (cx - 6.5, cy - 4.5),
                    (cx - 1.8, cy - 4.5),
                    (cx - 0.2, cy - 2.8),
                    (cx + 6.5, cy - 2.8),
                    (cx + 6.5, cy + 5.0),
                    (cx - 6.5, cy + 5.0),
                ],
            )?;
        }
        Tool::Save => {
            // Down arrow into a tray.
            ctx.draw_line(
                pen(c, w),
                Point::new(cx, cy - 6.0),
                Point::new(cx, cy + 1.5),
            )?;
            stroke_poly(
                ctx,
                c,
                w,
                &[(cx - 3.0, cy - 1.5), (cx, cy + 1.5), (cx + 3.0, cy - 1.5)],
            )?;
            stroke_poly(
                ctx,
                c,
                w,
                &[
                    (cx - 5.5, cy + 3.0),
                    (cx - 5.5, cy + 5.5),
                    (cx + 5.5, cy + 5.5),
                    (cx + 5.5, cy + 3.0),
                ],
            )?;
        }
        Tool::Auto => {
            // Lightning bolt.
            fill_poly(
                ctx,
                c,
                &[
                    (cx + 1.5, cy - 7.0),
                    (cx - 4.0, cy + 1.0),
                    (cx - 0.8, cy + 1.0),
                    (cx - 1.8, cy + 7.0),
                    (cx + 4.0, cy - 1.2),
                    (cx + 0.8, cy - 1.2),
                ],
            )?;
        }
        Tool::Read => {
            // Magnifier.
            ctx.draw_ellipse(pen(c, w), rect(cx - 5.5, cy - 5.5, 9.0, 9.0))?;
            ctx.draw_line(
                pen(c, w),
                Point::new(cx + 2.2, cy + 2.2),
                Point::new(cx + 6.0, cy + 6.0),
            )?;
        }
        Tool::Blank => {
            // Empty outline box with a diagonal slash (no data).
            ctx.draw_round_rect(
                pen(c, w),
                rect(cx - 5.5, cy - 5.5, 11.0, 11.0),
                Size::new(2.0, 2.0),
            )?;
            ctx.draw_line(
                pen(c, w),
                Point::new(cx - 3.4, cy + 3.4),
                Point::new(cx + 3.4, cy - 3.4),
            )?;
        }
        Tool::Verify => {
            // Check in circle.
            ctx.draw_ellipse(pen(c, w), rect(cx - 6.0, cy - 6.0, 12.0, 12.0))?;
            stroke_poly(
                ctx,
                c,
                1.8,
                &[
                    (cx - 3.2, cy + 0.2),
                    (cx - 0.8, cy + 2.6),
                    (cx + 3.6, cy - 2.4),
                ],
            )?;
        }
        Tool::Program => {
            // Up arrow out of a tray.
            ctx.draw_line(
                pen(c, w),
                Point::new(cx, cy + 6.0),
                Point::new(cx, cy - 1.5),
            )?;
            stroke_poly(
                ctx,
                c,
                w,
                &[(cx - 3.0, cy + 1.5), (cx, cy - 1.5), (cx + 3.0, cy + 1.5)],
            )?;
            stroke_poly(
                ctx,
                c,
                w,
                &[
                    (cx - 5.5, cy - 3.0),
                    (cx - 5.5, cy - 5.5),
                    (cx + 5.5, cy - 5.5),
                    (cx + 5.5, cy - 3.0),
                ],
            )?;
        }
        Tool::Erase => {
            // Trash can.
            ctx.draw_line(
                pen(c, w),
                Point::new(cx - 5.5, cy - 4.0),
                Point::new(cx + 5.5, cy - 4.0),
            )?;
            stroke_poly(
                ctx,
                c,
                w,
                &[
                    (cx - 2.0, cy - 4.0),
                    (cx - 2.0, cy - 6.0),
                    (cx + 2.0, cy - 6.0),
                    (cx + 2.0, cy - 4.0),
                ],
            )?;
            stroke_poly(
                ctx,
                c,
                w,
                &[
                    (cx - 4.2, cy - 4.0),
                    (cx - 3.2, cy + 6.0),
                    (cx + 3.2, cy + 6.0),
                    (cx + 4.2, cy - 4.0),
                ],
            )?;
            ctx.draw_line(
                pen(c, 1.2),
                Point::new(cx - 1.4, cy - 1.5),
                Point::new(cx - 1.1, cy + 3.5),
            )?;
            ctx.draw_line(
                pen(c, 1.2),
                Point::new(cx + 1.4, cy - 1.5),
                Point::new(cx + 1.1, cy + 3.5),
            )?;
        }
        Tool::Stop => {
            ctx.fill_round_rect(
                brush(c),
                rect(cx - 4.8, cy - 4.8, 9.6, 9.6),
                Size::new(1.6, 1.6),
            )?;
        }
        Tool::Sfdp => {
            // Parameter table / document.
            ctx.draw_round_rect(
                pen(c, w),
                rect(cx - 4.8, cy - 6.2, 9.6, 12.4),
                Size::new(1.5, 1.5),
            )?;
            ctx.draw_line(
                pen(c, 1.3),
                Point::new(cx - 2.6, cy - 2.6),
                Point::new(cx + 2.6, cy - 2.6),
            )?;
            ctx.draw_line(
                pen(c, 1.3),
                Point::new(cx - 2.6, cy),
                Point::new(cx + 2.6, cy),
            )?;
            ctx.draw_line(
                pen(c, 1.3),
                Point::new(cx - 2.6, cy + 2.6),
                Point::new(cx + 0.6, cy + 2.6),
            )?;
        }
        Tool::BadBlock => {
            // Grid of blocks with one bad cell crossed.
            for (dx, dy) in [(-5.2, -5.2), (0.8, -5.2), (-5.2, 0.8), (0.8, 0.8)] {
                ctx.draw_rect(pen(c, 1.2), rect(cx + dx, cy + dy, 4.4, 4.4))?;
            }
            ctx.draw_line(
                pen(c, 1.6),
                Point::new(cx + 1.6, cy + 1.6),
                Point::new(cx + 4.4, cy + 4.4),
            )?;
            ctx.draw_line(
                pen(c, 1.6),
                Point::new(cx + 4.4, cy + 1.6),
                Point::new(cx + 1.6, cy + 4.4),
            )?;
        }
        Tool::More => {
            for dx in [-4.4, 0.0, 4.4] {
                ctx.fill_ellipse(brush(c), rect(cx + dx - 1.5, cy - 1.5, 3.0, 3.0))?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Left column
// ---------------------------------------------------------------------------

fn paint_left(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    layout: &Layout,
    p: &Palette,
) -> winio::Result<()> {
    let lang = state.lang;
    let l = &layout.left;

    // ---- chip model panel ------------------------------------------------
    panel(ctx, l.chip_panel, p)?;
    let cp = l.chip_panel;
    put_in(
        ctx,
        tr(lang, Key::ChipModel),
        rect(cp.x() + 10.0, cp.y() + 5.0, cp.width() - 20.0, 18.0),
        ui(13.0, true),
        p.ink,
        0.0,
        0.5,
    )?;
    let header_text = if state.chips_loaded {
        let tpl = tr(lang, Key::ChipCount);
        let mut parts = tpl.split("{}");
        format!(
            "{}{}{}{}{}",
            parts.next().unwrap_or(""),
            state.chips.len(),
            parts.next().unwrap_or(""),
            state.chips_total,
            parts.next().unwrap_or("")
        )
    } else {
        tr(lang, Key::Candidates).to_string()
    };
    put_fit(
        ctx,
        &header_text,
        l.candidates_header,
        ui_font_family(),
        true,
        11.0,
        8.6,
        p.muted,
        0.0,
        0.5,
    )?;
    if state.candidates.is_empty() {
        // Painted hint in the list area; the empty native list sits above it
        // but has a transparent viewport, so draw inside its rect.
        let lr = l.candidates_list;
        put_fit(
            ctx,
            tr(lang, Key::ResultsEmpty),
            shrink(lr, 8.0, 4.0),
            ui_font_family(),
            false,
            11.0,
            9.5,
            p.muted,
            0.5,
            0.25,
        )?;
    }

    // ---- detection summary ----------------------------------------------
    if let Some(dr) = l.detection_summary
        && let Some(det) = &state.detection
    {
        ctx.fill_round_rect(brush(p.panel_alt), dr, Size::new(5.0, 5.0))?;
        ctx.draw_round_rect(
            pen(p.border_strong, 1.0),
            shrink(dr, 0.5, 0.5),
            Size::new(5.0, 5.0),
        )?;
        let dot = match det.outcome {
            crate::i18n::DetectionOutcomeKind::Unique => p.green,
            crate::i18n::DetectionOutcomeKind::Multiple => p.amber,
            _ => p.red,
        };
        ctx.fill_ellipse(brush(dot), rect(dr.x() + 8.0, dr.y() + 11.0, 8.0, 8.0))?;
        put_fit(
            ctx,
            &det.summary_text(lang),
            rect(dr.x() + 22.0, dr.y(), dr.width() - 30.0, dr.height()),
            ui_font_family(),
            false,
            11.0,
            9.2,
            p.ink_soft,
            0.0,
            0.5,
        )?;
    }

    // ---- chip info panel -------------------------------------------------
    paint_info_panel(ctx, state, l, p)?;

    // ---- options panel ---------------------------------------------------
    panel(ctx, l.options_panel, p)?;
    let op = l.options_panel;
    let (title_pad, title_y, title_h, title_size) = if l.compact {
        (8.0, op.y() + 4.0, 14.0, 11.0)
    } else {
        (10.0, op.y() + 6.0, 18.0, 13.0)
    };
    let title_right = (l.benchmark.x() - 6.0).max(op.x() + title_pad + 40.0);
    put_fit(
        ctx,
        tr(lang, Key::Options),
        rect(
            op.x() + title_pad,
            title_y,
            (title_right - (op.x() + title_pad)).max(20.0),
            title_h,
        ),
        ui_font_family(),
        true,
        title_size,
        9.0,
        p.ink,
        0.0,
        0.5,
    )?;
    if !l.compact {
        let hints = [
            (l.opt_verify, Key::OptVerifyHint),
            (l.opt_diff, Key::OptDiffHint),
            (l.opt_skip, Key::OptSkipHint),
        ];
        for (cb, key) in hints {
            let hr = rect(
                op.x() + 10.0,
                cb.y() + cb.height() + 1.0,
                op.width() - 20.0,
                15.0,
            );
            put_fit(
                ctx,
                tr(lang, key),
                hr,
                ui_font_family(),
                false,
                10.8,
                9.2,
                p.muted,
                0.0,
                0.5,
            )?;
        }
    }
    Ok(())
}

fn paint_info_panel(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    left: &crate::layout::LeftLayout,
    p: &Palette,
) -> winio::Result<()> {
    let lang = state.lang;
    let compact = left.compact;
    let r = left.info_panel;
    panel(ctx, r, p)?;
    let pad = 10.0;
    let inner_x = r.x() + pad;
    let inner_w = r.width() - 2.0 * pad;
    let title_y = if compact { r.y() + 2.0 } else { r.y() + 7.0 };
    let title_h = if compact { 14.0 } else { 18.0 };
    let right_limit = (left.chip_details.x() - 6.0).max(inner_x + 40.0);
    put_fit(
        ctx,
        tr(lang, Key::ChipInfo),
        rect(inner_x, title_y, (right_limit - inner_x).max(24.0), title_h),
        ui_font_family(),
        true,
        if compact { 11.0 } else { 13.0 },
        9.0,
        if compact { p.muted } else { p.ink },
        0.0,
        0.5,
    )?;

    // Source + mismatch pills, right-aligned on the title row.
    let pill_h = if compact { 14.0 } else { 16.0 };
    let pill_font = ui(if compact { 9.2 } else { 9.8 }, true);
    let pill_y = title_y + (title_h - pill_h) / 2.0;
    let mut right = right_limit;
    if state.chip_mismatch() {
        let text = tr(lang, Key::ChipMismatchBadge);
        let w = measure_w(ctx, &pill_font, text) + 12.0;
        let pr = rect(right - w, pill_y, w, pill_h);
        draw_pill(
            ctx,
            pr,
            text,
            p.amber_soft_bg,
            p.amber_border,
            p.amber_text,
            pill_font.clone(),
        )?;
        right = pr.x() - 4.0;
    }
    if let Some(src) = state.chip_source {
        let text = tr(lang, src.key());
        let w = measure_w(ctx, &pill_font, text) + 12.0;
        if right - w > inner_x + 50.0 {
            let pr = rect(right - w, pill_y, w, pill_h);
            draw_pill(
                ctx,
                pr,
                text,
                p.panel_alt,
                p.border,
                p.muted,
                pill_font.clone(),
            )?;
        }
    }

    match state.selected_chip_info() {
        Some(chip) => {
            let name = chip.display_name();
            let (name_y, name_h, name_size) = if compact {
                (r.y() + 20.0, 17.0, 13.0)
            } else {
                (r.y() + 29.0, 20.0, 14.5)
            };
            put_fit(
                ctx,
                &name,
                rect(inner_x, name_y, inner_w, name_h),
                ui_font_family(),
                true,
                name_size,
                10.5,
                p.ink,
                0.0,
                0.5,
            )?;
            let info_line = chip.info_line(lang);
            let (info_y, info_h, info_size) = if compact {
                (r.y() + 36.0, 13.0, 10.6)
            } else {
                (r.y() + 49.0, 16.0, 12.0)
            };
            put_fit(
                ctx,
                &info_line,
                rect(inner_x, info_y, inner_w, info_h),
                ui_font_family(),
                false,
                info_size,
                9.5,
                p.ink_soft,
                0.0,
                0.5,
            )?;
            let geom_line = chip.geometry_line(lang);
            let (geom_y, geom_h, geom_size) = if compact {
                (r.y() + 49.0, 12.0, 10.0)
            } else {
                (r.y() + 65.0, 15.0, 11.2)
            };
            put_fit(
                ctx,
                &geom_line,
                rect(inner_x, geom_y, inner_w, geom_h),
                ui_font_family(),
                false,
                geom_size,
                9.0,
                p.muted,
                0.0,
                0.5,
            )?;
        }
        None => {
            let (name_y, name_h) = if compact {
                (r.y() + 20.0, 17.0)
            } else {
                (r.y() + 31.0, 20.0)
            };
            put_fit(
                ctx,
                tr(lang, Key::NoChipSelected),
                rect(inner_x, name_y, inner_w, name_h),
                ui_font_family(),
                true,
                if compact { 13.0 } else { 14.0 },
                10.5,
                p.muted,
                0.0,
                0.5,
            )?;
            let hint_y = if compact { r.y() + 36.0 } else { r.y() + 53.0 };
            let hint_h = if compact { 20.0 } else { 22.0 };
            put_fit(
                ctx,
                tr(lang, Key::NoChipHint),
                rect(inner_x, hint_y, inner_w, hint_h),
                ui_font_family(),
                false,
                if compact { 10.6 } else { 11.2 },
                9.0,
                p.muted,
                0.0,
                0.5,
            )?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Range bar
// ---------------------------------------------------------------------------

fn paint_range_bar(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    layout: &Layout,
    p: &Palette,
    ps: &PaintState,
) -> winio::Result<()> {
    let lang = state.lang;
    let r = &layout.right.range;
    panel(ctx, r.rect, p)?;

    // Mode toggle (offset/length ⇄ start/end).
    let busy = state.op.busy();
    {
        let rr = r.mode;
        let hovered = ps.hover == HoverTarget::RangeMode && !busy;
        let (bg, border, fg) = neutral_button_colors(hovered, false, !busy, p);
        let key = match state.range_mode {
            crate::model::RangeMode::OffsetLength => Key::RangeModeOffset,
            crate::model::RangeMode::StartEnd => Key::RangeModeStartEnd,
        };
        let (font, fitted) = fit_text(
            ctx,
            ui_font_family(),
            false,
            11.8,
            9.8,
            tr(lang, key),
            rr.width() - 10.0,
        );
        draw_button(ctx, rr, &fitted, bg, border, fg, font)?;
    }

    // Optional labels for the range edits.
    if let Some(lr) = r.offset_label {
        let key = match state.range_mode {
            crate::model::RangeMode::OffsetLength => Key::OffsetLabel,
            crate::model::RangeMode::StartEnd => Key::StartLabel,
        };
        put_fit(
            ctx,
            tr(lang, key),
            lr,
            ui_font_family(),
            false,
            11.5,
            9.5,
            p.muted,
            0.0,
            0.5,
        )?;
    }
    if let Some(lr) = r.length_label {
        let key = match state.range_mode {
            crate::model::RangeMode::OffsetLength => Key::LengthLabel,
            crate::model::RangeMode::StartEnd => Key::EndLabel,
        };
        put_fit(
            ctx,
            tr(lang, key),
            lr,
            ui_font_family(),
            false,
            11.5,
            9.5,
            p.muted,
            0.0,
            0.5,
        )?;
    }

    // Invalid range feedback: thin red halo around the offending edit.
    if let Err(err) = state.legacy_checked_range() {
        use crate::i18n::{RangeTextError, RangeUiError};
        let bad = match err {
            RangeUiError::Parse(RangeTextError::ZeroLength)
            | RangeUiError::Parse(RangeTextError::EndBeforeStart)
            | RangeUiError::Parse(RangeTextError::OffsetLengthOverflow) => Some(r.length),
            RangeUiError::Parse(_) => Some(r.offset),
            RangeUiError::Limit(_) | RangeUiError::Reason(_) => Some(r.offset),
        };
        if let Some(target) = bad {
            let halo = rect(
                target.x() - 2.0,
                target.y() - 2.0,
                target.width() + 4.0,
                target.height() + 4.0,
            );
            ctx.draw_round_rect(pen(p.red, 1.5), halo, Size::new(5.0, 5.0))?;
        }
    }

    // Fill full chip / Jump (legacy parity: full range needs a chip; jump
    // needs a buffer and an idle workbench).
    let idle = !busy && !state.connecting;
    let fill_enabled = idle && state.selected_chip.is_some();
    let jump_enabled = idle && state.buffer.layout.is_some();
    for (btn, hover, key, enabled) in [
        (
            r.fill,
            ps.hover == HoverTarget::RangeFill,
            Key::FillAll,
            fill_enabled,
        ),
        (
            r.jump,
            ps.hover == HoverTarget::RangeJump,
            Key::Jump,
            jump_enabled,
        ),
    ] {
        let (bg, border, fg) = neutral_button_colors(hover && enabled, false, enabled, p);
        let (font, fitted) = fit_text(
            ctx,
            ui_font_family(),
            false,
            11.8,
            9.6,
            tr(lang, key),
            btn.width() - 8.0,
        );
        draw_button(ctx, btn, &fitted, bg, border, fg, font)?;
    }

    // Diff colour legend on wide layouts (green = write-only bytes, amber =
    // read-only bytes). Skipped when the range bar has no free space.
    if r.labels {
        let last_end = r
            .view_toggle
            .map(|v| v.x() + v.width())
            .unwrap_or_else(|| r.jump.x() + r.jump.width());
        let avail = (r.rect.x() + r.rect.width() - 12.0) - (last_end + 16.0);
        let legend_font = ui(11.0, false);
        let t1 = tr(lang, Key::LegendDiffWrite);
        let t2 = tr(lang, Key::LegendDiffRead);
        let w1 = 10.0 + 4.0 + measure_w(ctx, &legend_font, t1);
        let w2 = 10.0 + 4.0 + measure_w(ctx, &legend_font, t2);
        let total = w1 + 16.0 + w2;
        if avail >= total {
            let cy = r.mode.y() + r.mode.height() / 2.0;
            let mut lx = r.rect.x() + r.rect.width() - 12.0 - total;
            for (w, text, bg, fg) in [
                (w1, t1, p.diff_write_bg, p.diff_write_text),
                (w2, t2, p.diff_read_bg, p.diff_read_text),
            ] {
                let sw = rect(lx, cy - 5.0, 10.0, 10.0);
                ctx.fill_round_rect(brush(bg), sw, Size::new(2.5, 2.5))?;
                ctx.draw_round_rect(pen(fg, 1.0), shrink(sw, 0.5, 0.5), Size::new(2.5, 2.5))?;
                put_in(
                    ctx,
                    text,
                    rect(lx + 14.0, r.mode.y(), w - 14.0, r.mode.height()),
                    legend_font.clone(),
                    p.muted,
                    0.0,
                    0.5,
                )?;
                lx += w + 16.0;
            }
        }
    }

    // Single-view side toggle.
    if let Some(vr) = r.view_toggle {
        let enabled = state.view_toggle_enabled();
        let hovered = enabled && ps.hover == HoverTarget::RangeToggle;
        let (bg, border, fg) = if !enabled {
            neutral_button_colors(false, false, false, p)
        } else if hovered {
            (blend(p.panel_alt, p.accent, 0.22), p.accent, p.accent_soft)
        } else {
            (p.panel_alt, p.border_strong, p.accent_soft)
        };
        let key = match state.hex.active {
            HexSide::Write => Key::ViewWrite,
            HexSide::Read => Key::ViewRead,
        };
        let (font, fitted) = fit_text(
            ctx,
            ui_font_family(),
            false,
            11.6,
            9.6,
            tr(lang, key),
            vr.width() - 10.0,
        );
        draw_button(ctx, vr, &fitted, bg, border, fg, font)?;
    }
    Ok(())
}

fn neutral_button_colors(
    hovered: bool,
    pressed: bool,
    enabled: bool,
    p: &Palette,
) -> (Rgba, Rgba, Rgba) {
    if !enabled {
        return (blend(p.panel, p.panel_alt, 0.35), p.border, p.dim);
    }
    if pressed {
        (p.hex_header_bg, p.border_strong, p.ink)
    } else if hovered {
        (p.border_strong, p.border_strong, p.ink)
    } else {
        (p.panel_alt, p.border_strong, p.ink)
    }
}

// ---------------------------------------------------------------------------
// HEX tab strip
// ---------------------------------------------------------------------------

fn paint_tab_strip(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    layout: &Layout,
    p: &Palette,
    ps: &PaintState,
) -> winio::Result<()> {
    let lang = state.lang;
    let strip = &layout.right.tab_strip;
    panel(ctx, strip.rect, p)?;
    for (target, tr_rect) in &strip.tabs {
        let (active, allowed, hovered) = match target {
            TabTarget::Main => (
                state.tab == RegionTab::Main,
                true,
                ps.hover == HoverTarget::Tab(RegionTab::Main),
            ),
            TabTarget::Spare => (
                state.tab == RegionTab::Spare,
                state.spare_available(),
                ps.hover == HoverTarget::Tab(RegionTab::Spare),
            ),
            TabTarget::Security(index) => (
                state.tab == RegionTab::Security && state.security_index == *index,
                *index < state.security_register_count(),
                ps.hover == HoverTarget::SecurityTab(*index),
            ),
        };
        let hovered = hovered && allowed;
        let (bg, fg) = if active {
            (p.tab_active_bg, p.tab_active_fg)
        } else if hovered {
            (p.panel_alt, p.ink)
        } else if !allowed {
            (blend(p.panel, p.panel_alt, 0.35), p.dim)
        } else {
            (p.panel, p.muted)
        };
        if active || hovered {
            ctx.fill_round_rect(brush(bg), *tr_rect, Size::new(6.0, 6.0))?;
        }
        let label = match target {
            TabTarget::Main => tr(lang, Key::TabMain).to_string(),
            TabTarget::Spare => tr(lang, Key::TabSpare).to_string(),
            TabTarget::Security(index) => {
                let number = state
                    .security_regs
                    .get(*index)
                    .map(|reg| reg.number)
                    .unwrap_or((*index + 1) as u8);
                format!("{} {}", tr(lang, Key::SecurityTitle), number)
            }
        };
        let (font, fitted) = fit_text(
            ctx,
            ui_font_family(),
            active,
            11.8,
            9.2,
            &label,
            tr_rect.width() - 8.0,
        );
        put_in(ctx, &fitted, *tr_rect, font, fg, 0.5, 0.5)?;
    }

    if state.tab != RegionTab::Security {
        let cr = strip.copy_read_to_write;
        let enabled = !state.op.busy() && !state.connecting && state.buffer.layout.is_some();
        let hovered = ps.hover == HoverTarget::RangeCopyReadToWrite && enabled;
        let (bg, border, fg) = neutral_button_colors(hovered, false, enabled, p);
        let (font, fitted) = fit_text(
            ctx,
            ui_font_family(),
            false,
            11.4,
            9.2,
            tr(lang, Key::CopyReadToWriteShort),
            cr.width() - 8.0,
        );
        draw_button(ctx, cr, &fitted, bg, border, fg, font)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Source-details popup
// ---------------------------------------------------------------------------

fn paint_source_popup(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    layout: &Layout,
    p: &Palette,
) -> winio::Result<()> {
    let Some(chip) = state.selected_chip_info() else {
        return Ok(());
    };
    let lang = state.lang;
    let r = layout.source_popup_rect();
    let shadow = Rgba {
        r: 0,
        g: 0,
        b: 0,
        a: 120,
    };
    ctx.fill_round_rect(
        brush(shadow),
        rect(r.x() + 3.0, r.y() + 4.0, r.width(), r.height()),
        Size::new(8.0, 8.0),
    )?;
    ctx.fill_round_rect(brush(p.panel), r, Size::new(8.0, 8.0))?;
    ctx.draw_round_rect(pen(p.accent, 1.0), shrink(r, 0.5, 0.5), Size::new(8.0, 8.0))?;
    let header_h = 28.0;
    put_fit(
        ctx,
        tr(lang, Key::MiSourceDetails),
        rect(r.x() + 12.0, r.y(), r.width() - 24.0, header_h),
        ui_font_family(),
        true,
        12.0,
        9.5,
        p.accent_soft,
        0.0,
        0.5,
    )?;
    ctx.fill_rect(
        brush(p.border),
        rect(r.x() + 10.0, r.y() + header_h, r.width() - 20.0, 1.0),
    )?;
    let body = rect(
        r.x() + 12.0,
        r.y() + header_h + 6.0,
        r.width() - 24.0,
        r.height() - header_h - 12.0,
    );
    let font = ui(11.2, false);
    let line_h = 16.0;
    let mut y = body.y();
    let mut lines = Vec::new();
    for line in &chip.source_details {
        let localized = crate::messages::chip_metadata_text(lang, line);
        lines.extend(wrap_text(
            ctx,
            &font,
            &localized,
            (body.width() - 12.0).max(40.0),
        ));
    }
    let max_lines = ((body.height() / line_h).floor().max(1.0)) as usize;
    let max_scroll = lines.len().saturating_sub(max_lines);
    state.source_scroll_max.set(max_scroll);
    let scroll = state.source_scroll.min(max_scroll);
    for line in lines.iter().skip(scroll).take(max_lines) {
        put(ctx, line, body.x(), y, font.clone(), p.ink_soft)?;
        y += line_h;
    }
    paint_scrollbar(
        ctx,
        rect(body.right() - 8.0, body.y(), 6.0, body.height()),
        max_scroll - scroll,
        max_scroll,
        max_lines,
        lines.len(),
        p,
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// HEX panels
// ---------------------------------------------------------------------------

fn paint_hex(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    layout: &Layout,
    metrics: &HexMetrics,
    p: &Palette,
    ps: &PaintState,
) -> winio::Result<()> {
    let tab = state.tab;
    let ws = state.active_hex();
    let reg = if tab == RegionTab::Security {
        state.security_current()
    } else {
        None
    };
    match &layout.right.hex_layout {
        HexLayout::Dual { write, read } => {
            paint_hex_panel(
                ctx,
                state,
                *write,
                HexSide::Write,
                tab,
                ws,
                reg,
                *metrics,
                ws.active == HexSide::Write,
                true,
                p,
                ps,
            )?;
            paint_hex_panel(
                ctx,
                state,
                *read,
                HexSide::Read,
                tab,
                ws,
                reg,
                *metrics,
                ws.active == HexSide::Read,
                true,
                p,
                ps,
            )?;
        }
        HexLayout::Single { rect: r } => {
            let side = ws.active;
            paint_hex_panel(
                ctx, state, *r, side, tab, ws, reg, *metrics, true, false, p, ps,
            )?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn paint_hex_panel(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    r: Rect,
    side: HexSide,
    tab: RegionTab,
    ws: &HexWorkspace,
    reg: Option<&SecurityRegView>,
    m: HexMetrics,
    active: bool,
    dual: bool,
    p: &Palette,
    ps: &PaintState,
) -> winio::Result<()> {
    let lang = state.lang;
    // Body surface.
    ctx.fill_round_rect(brush(p.hex_bg), r, Size::new(8.0, 8.0))?;

    let has_data = match tab {
        RegionTab::Main => state.hex_has_data(side),
        RegionTab::Spare | RegionTab::Security => !ws.buffer(side).is_empty(),
    };

    // ---- title bar -------------------------------------------------------
    let title_text = match tab {
        RegionTab::Main => match side {
            HexSide::Write => tr(lang, Key::WriteBuffer).to_string(),
            HexSide::Read => tr(lang, Key::ChipReadout).to_string(),
        },
        RegionTab::Spare => {
            let base = match side {
                HexSide::Write => tr(lang, Key::WriteBuffer),
                HexSide::Read => tr(lang, Key::ChipReadout),
            };
            format!("{base} · {}", tr(lang, Key::TabSpare))
        }
        RegionTab::Security => match reg {
            Some(reg) => format!("{} {}", tr(lang, Key::SecurityTitle), reg.number),
            None => tr(lang, Key::SecurityTitle).to_string(),
        },
    };
    let title_font = ui(13.5, true);
    let title_w = measure_w(ctx, &title_font, &title_text);
    let title_rect = rect(r.x() + 12.0, r.y(), title_w + 4.0, m.title_h);
    put_in(
        ctx,
        &title_text,
        title_rect,
        title_font.clone(),
        p.ink,
        0.0,
        0.5,
    )?;
    let mut left_x = title_rect.x() + title_w + 10.0;
    let mut right = r.x() + r.width() - 12.0;

    // Badges drawn right-to-left.
    struct Badge {
        text: String,
        bg: Rgba,
        border: Rgba,
        fg: Rgba,
    }
    let mut badges = Vec::new();
    match tab {
        RegionTab::Main | RegionTab::Spare => match side {
            HexSide::Write => {
                let buf = ws.buffer(HexSide::Write);
                if buf.dirty {
                    badges.push(Badge {
                        text: tr(lang, Key::Unsaved).into(),
                        bg: p.amber_soft_bg,
                        border: p.amber_border,
                        fg: p.amber_text,
                    });
                }
                if buf.simulated {
                    badges.push(Badge {
                        text: tr(lang, Key::SimShort).into(),
                        bg: p.mock_badge_bg,
                        border: p.amber_border,
                        fg: p.mock_badge_fg,
                    });
                }
            }
            HexSide::Read => {
                let buf = ws.buffer(HexSide::Read);
                if buf.simulated {
                    badges.push(Badge {
                        text: tr(lang, Key::SimShort).into(),
                        bg: p.mock_badge_bg,
                        border: p.amber_border,
                        fg: p.mock_badge_fg,
                    });
                }
                if has_data || tab == RegionTab::Main {
                    badges.push(Badge {
                        text: tr(lang, Key::ReadOnly).into(),
                        bg: p.panel_alt,
                        border: p.border_strong,
                        fg: p.accent_soft,
                    });
                }
            }
        },
        RegionTab::Security => {
            if reg.is_some_and(|r| r.modified) {
                badges.push(Badge {
                    text: tr(lang, Key::SecModified).into(),
                    bg: p.amber_soft_bg,
                    border: p.amber_border,
                    fg: p.amber_text,
                });
            }
        }
    }
    let badge_font = ui(10.0, true);
    for b in badges.iter().rev() {
        let w = measure_w(ctx, &badge_font, &b.text) + 14.0;
        let br = rect(right - w, r.y() + (m.title_h - 18.0) / 2.0, w, 18.0);
        draw_pill(ctx, br, &b.text, b.bg, b.border, b.fg, badge_font.clone())?;
        right = br.x() - 6.0;
    }

    // Read time with a small clock glyph.
    if side == HexSide::Read
        && tab != RegionTab::Security
        && let Some(time) = ws.buffer(HexSide::Read).read_time.as_deref()
    {
        let label = format!("{} {}", tr(lang, Key::ReadAt), time);
        let tf = ui(11.0, false);
        let tw = measure_w(ctx, &tf, &label);
        let tx = right - tw;
        if tx > left_x + 20.0 {
            let tr_rect = rect(tx, r.y(), tw, m.title_h);
            put_in(ctx, &label, tr_rect, tf, p.muted, 0.0, 0.5)?;
            let cx = tx - 9.0;
            let cy = r.y() + m.title_h / 2.0;
            ctx.draw_ellipse(pen(p.muted, 1.0), rect(cx - 4.0, cy - 4.0, 8.0, 8.0))?;
            ctx.draw_line(
                pen(p.muted, 1.0),
                Point::new(cx, cy - 2.4),
                Point::new(cx, cy),
            )?;
            ctx.draw_line(
                pen(p.muted, 1.0),
                Point::new(cx, cy),
                Point::new(cx + 1.8, cy + 0.8),
            )?;
            right = tx - 18.0;
        }
    }

    // File name / placeholder text between title and badges.
    let name_max = right - left_x - 6.0;
    if name_max > 30.0 {
        match tab {
            RegionTab::Main | RegionTab::Spare => match side {
                HexSide::Write => match ws.buffer(HexSide::Write).file_name.as_deref() {
                    Some(name) => {
                        put_fit(
                            ctx,
                            name,
                            rect(left_x, r.y(), name_max, m.title_h),
                            ui_font_family(),
                            false,
                            11.8,
                            9.2,
                            p.ink_soft,
                            0.0,
                            0.5,
                        )?;
                    }
                    None => {
                        put_fit(
                            ctx,
                            tr(lang, Key::NoFile),
                            rect(left_x, r.y(), name_max, m.title_h),
                            ui_font_family(),
                            false,
                            11.5,
                            9.2,
                            p.dim,
                            0.0,
                            0.5,
                        )?;
                    }
                },
                HexSide::Read => {
                    if !has_data {
                        put_fit(
                            ctx,
                            tr(lang, Key::NoFile),
                            rect(left_x, r.y(), name_max, m.title_h),
                            ui_font_family(),
                            false,
                            11.5,
                            9.2,
                            p.dim,
                            0.0,
                            0.5,
                        )?;
                    }
                }
            },
            RegionTab::Security => {
                if let Some(reg) = reg {
                    let meta = format!(
                        "{} 0x{:04X} · {} B",
                        tr(lang, Key::SecAddress),
                        reg.address,
                        reg.size
                    );
                    put_fit(
                        ctx,
                        &meta,
                        rect(left_x, r.y(), name_max, m.title_h),
                        ui_font_family(),
                        false,
                        11.5,
                        9.2,
                        p.muted,
                        0.0,
                        0.5,
                    )?;
                }
            }
        }
    }
    let _ = &mut left_x;

    // ---- column header ---------------------------------------------------
    let hdr_y = r.y() + m.title_h;
    ctx.fill_rect(
        brush(p.hex_header_bg),
        rect(r.x() + 1.0, hdr_y, r.width() - 2.0, m.header_h),
    )?;
    let hdr_rect = rect(r.x(), hdr_y, 0.0, m.header_h);
    let addr_hdr_font = ui(11.0, true);
    put_in(
        ctx,
        tr(lang, Key::AddrLabel),
        rect(r.x() + m.addr_x, hdr_rect.y(), 80.0, m.header_h),
        addr_hdr_font,
        p.hex_header_text,
        0.0,
        0.5,
    )?;
    let col_font = mono(11.5, true);
    for col in 0..16 {
        put_in(
            ctx,
            &format!("{col:02X}"),
            rect(r.x() + m.cell_x(col), hdr_rect.y(), m.cell_w, m.header_h),
            col_font.clone(),
            p.hex_header_text,
            0.0,
            0.5,
        )?;
    }
    if m.show_ascii {
        put_in(
            ctx,
            tr(lang, Key::AsciiLabel),
            rect(r.x() + m.ascii_x, hdr_rect.y(), 80.0, m.header_h),
            ui(11.0, true),
            p.hex_header_text,
            0.0,
            0.5,
        )?;
    }

    // ---- rows ------------------------------------------------------------
    let rows_y = r.y() + m.rows_top();
    let rows_h = m.rows_height(r.height());
    let view_rows = m.view_rows(r.height());
    let rows_rect = rect(r.x() + 1.0, rows_y, r.width() - 2.0, rows_h);

    let buf = ws.buffer(side);
    let show_diff = tab == RegionTab::Main;
    // Security-register rows and selections use data-relative addresses (the
    // register base address is carried in the title and info line), matching
    // the legacy view.
    let addr_base = 0u64;
    if !has_data {
        let hint_text = match tab {
            RegionTab::Main => match side {
                HexSide::Write => tr(lang, Key::EmptyWriteHint).to_string(),
                HexSide::Read => tr(lang, Key::EmptyReadHint).to_string(),
            },
            RegionTab::Spare => tr(lang, Key::EmptySpareHint).to_string(),
            RegionTab::Security => match reg {
                None => tr(lang, Key::EmptySecurityHint).to_string(),
                Some(r) if r.loading => {
                    tr(lang, Key::SecLoadingNumber).replace("{number}", &r.number.to_string())
                }
                Some(r) if r.data.is_none() => {
                    if !state.connected {
                        tr(lang, Key::SecNotConnectedHint).to_string()
                    } else {
                        tr(lang, Key::SecNotReadNumber).replace("{number}", &r.number.to_string())
                    }
                }
                Some(_) => tr(lang, Key::EmptySecurityHint).to_string(),
            },
        };
        paint_hex_empty(ctx, rows_rect, &hint_text, side, p)?;
    } else {
        let len = buf.len();
        let bytes = &buf.bytes;
        let row_count = len.div_ceil(16);
        let scroll = ws.scroll(side);
        let sel: Option<Selection> = ws.selection(side);
        let single_sel = sel.map(|s| s.len() == 1).unwrap_or(false);
        let cur = ws.cursor[side.index()];
        let pending = ws.pending_nibble_for(side);
        let byte_font = mono(13.0, false);

        for row_i in 0..view_rows {
            let row_index = scroll + row_i;
            let base = row_index * 16;
            if base >= len {
                break;
            }
            let y = rows_y + row_i as f64 * m.row_h;
            let row_cursor = cur.map(|c| c.pos / 16 == row_index).unwrap_or(false);
            if row_cursor {
                ctx.fill_rect(
                    brush(p.hex_row_cursor),
                    rect(r.x() + 3.0, y, r.width() - 6.0, m.row_h),
                )?;
            }
            let addr_color = if row_cursor { p.accent_soft } else { p.muted };
            put_in(
                ctx,
                &format!("{:08X}", addr_base + base as u64),
                rect(r.x() + m.addr_x, y, m.char_w * 8.0 + 6.0, m.row_h),
                mono(13.0, row_cursor),
                addr_color,
                0.0,
                0.5,
            )?;

            let byte_gap = m.char_w * 0.35;
            for col in 0..16 {
                let idx = base + col;
                if idx >= len {
                    break;
                }
                let b = bytes[idx];
                let display = match pending {
                    Some((pending_offset, high)) if pending_offset == idx => {
                        (high << 4) | (b & 0x0F)
                    }
                    _ => b,
                };
                let selected = sel.map(|s| s.contains(idx)).unwrap_or(false);
                let is_cursor = cur.map(|c| c.pos == idx).unwrap_or(false);
                let diff = show_diff && ws.diff_at(idx);
                let cell_rect = rect(
                    r.x() + m.cell_x(col) - byte_gap * 0.4,
                    y + 2.0,
                    m.char_w * 2.0 + byte_gap * 0.8,
                    m.row_h - 4.0,
                );
                if selected {
                    let bgc =
                        if single_sel || is_cursor && sel.map(|s| s.len() == 1).unwrap_or(false) {
                            p.selection_cursor
                        } else {
                            p.selection_bg
                        };
                    ctx.fill_round_rect(brush(bgc), cell_rect, Size::new(3.0, 3.0))?;
                } else if diff {
                    let bgc = match side {
                        HexSide::Write => p.diff_write_bg,
                        HexSide::Read => p.diff_read_bg,
                    };
                    ctx.fill_round_rect(brush(bgc), cell_rect, Size::new(3.0, 3.0))?;
                }
                let fg = if selected {
                    p.selection_text
                } else if diff {
                    match side {
                        HexSide::Write => p.diff_write_text,
                        HexSide::Read => p.diff_read_text,
                    }
                } else {
                    p.ink
                };
                put_in(
                    ctx,
                    &format!("{display:02X}"),
                    rect(r.x() + m.cell_x(col), y, m.char_w * 2.0 + 4.0, m.row_h),
                    byte_font.clone(),
                    fg,
                    0.0,
                    0.5,
                )?;
                if is_cursor {
                    ctx.draw_round_rect(pen(p.accent_soft, 1.4), cell_rect, Size::new(3.0, 3.0))?;
                    let nibble = if pending.is_some_and(|(off, _)| off == idx) {
                        crate::hex::Nibble::Low
                    } else {
                        cur.map(|c| c.nibble).unwrap_or(crate::hex::Nibble::High)
                    };
                    let nx = r.x()
                        + m.cell_x(col)
                        + match nibble {
                            crate::hex::Nibble::High => 0.0,
                            crate::hex::Nibble::Low => m.char_w,
                        };
                    ctx.fill_rect(
                        brush(p.accent_soft),
                        rect(nx, y + m.row_h - 4.5, m.char_w, 2.0),
                    )?;
                } else if ps.hover == HoverTarget::Hex(side, idx) {
                    ctx.draw_round_rect(pen(p.border_strong, 1.0), cell_rect, Size::new(3.0, 3.0))?;
                }
            }

            if m.show_ascii {
                for col in 0..16 {
                    let idx = base + col;
                    if idx >= len {
                        break;
                    }
                    let b = bytes[idx];
                    let selected = sel.map(|s| s.contains(idx)).unwrap_or(false);
                    let is_cursor = cur.map(|c| c.pos == idx).unwrap_or(false);
                    let diff = show_diff && ws.diff_at(idx);
                    let ax = r.x() + m.ascii_x_for(col);
                    let acell = rect(ax - 0.5, y + 2.0, m.char_w + 1.0, m.row_h - 4.0);
                    if selected {
                        let bgc = if single_sel {
                            p.selection_cursor
                        } else {
                            p.selection_bg
                        };
                        ctx.fill_rect(brush(bgc), acell)?;
                    } else if diff {
                        let bgc = match side {
                            HexSide::Write => p.diff_write_bg,
                            HexSide::Read => p.diff_read_bg,
                        };
                        ctx.fill_rect(brush(bgc), acell)?;
                    }
                    let fg = if selected {
                        p.selection_text
                    } else if diff {
                        match side {
                            HexSide::Write => p.diff_write_text,
                            HexSide::Read => p.diff_read_text,
                        }
                    } else {
                        p.ink_soft
                    };
                    let ch = if (0x20..=0x7E).contains(&b) {
                        b as char
                    } else {
                        '.'
                    };
                    put_in(
                        ctx,
                        &ch.to_string(),
                        rect(ax, y, m.char_w + 2.0, m.row_h),
                        byte_font.clone(),
                        fg,
                        0.0,
                        0.5,
                    )?;
                    if is_cursor {
                        let nx = ax
                            + match cur.map(|c| c.nibble).unwrap_or(crate::hex::Nibble::High) {
                                crate::hex::Nibble::High => 0.0,
                                crate::hex::Nibble::Low => m.char_w,
                            };
                        ctx.fill_rect(
                            brush(p.accent_soft),
                            rect(nx, y + m.row_h - 4.5, m.char_w, 2.0),
                        )?;
                    } else if ps.hover == HoverTarget::Hex(side, idx) {
                        ctx.draw_rect(pen(p.border_strong, 1.0), acell)?;
                    }
                }
            }
        }

        // Scrollbar gutter.
        let max_scroll = row_count.saturating_sub(view_rows);
        if max_scroll > 0 && rows_h > 20.0 {
            let track = rect(r.x() + r.width() - 13.0, rows_y + 4.0, 6.0, rows_h - 8.0);
            ctx.fill_round_rect(brush(p.panel_alt), track, Size::new(3.0, 3.0))?;
            let thumb_h = ((track.height() * view_rows as f64 / row_count as f64).max(24.0))
                .min(track.height());
            let t = if max_scroll > 0 {
                scroll as f64 / max_scroll as f64
            } else {
                0.0
            };
            let ty = track.y() + (track.height() - thumb_h) * t;
            ctx.fill_round_rect(
                brush(p.scrollbar),
                rect(track.x(), ty, 6.0, thumb_h),
                Size::new(3.0, 3.0),
            )?;
        }
    }

    // ---- info bar --------------------------------------------------------
    let info_y = r.y() + r.height() - m.info_h;
    let info_r = rect(r.x() + 1.0, info_y, r.width() - 2.0, m.info_h - 1.0);
    ctx.fill_round_rect(brush(p.hex_info_bar), info_r, Size::new(8.0, 8.0))?;
    ctx.fill_rect(
        brush(p.hex_info_bar),
        rect(info_r.x(), info_r.y(), info_r.width(), 8.0),
    )?;
    let info_text_rect = rect(
        info_r.x() + 10.0,
        info_r.y(),
        info_r.width() - 20.0,
        info_r.height(),
    );
    if tab == RegionTab::Security {
        let line = match reg {
            Some(reg) if reg.data.is_some() => {
                let data = reg.data.as_deref().unwrap_or(&[]);
                let total_rows = data.len().div_ceil(16);
                let start_row = ws.scroll(side).min(total_rows.saturating_sub(1));
                let visible_rows = total_rows.saturating_sub(start_row).min(view_rows);
                crate::messages::security_hex_info_line(
                    lang,
                    reg.number,
                    reg.address,
                    reg.size,
                    data,
                    reg.elapsed_ms,
                    reg.modified,
                    start_row,
                    visible_rows,
                    total_rows,
                )
            }
            Some(reg) => {
                crate::messages::security_hex_not_read_line(lang, reg.number, reg.address, reg.size)
            }
            None => "—".to_string(),
        };
        put_fit(
            ctx,
            &line,
            info_text_rect,
            ui_font_family(),
            false,
            10.5,
            9.0,
            p.muted,
            0.0,
            0.5,
        )?;
    } else if !has_data {
        put_in(
            ctx,
            "—",
            rect(info_r.x() + 10.0, info_r.y(), 40.0, info_r.height()),
            ui(11.0, false),
            p.dim,
            0.0,
            0.5,
        )?;
    } else {
        let layout_info = state.buffer.layout;
        let chip_size = layout_info.map(|l| l.main_size).unwrap_or(0);
        let spare_size = layout_info.map(|l| l.spare_size).unwrap_or(0);
        let chip_size_text = fmt_bytes(chip_size);
        let spare_size_text = fmt_bytes(spare_size);
        let view_label = if tab == RegionTab::Spare {
            "spare / OOB"
        } else {
            "main"
        };
        let spare_view = tab == RegionTab::Spare;
        let total_rows = if dual && !spare_view {
            ws.row_count(HexSide::Write)
                .max(ws.row_count(HexSide::Read))
        } else {
            ws.row_count(side)
        };
        let start_row = if total_rows == 0 {
            0
        } else {
            ws.scroll(side).min(total_rows - 1)
        };
        let visible_rows = total_rows.saturating_sub(start_row).min(view_rows.max(1));
        let line = if dual {
            let read_crc = if spare_view {
                state.buffer.read_spare_crc32
            } else {
                state.buffer.read_crc32
            };
            let write_crc = if spare_view {
                state.buffer.write_spare_crc32
            } else {
                state.buffer.write_crc32
            };
            crate::messages::dual_hex_info_line(
                lang,
                &chip_size_text,
                view_label,
                read_crc,
                write_crc,
                state.buffer.diff_bytes,
                state.buffer.diff_ranges.len(),
                start_row,
                visible_rows,
                total_rows,
            )
        } else {
            let source = match side {
                HexSide::Write => {
                    crate::messages::write_buffer_source_text(lang, &state.buffer.write_source)
                }
                HexSide::Read => {
                    crate::messages::read_buffer_source_text(lang, &state.buffer.read_source)
                }
            };
            let buffer_label = match (lang, side) {
                (Lang::Zh, HexSide::Write) => "写入缓冲",
                (Lang::Zh, HexSide::Read) => "读出缓冲",
                (Lang::En, HexSide::Write) => "Write Buffer",
                (Lang::En, HexSide::Read) => "Read Buffer",
            };
            let (crc, segments) = match (side, spare_view) {
                (HexSide::Write, true) => (
                    state.buffer.write_spare_crc32,
                    state.buffer.write_segments.len(),
                ),
                (HexSide::Write, false) => {
                    (state.buffer.write_crc32, state.buffer.write_segments.len())
                }
                (HexSide::Read, true) => (
                    state.buffer.read_spare_crc32,
                    state.buffer.read_segments.len(),
                ),
                (HexSide::Read, false) => {
                    (state.buffer.read_crc32, state.buffer.read_segments.len())
                }
            };
            crate::messages::hex_info_line(
                lang,
                &source,
                &chip_size_text,
                buffer_label,
                view_label,
                crc,
                segments,
                state.buffer.diff_bytes,
                state.buffer.diff_ranges.len(),
                &spare_size_text,
                start_row,
                visible_rows,
                total_rows,
            )
        };
        put_fit(
            ctx,
            &line,
            info_text_rect,
            ui_font_family(),
            false,
            10.5,
            9.0,
            p.muted,
            0.0,
            0.5,
        )?;
    }

    // ---- border ----------------------------------------------------------
    let border_r = shrink(r, 0.5, 0.5);
    if active {
        ctx.draw_round_rect(pen(p.accent, 1.5), border_r, Size::new(8.0, 8.0))?;
    } else {
        ctx.draw_round_rect(pen(p.border_strong, 1.0), border_r, Size::new(8.0, 8.0))?;
    }
    Ok(())
}

fn paint_hex_empty(
    ctx: &mut DrawingContext,
    area: Rect,
    hint: &str,
    side: HexSide,
    p: &Palette,
) -> winio::Result<()> {
    let font = ui(12.0, false);
    let max_text_w = (area.width() - 48.0).max(100.0);
    let lines = wrap_text(ctx, &font, hint, max_text_w);
    let line_h = 18.0;
    let icon_h = 40.0;
    let block_h = icon_h + 12.0 + lines.len() as f64 * line_h;
    let start_y = area.y() + ((area.height() - block_h) / 2.0).max(6.0);
    let cx = area.x() + area.width() / 2.0;
    let cy = start_y + icon_h / 2.0;
    // Icon disc.
    ctx.fill_ellipse(brush(p.panel_alt), rect(cx - 20.0, cy - 20.0, 40.0, 40.0))?;
    match side {
        HexSide::Write => {
            // Document outline with a plus sign.
            ctx.draw_round_rect(
                pen(p.muted, 1.5),
                rect(cx - 7.0, cy - 10.0, 14.0, 20.0),
                Size::new(2.0, 2.0),
            )?;
            ctx.draw_line(
                pen(p.muted, 1.5),
                Point::new(cx - 3.5, cy - 2.0),
                Point::new(cx + 3.5, cy - 2.0),
            )?;
            ctx.draw_line(
                pen(p.muted, 1.5),
                Point::new(cx, cy - 5.5),
                Point::new(cx, cy + 1.5),
            )?;
        }
        HexSide::Read => {
            // Document outline with a downward arrow.
            ctx.draw_round_rect(
                pen(p.muted, 1.5),
                rect(cx - 7.0, cy - 10.0, 14.0, 20.0),
                Size::new(2.0, 2.0),
            )?;
            ctx.draw_line(
                pen(p.muted, 1.5),
                Point::new(cx, cy - 4.5),
                Point::new(cx, cy + 2.5),
            )?;
            stroke_poly(
                ctx,
                p.muted,
                1.5,
                &[(cx - 3.0, cy), (cx, cy + 2.5), (cx + 3.0, cy)],
            )?;
        }
    }
    let mut y = start_y + icon_h + 12.0;
    for line in &lines {
        let w = measure_w(ctx, &font, line);
        let x = area.x() + (area.width() - w) / 2.0;
        put(ctx, line, x, y, font.clone(), p.muted)?;
        y += line_h;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Modal overlays
// ---------------------------------------------------------------------------

fn paint_overlay(
    ctx: &mut DrawingContext,
    size: Size,
    state: &WorkbenchState,
    layout: &Layout,
    p: &Palette,
    ps: &PaintState,
) -> winio::Result<()> {
    let lang = state.lang;
    let dim = Rgba {
        r: 0,
        g: 0,
        b: 0,
        a: 150,
    };
    if !matches!(layout.overlay, OverlayLayout::HexMenu { .. }) {
        ctx.fill_rect(brush(dim), rect(0.0, 0.0, size.width, size.height))?;
    }

    fn frame(ctx: &mut DrawingContext, r: Rect, p: &Palette) -> winio::Result<()> {
        let shadow = Rgba {
            r: 0,
            g: 0,
            b: 0,
            a: 130,
        };
        ctx.fill_round_rect(
            brush(shadow),
            rect(r.x() + 4.0, r.y() + 5.0, r.width(), r.height()),
            Size::new(10.0, 10.0),
        )?;
        ctx.fill_round_rect(brush(p.panel), r, Size::new(10.0, 10.0))?;
        ctx.draw_round_rect(
            pen(p.accent, 1.2),
            shrink(r, 0.6, 0.6),
            Size::new(10.0, 10.0),
        )
    }

    fn title(ctx: &mut DrawingContext, r: Rect, text: &str, p: &Palette) -> winio::Result<()> {
        put_fit(
            ctx,
            text,
            r,
            ui_font_family(),
            true,
            14.0,
            10.5,
            p.ink,
            0.0,
            0.5,
        )
    }

    fn button(
        ctx: &mut DrawingContext,
        r: Rect,
        label: &str,
        bg: Rgba,
        border: Rgba,
        fg: Rgba,
        p: &Palette,
    ) -> winio::Result<()> {
        let _ = p;
        let (font, fitted) = fit_text(
            ctx,
            ui_font_family(),
            true,
            12.0,
            9.4,
            label,
            r.width() - 12.0,
        );
        draw_button(ctx, r, &fitted, bg, border, fg, font)
    }

    fn primary_colors(hovered: bool, danger: bool, p: &Palette) -> (Rgba, Rgba, Rgba) {
        if danger {
            if hovered {
                (p.erase_hover, p.red, p.red_text)
            } else {
                (p.erase_bg, p.erase_border, p.red_text)
            }
        } else if hovered {
            (p.green_hover, p.green_hover, Rgba::rgb(255, 255, 255))
        } else {
            (p.green, p.green, Rgba::rgb(255, 255, 255))
        }
    }

    fn neutral_colors(hovered: bool, p: &Palette) -> (Rgba, Rgba, Rgba) {
        if hovered {
            (p.border_strong, p.border_strong, p.ink)
        } else {
            (p.panel_alt, p.border_strong, p.ink)
        }
    }

    fn disabled_colors(p: &Palette) -> (Rgba, Rgba, Rgba) {
        (blend(p.panel, p.panel_alt, 0.35), p.border, p.dim)
    }

    match &layout.overlay {
        OverlayLayout::None => Ok(()),
        OverlayLayout::HexMenu {
            panel: pr,
            fill,
            insert_paste,
            select_all,
        } => {
            frame(ctx, *pr, p)?;
            for (r, action, key) in [
                (*fill, Action::FillDialog, Key::MiFillDialog),
                (*insert_paste, Action::InsertPaste, Key::MiInsertPaste),
                (*select_all, Action::SelectAll, Key::MiSelectAll),
            ] {
                let hovered = ps.hover == HoverTarget::OverlayMore(action);
                let (bg, border, fg) = neutral_colors(hovered, p);
                button(ctx, r, tr(lang, key), bg, border, fg, p)?;
            }
            // Separator between paste and select-all.
            let sep_y = insert_paste.bottom() + (select_all.y() - insert_paste.bottom()) / 2.0;
            ctx.fill_rect(
                brush(p.border),
                rect(pr.x() + 8.0, sep_y, pr.width() - 16.0, 1.0),
            )?;
            Ok(())
        }
        OverlayLayout::More {
            panel: pr,
            title: title_r,
            close,
            items,
        } => {
            frame(ctx, *pr, p)?;
            title(ctx, *title_r, tr(lang, Key::MoreTitle), p)?;
            let close_hover = ps.hover == HoverTarget::OverlayClose;
            let (bg, border, fg) = neutral_colors(close_hover, p);
            let (font, fitted) = fit_text(
                ctx,
                ui_font_family(),
                true,
                11.5,
                9.4,
                "×",
                close.width() - 8.0,
            );
            draw_button(ctx, *close, &fitted, bg, border, fg, font)?;
            for ((action, r), (_, key)) in items.iter().zip(MORE_ITEMS.iter()) {
                let enabled = state.action_enabled(*action);
                let hovered = ps.hover == HoverTarget::OverlayMore(*action) && enabled;
                let (bg, border, fg) = if !enabled {
                    disabled_colors(p)
                } else {
                    neutral_colors(hovered, p)
                };
                if *action == Action::ToggleCopyDirection {
                    let label = state.copy_direction_label();
                    button(ctx, *r, &label, bg, border, fg, p)?;
                } else {
                    button(ctx, *r, tr(lang, *key), bg, border, fg, p)?;
                }
            }
            Ok(())
        }
        OverlayLayout::Advanced {
            panel: pr,
            title: title_r,
            close,
            items,
        } => {
            frame(ctx, *pr, p)?;
            title(ctx, *title_r, tr(lang, Key::SettingsTitle), p)?;
            let close_hover = ps.hover == HoverTarget::OverlayClose;
            let (bg, border, fg) = neutral_colors(close_hover, p);
            let (font, fitted) = fit_text(
                ctx,
                ui_font_family(),
                true,
                11.5,
                9.4,
                "×",
                close.width() - 8.0,
            );
            draw_button(ctx, *close, &fitted, bg, border, fg, font)?;
            for ((action, r), (_, label_key, hint_key)) in items.iter().zip(ADVANCED_ITEMS.iter()) {
                let checked = match action {
                    Action::ToggleErasePreserveOutside => state.options.erase_preserve_outside,
                    Action::ToggleForceSlowVerify => state.options.force_slow_verify,
                    _ => false,
                };
                let hovered = ps.hover == HoverTarget::OverlayMore(*action);
                let row_bg = if checked {
                    blend(p.accent_soft, p.panel, 0.55)
                } else if hovered {
                    p.panel_alt
                } else {
                    blend(p.panel, p.panel_alt, 0.55)
                };
                let row_border = if checked { p.accent } else { p.border_strong };
                ctx.fill_round_rect(brush(row_bg), *r, Size::new(6.0, 6.0))?;
                ctx.draw_round_rect(
                    pen(row_border, 1.0),
                    shrink(*r, 0.5, 0.5),
                    Size::new(6.0, 6.0),
                )?;
                let box_r = rect(r.x() + 12.0, r.y() + 11.0, 18.0, 18.0);
                ctx.fill_round_rect(
                    brush(if checked { p.accent } else { p.input_bg }),
                    box_r,
                    Size::new(4.0, 4.0),
                )?;
                ctx.draw_round_rect(
                    pen(row_border, 1.0),
                    shrink(box_r, 0.5, 0.5),
                    Size::new(4.0, 4.0),
                )?;
                if checked {
                    put_in(
                        ctx,
                        "✓",
                        box_r,
                        ui(12.0, true),
                        Rgba::rgb(255, 255, 255),
                        0.5,
                        0.5,
                    )?;
                }
                put_fit(
                    ctx,
                    tr(lang, *label_key),
                    rect(r.x() + 40.0, r.y() + 5.0, r.width() - 52.0, 22.0),
                    ui_font_family(),
                    true,
                    12.2,
                    9.4,
                    p.ink,
                    0.0,
                    0.5,
                )?;
                put_fit(
                    ctx,
                    tr(lang, *hint_key),
                    rect(r.x() + 40.0, r.y() + 27.0, r.width() - 52.0, 25.0),
                    ui_font_family(),
                    false,
                    10.2,
                    8.2,
                    p.muted,
                    0.0,
                    0.5,
                )?;
            }
            Ok(())
        }
        OverlayLayout::Confirm {
            panel: pr,
            title: title_r,
            body,
            accept,
            cancel,
        } => {
            let Overlay::Confirm(view) = &state.overlay else {
                return Ok(());
            };
            frame(ctx, *pr, p)?;
            title(ctx, *title_r, &view.confirm_title(lang), p)?;
            let font = ui(11.8, false);
            let line_h = 18.0;
            let max_w = body.width();
            let mut lines = Vec::new();
            for raw in view.lines(lang) {
                lines.extend(wrap_text(ctx, &font, &raw, max_w - 28.0));
            }
            let visible = ((body.height() / line_h).floor().max(1.0)) as usize;
            let max_scroll = lines.len().saturating_sub(visible);
            state.overlay_scroll_max.set(max_scroll);
            let scroll = state.overlay_scroll.min(max_scroll);
            for (i, line) in lines.iter().skip(scroll).take(visible).enumerate() {
                let y = body.y() + i as f64 * line_h;
                ctx.fill_ellipse(
                    brush(p.accent),
                    rect(body.x() + 2.0, y + line_h / 2.0 - 2.0, 4.0, 4.0),
                )?;
                put(
                    ctx,
                    line,
                    body.x() + 14.0,
                    y + (line_h - 14.0) / 2.0,
                    font.clone(),
                    p.ink_soft,
                )?;
            }
            paint_scrollbar(
                ctx,
                rect(body.right() - 8.0, body.y(), 6.0, body.height()),
                max_scroll - scroll,
                max_scroll,
                visible,
                lines.len(),
                p,
            )?;
            let danger = matches!(view.action, crate::model::ConfirmActionKind::Erase);
            let (abg, aborder, afg) =
                primary_colors(ps.hover == HoverTarget::OverlayPrimary, danger, p);
            button(
                ctx,
                *accept,
                &view.confirm_label(lang),
                abg,
                aborder,
                afg,
                p,
            )?;
            let (cbg, cborder, cfg) = neutral_colors(ps.hover == HoverTarget::OverlayCancel, p);
            button(
                ctx,
                *cancel,
                tr(lang, Key::CancelLabel),
                cbg,
                cborder,
                cfg,
                p,
            )?;
            Ok(())
        }
        OverlayLayout::Fill {
            panel: pr,
            title: title_r,
            mode,
            target_hint,
            offset_label,
            offset: _,
            length_label,
            length: _,
            start_label,
            start: _,
            end_label,
            end: _,
            value_label,
            value: _,
            hint,
            summary,
            accept,
            cancel,
        } => {
            let Overlay::Fill(dialog) = &state.overlay else {
                return Ok(());
            };
            frame(ctx, *pr, p)?;
            title(ctx, *title_r, tr(lang, Key::FillDialogTitle), p)?;
            let target_label = match (dialog.target.security, dialog.target.plane) {
                (Some(index), _) => match state.security_regs.get(index) {
                    Some(reg) => {
                        format!("{} {}", tr(lang, Key::FillTargetSecurity), reg.number)
                    }
                    None => tr(lang, Key::FillTargetSecurity).to_string(),
                },
                (None, omniprog_engine::BufferPlane::Spare) => {
                    tr(lang, Key::FillTargetSpareLabel).to_string()
                }
                _ => tr(lang, Key::FillTargetMainLabel).to_string(),
            };
            let target_text = tr(lang, Key::FillTargetHint).replace("{target}", &target_label);
            put_fit(
                ctx,
                &target_text,
                *target_hint,
                ui_font_family(),
                false,
                10.8,
                8.6,
                p.muted,
                0.0,
                0.5,
            )?;
            let mode_hover = ps.hover == HoverTarget::FillMode;
            let (mbg, mborder, mfg) = neutral_colors(mode_hover, p);
            let mode_label = match dialog.mode {
                RangeMode::OffsetLength => tr(lang, Key::RangeModeOffset),
                RangeMode::StartEnd => tr(lang, Key::RangeModeStartEnd),
            };
            button(ctx, *mode, mode_label, mbg, mborder, mfg, p)?;
            let active_labels: [(Rect, Key); 2] = match dialog.mode {
                RangeMode::OffsetLength => [
                    (*offset_label, Key::OffsetLabel),
                    (*length_label, Key::LengthLabel),
                ],
                RangeMode::StartEnd => [
                    (*start_label, Key::FillStartLabel),
                    (*end_label, Key::EndLabel),
                ],
            };
            for (lr, key) in active_labels {
                put_fit(
                    ctx,
                    tr(lang, key),
                    lr,
                    ui_font_family(),
                    false,
                    11.5,
                    9.4,
                    p.muted,
                    0.0,
                    0.5,
                )?;
            }
            put_fit(
                ctx,
                tr(lang, Key::FillValueLabel),
                *value_label,
                ui_font_family(),
                false,
                11.5,
                9.4,
                p.ink_soft,
                0.0,
                0.5,
            )?;
            let hint_font = ui(10.8, false);
            let hint_lines = wrap_text(ctx, &hint_font, tr(lang, Key::FillValueHint), hint.width());
            for (i, line) in hint_lines.into_iter().take(2).enumerate() {
                put_in(
                    ctx,
                    &line,
                    rect(hint.x(), hint.y() + i as f64 * 14.0, hint.width(), 14.0),
                    hint_font.clone(),
                    p.muted,
                    0.0,
                    0.5,
                )?;
            }
            let target = state.fill_dialog_target();
            let valid = target.is_some();
            let summary_text = match target {
                Some((_, range, value)) => tr(lang, Key::FillSummary)
                    .replace("{start}", &format!("0x{:X}", range.offset))
                    .replace(
                        "{end}",
                        &format!("0x{:X}", range.end().unwrap_or(range.offset)),
                    )
                    .replace("{len}", &range.len.to_string())
                    .replace("{value}", &format!("0x{value:02X}")),
                None => tr(lang, Key::FillInvalid).to_string(),
            };
            let summary_font = ui(11.0, false);
            let summary_color = if valid { p.muted } else { p.red_text };
            for (i, line) in wrap_text(ctx, &summary_font, &summary_text, summary.width())
                .into_iter()
                .take(4)
                .enumerate()
            {
                put_in(
                    ctx,
                    &line,
                    rect(
                        summary.x(),
                        summary.y() + i as f64 * 15.0,
                        summary.width(),
                        15.0,
                    ),
                    summary_font.clone(),
                    summary_color,
                    0.0,
                    0.5,
                )?;
            }
            let (abg, aborder, afg) = if valid {
                primary_colors(ps.hover == HoverTarget::OverlayPrimary, false, p)
            } else {
                disabled_colors(p)
            };
            button(ctx, *accept, tr(lang, Key::FillApply), abg, aborder, afg, p)?;
            let (cbg, cborder, cfg) = neutral_colors(ps.hover == HoverTarget::OverlayCancel, p);
            button(
                ctx,
                *cancel,
                tr(lang, Key::CancelLabel),
                cbg,
                cborder,
                cfg,
                p,
            )?;
            Ok(())
        }
        OverlayLayout::Pattern {
            panel: pr,
            title: title_r,
            info,
            dword: _,
            value_label,
            value: _,
            hint,
            summary,
            accept,
            cancel,
        } => {
            let Overlay::Pattern(dialog) = &state.overlay else {
                return Ok(());
            };
            frame(ctx, *pr, p)?;
            title(ctx, *title_r, tr(lang, Key::PatternTitle), p)?;
            let range_text = tr(lang, Key::PatternRangeInfo)
                .replace("{start}", &format!("0x{:X}", dialog.range.offset))
                .replace(
                    "{end}",
                    &format!("0x{:X}", dialog.range.end().unwrap_or(dialog.range.offset)),
                )
                .replace("{len}", &dialog.range.len.to_string());
            put_fit(
                ctx,
                &range_text,
                *info,
                ui_font_family(),
                false,
                11.8,
                9.4,
                p.ink_soft,
                0.0,
                0.5,
            )?;
            put_fit(
                ctx,
                tr(lang, Key::PatternValue),
                *value_label,
                ui_font_family(),
                false,
                11.5,
                9.4,
                p.ink_soft,
                0.0,
                0.5,
            )?;
            let hint_key = if dialog.dword {
                Key::PatternHintDword
            } else {
                Key::PatternHintByte
            };
            let hint_font = ui(10.6, false);
            let hint_lines = wrap_text(ctx, &hint_font, tr(lang, hint_key), hint.width());
            for (i, line) in hint_lines.into_iter().take(3).enumerate() {
                put_in(
                    ctx,
                    &line,
                    rect(hint.x(), hint.y() + i as f64 * 14.0, hint.width(), 14.0),
                    hint_font.clone(),
                    p.muted,
                    0.0,
                    0.5,
                )?;
            }
            let target = state.pattern_dialog_target();
            let valid = target.is_some();
            let summary_text = match target {
                Some((_, omniprog_core::bus::MemoryPattern::Byte(value))) => {
                    tr(lang, Key::PatternSummaryByte)
                        .replace("{start}", &format!("0x{:X}", dialog.range.offset))
                        .replace(
                            "{end}",
                            &format!("0x{:X}", dialog.range.end().unwrap_or(dialog.range.offset)),
                        )
                        .replace("{len}", &dialog.range.len.to_string())
                        .replace("{value}", &format!("0x{value:02X}"))
                }
                Some((_, omniprog_core::bus::MemoryPattern::Dword(value))) => {
                    let bytes = value.to_le_bytes();
                    tr(lang, Key::PatternSummaryDword)
                        .replace("{start}", &format!("0x{:X}", dialog.range.offset))
                        .replace(
                            "{end}",
                            &format!("0x{:X}", dialog.range.end().unwrap_or(dialog.range.offset)),
                        )
                        .replace("{len}", &dialog.range.len.to_string())
                        .replace("{value}", &format!("0x{value:08X}"))
                        .replace(
                            "{bytes}",
                            &format!(
                                "{:02X} {:02X} {:02X} {:02X}",
                                bytes[0], bytes[1], bytes[2], bytes[3]
                            ),
                        )
                }
                None if dialog.dword && dialog.range.len % 4 != 0 => {
                    tr(lang, Key::PatternInvalidRange).to_string()
                }
                None => tr(lang, Key::PatternInvalidValue).to_string(),
            };
            let summary_font = ui(11.0, false);
            let summary_color = if valid { p.muted } else { p.red_text };
            for (i, line) in wrap_text(ctx, &summary_font, &summary_text, summary.width())
                .into_iter()
                .take(4)
                .enumerate()
            {
                put_in(
                    ctx,
                    &line,
                    rect(
                        summary.x(),
                        summary.y() + i as f64 * 15.0,
                        summary.width(),
                        15.0,
                    ),
                    summary_font.clone(),
                    summary_color,
                    0.0,
                    0.5,
                )?;
            }
            let (abg, aborder, afg) = if valid {
                primary_colors(ps.hover == HoverTarget::OverlayPrimary, false, p)
            } else {
                disabled_colors(p)
            };
            button(
                ctx,
                *accept,
                tr(lang, Key::PatternApply),
                abg,
                aborder,
                afg,
                p,
            )?;
            let (cbg, cborder, cfg) = neutral_colors(ps.hover == HoverTarget::OverlayCancel, p);
            button(
                ctx,
                *cancel,
                tr(lang, Key::CancelLabel),
                cbg,
                cborder,
                cfg,
                p,
            )?;
            Ok(())
        }
        OverlayLayout::Dialog {
            panel: pr,
            title: title_r,
            body,
            accept,
            cancel,
        } => {
            frame(ctx, *pr, p)?;
            match &state.overlay {
                Overlay::ReadBoostRisk(action) => {
                    title(ctx, *title_r, tr(lang, Key::ReadBoostRiskTitle), p)?;
                    let (head, detail) = match action {
                        crate::model::ReadBoostRiskAction::EnableReadBoost => (
                            tr(lang, Key::ReadBoostRiskEnable).to_string(),
                            tr(lang, Key::ReadBoostRiskBody).to_string(),
                        ),
                        crate::model::ReadBoostRiskAction::SelectSpeed(_) => (
                            tr(lang, Key::ReadBoostRiskSpeed).to_string(),
                            tr(lang, Key::ReadBoostRiskBody).to_string(),
                        ),
                    };
                    let font = ui(11.8, false);
                    let line_h = 18.0;
                    let mut lines = Vec::new();
                    for (i, para) in [head, detail].into_iter().enumerate() {
                        if i > 0 {
                            lines.push(String::new());
                        }
                        lines.extend(wrap_text(
                            ctx,
                            &font,
                            &para,
                            (body.width() - 16.0).max(40.0),
                        ));
                    }
                    let visible = ((body.height() / line_h).floor().max(1.0)) as usize;
                    let max_scroll = lines.len().saturating_sub(visible);
                    state.overlay_scroll_max.set(max_scroll);
                    let scroll = state.overlay_scroll.min(max_scroll);
                    for (i, line) in lines.iter().skip(scroll).take(visible).enumerate() {
                        if line.is_empty() {
                            continue;
                        }
                        let y = body.y() + i as f64 * line_h;
                        put(ctx, line, body.x(), y, font.clone(), p.ink_soft)?;
                    }
                    paint_scrollbar(
                        ctx,
                        rect(body.right() - 8.0, body.y(), 6.0, body.height()),
                        max_scroll - scroll,
                        max_scroll,
                        visible,
                        lines.len(),
                        p,
                    )?;
                    let (abg, aborder, afg) =
                        primary_colors(ps.hover == HoverTarget::OverlayPrimary, true, p);
                    button(
                        ctx,
                        *accept,
                        tr(lang, Key::ReadBoostRiskAccept),
                        abg,
                        aborder,
                        afg,
                        p,
                    )?;
                    let (cbg, cborder, cfg) =
                        neutral_colors(ps.hover == HoverTarget::OverlayCancel, p);
                    button(
                        ctx,
                        *cancel,
                        tr(lang, Key::CancelLabel),
                        cbg,
                        cborder,
                        cfg,
                        p,
                    )?;
                    Ok(())
                }
                Overlay::FirmwareConfirm(path) => {
                    title(ctx, *title_r, tr(lang, Key::FwConfirmTitle), p)?;
                    let font = ui(11.8, false);
                    let line_h = 18.0;
                    let text =
                        tr(lang, Key::FwConfirmBody).replace("{path}", &path.display().to_string());
                    let mut lines = Vec::new();
                    for para in text.split('\n') {
                        if para.is_empty() {
                            lines.push(String::new());
                            continue;
                        }
                        lines.extend(wrap_text(ctx, &font, para, (body.width() - 16.0).max(40.0)));
                    }
                    let visible = ((body.height() / line_h).floor().max(1.0)) as usize;
                    let max_scroll = lines.len().saturating_sub(visible);
                    state.overlay_scroll_max.set(max_scroll);
                    let scroll = state.overlay_scroll.min(max_scroll);
                    for (i, line) in lines.iter().skip(scroll).take(visible).enumerate() {
                        if line.is_empty() {
                            continue;
                        }
                        let y = body.y() + i as f64 * line_h;
                        put(ctx, line, body.x(), y, font.clone(), p.ink_soft)?;
                    }
                    paint_scrollbar(
                        ctx,
                        rect(body.right() - 8.0, body.y(), 6.0, body.height()),
                        max_scroll - scroll,
                        max_scroll,
                        visible,
                        lines.len(),
                        p,
                    )?;
                    let (abg, aborder, afg) =
                        primary_colors(ps.hover == HoverTarget::OverlayPrimary, true, p);
                    button(ctx, *accept, tr(lang, Key::FwStart), abg, aborder, afg, p)?;
                    let (cbg, cborder, cfg) =
                        neutral_colors(ps.hover == HoverTarget::OverlayCancel, p);
                    button(
                        ctx,
                        *cancel,
                        tr(lang, Key::CancelLabel),
                        cbg,
                        cborder,
                        cfg,
                        p,
                    )?;
                    Ok(())
                }
                _ => Ok(()),
            }
        }
        OverlayLayout::ChipDetails {
            panel: pr,
            title: title_r,
            body,
            close,
        } => {
            frame(ctx, *pr, p)?;
            title(ctx, *title_r, tr(lang, Key::ChipDetailsTitle), p)?;
            let Some(chip) = state.selected_chip_info() else {
                return Ok(());
            };
            let rows = chip.detail_rows(lang);
            let value_font = ui(11.4, false);
            let line_h = 22.0;
            let label_w = 132.0_f64.min(body.width() * 0.34);
            let value_x = body.x() + label_w + 10.0;
            let value_w = (body.x() + body.width() - 12.0 - value_x).max(60.0);
            let mut visual: Vec<(Option<&str>, String, bool)> = Vec::new();
            for (i, (label, value)) in rows.iter().enumerate() {
                let value_lines = wrap_text(ctx, &value_font, value, value_w);
                let stripe = i % 2 == 0;
                if value_lines.is_empty() {
                    visual.push((Some(label.as_str()), String::new(), stripe));
                } else {
                    for (li, line) in value_lines.into_iter().enumerate() {
                        visual.push((
                            if li == 0 { Some(label.as_str()) } else { None },
                            line,
                            stripe,
                        ));
                    }
                }
            }
            let visible = ((body.height() / line_h).floor().max(1.0)) as usize;
            let max_scroll = visual.len().saturating_sub(visible);
            state.overlay_scroll_max.set(max_scroll);
            let scroll = state.overlay_scroll.min(max_scroll);
            for (i, (label, line, stripe)) in visual.iter().skip(scroll).take(visible).enumerate() {
                let y = body.y() + i as f64 * line_h;
                if *stripe {
                    ctx.fill_rect(
                        brush(p.panel_alt),
                        rect(body.x() - 6.0, y, body.width() + 12.0, line_h),
                    )?;
                }
                if let Some(label) = label {
                    put_fit(
                        ctx,
                        label,
                        rect(body.x(), y, label_w, line_h),
                        ui_font_family(),
                        true,
                        11.4,
                        9.2,
                        p.muted,
                        0.0,
                        0.5,
                    )?;
                }
                put(
                    ctx,
                    line,
                    value_x,
                    y + (line_h - 14.0) / 2.0,
                    value_font.clone(),
                    p.ink_soft,
                )?;
            }
            paint_scrollbar(
                ctx,
                rect(body.right() - 8.0, body.y(), 6.0, body.height()),
                max_scroll - scroll,
                max_scroll,
                visible,
                visual.len(),
                p,
            )?;
            let (cbg, cborder, cfg) = neutral_colors(ps.hover == HoverTarget::OverlayClose, p);
            button(ctx, *close, tr(lang, Key::CloseLabel), cbg, cborder, cfg, p)?;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Operation log
// ---------------------------------------------------------------------------

fn paint_scrollbar(
    ctx: &mut DrawingContext,
    track: Rect,
    offset_from_bottom: usize,
    max_scroll: usize,
    visible: usize,
    total: usize,
    p: &Palette,
) -> winio::Result<()> {
    if track.height() <= 0.0 || max_scroll == 0 || total <= visible {
        return Ok(());
    }
    ctx.fill_round_rect(brush(p.panel_alt), track, Size::new(3.0, 3.0))?;
    let thumb_h = (track.height() * visible as f64 / total as f64)
        .max(22.0)
        .min(track.height());
    let top_offset = max_scroll.saturating_sub(offset_from_bottom.min(max_scroll));
    let t = if max_scroll > 0 {
        top_offset as f64 / max_scroll as f64
    } else {
        0.0
    };
    let ty = track.y() + (track.height() - thumb_h) * t;
    ctx.fill_round_rect(
        brush(p.scrollbar),
        rect(track.x(), ty, track.width(), thumb_h),
        Size::new(3.0, 3.0),
    )?;
    Ok(())
}

fn paint_latest_button(
    ctx: &mut DrawingContext,
    r: Rect,
    lang: crate::i18n::Lang,
    p: &Palette,
    hovered: bool,
) -> winio::Result<()> {
    if r.width() < 24.0 || r.height() < 12.0 {
        return Ok(());
    }
    let bg = if hovered {
        lighten(p.panel_alt, 0.12)
    } else {
        p.panel_alt
    };
    let (font, fitted) = fit_text(
        ctx,
        ui_font_family(),
        true,
        10.4,
        8.8,
        tr(lang, Key::UiLatest),
        r.width() - 8.0,
    );
    draw_button(ctx, r, &fitted, bg, p.border, p.ink_soft, font)
}

fn paint_log(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    layout: &Layout,
    p: &Palette,
    ps: &PaintState,
) -> winio::Result<()> {
    let lang = state.lang;
    let r = layout.right.bottom.log;
    panel(ctx, r, p)?;
    let compact = r.height() < 80.0;
    let header_h = if compact { 22.0 } else { 28.0 };
    put_in(
        ctx,
        tr(lang, Key::LogTitle),
        rect(r.x() + 12.0, r.y(), r.width() - 90.0, header_h),
        ui(if compact { 11.5 } else { 12.5 }, true),
        p.ink_soft,
        0.0,
        0.5,
    )?;
    let max_scroll = state.log_max_scroll();
    let offset = state.log_scroll.min(max_scroll);
    paint_latest_button(
        ctx,
        layout.log_latest_rect(),
        lang,
        p,
        ps.hover == HoverTarget::LogLatest,
    )?;
    let body = layout.log_body_rect();
    if state.logs.is_empty() {
        put_in(
            ctx,
            tr(lang, Key::LogEmpty),
            body,
            ui(11.0, false),
            p.muted,
            0.5,
            0.5,
        )?;
        return Ok(());
    }
    let line_h = if compact { 15.5 } else { 19.0 };
    let font_size = if compact { 10.8 } else { 11.8 };
    let time_font = mono(if compact { 9.8 } else { 10.5 }, false);
    let n = ((body.height() - 4.0) / line_h).floor().max(1.0) as usize;
    let end = state.logs.len().saturating_sub(offset);
    let start = end.saturating_sub(n);
    let time_col = if compact { 56.0 } else { 62.0 };
    let text_x = body.x() + 10.0 + time_col + 16.0;
    for (i, entry) in state.logs[start..end].iter().enumerate() {
        let y = body.y() + 2.0 + i as f64 * line_h;
        let row = rect(body.x() + 10.0, y, time_col, line_h);
        put_in(ctx, &entry.time, row, time_font.clone(), p.muted, 0.0, 0.5)?;
        let dot_color = match entry.level {
            Severity::Info => p.accent,
            Severity::Ok => p.green,
            Severity::Warn => p.amber,
            Severity::Error => p.red,
        };
        let dot_cx = body.x() + 10.0 + time_col + 5.0;
        let dot_cy = y + line_h / 2.0;
        ctx.fill_ellipse(brush(dot_color), rect(dot_cx - 2.5, dot_cy - 2.5, 5.0, 5.0))?;
        let text = entry.text(lang);
        let fg = match entry.level {
            Severity::Info => p.ink_soft,
            Severity::Ok => p.green_text,
            Severity::Warn => p.amber_text,
            Severity::Error => p.red_text,
        };
        let gutter = if max_scroll > 0 { 14.0 } else { 0.0 };
        let max_w = (body.x() + body.width() - 10.0 - gutter - text_x).max(20.0);
        put_fit(
            ctx,
            &text,
            rect(text_x, y, max_w, line_h),
            ui_font_family(),
            false,
            font_size,
            9.0,
            fg,
            0.0,
            0.5,
        )?;
    }
    paint_scrollbar(
        ctx,
        layout.log_scrollbar_rect(),
        offset,
        max_scroll,
        n,
        state.logs.len(),
        p,
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Results / details
// ---------------------------------------------------------------------------

fn paint_results(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    layout: &Layout,
    p: &Palette,
    ps: &PaintState,
) -> winio::Result<()> {
    let lang = state.lang;
    let r = layout.right.bottom.results;
    panel(ctx, r, p)?;
    let compact = r.height() < 80.0;
    let header_h = if compact { 22.0 } else { 28.0 };
    let max_scroll_results = state.detail_max_scroll();
    let detail_offset = state.detail_scroll.min(max_scroll_results);
    put_in(
        ctx,
        tr(lang, Key::ResultsTitle),
        rect(r.x() + 12.0, r.y(), r.width() - 90.0, header_h),
        ui(if compact { 11.5 } else { 12.5 }, true),
        p.ink_soft,
        0.0,
        0.5,
    )?;
    if state.jump_target.is_some() {
        let jr = layout.results_jump_rect();
        let hovered = ps.hover == HoverTarget::JumpResults;
        let bg = if hovered {
            lighten(p.amber_soft_bg, 0.12)
        } else {
            p.amber_soft_bg
        };
        let border = if hovered { p.amber } else { p.amber_border };
        let (font, fitted) = fit_text(
            ctx,
            ui_font_family(),
            true,
            10.8,
            9.0,
            tr(lang, Key::ResultJumpFirst),
            jr.width() - 8.0,
        );
        draw_button(ctx, jr, &fitted, bg, border, p.amber_text, font)?;
    }
    let lr = layout.results_latest_rect(state.jump_target.is_some());
    paint_latest_button(ctx, lr, lang, p, ps.hover == HoverTarget::ResultsLatest)?;
    let body = layout.results_body_rect();
    if state.results.is_empty() {
        let font = ui(11.0, false);
        let lines = wrap_text(
            ctx,
            &font,
            tr(lang, Key::ResultsEmpty),
            (body.width() - 24.0).max(80.0),
        );
        let line_h = 15.5;
        let total = lines.len() as f64 * line_h;
        let mut y = body.y() + ((body.height() - total) / 2.0).max(2.0);
        for line in lines.iter().take(3) {
            put_in(
                ctx,
                line,
                rect(body.x() + 10.0, y, body.width() - 20.0, line_h),
                font.clone(),
                p.muted,
                0.5,
                0.5,
            )?;
            y += line_h;
        }
        return Ok(());
    }

    // Flatten result entries into lines, then render the newest lines that fit.
    struct Line {
        text: String,
        level: Severity,
        first: bool,
    }
    let line_h = if compact { 15.5 } else { 17.5 };
    let font_size = if compact { 10.8 } else { 11.8 };
    let n = ((body.height() - 4.0) / line_h).floor().max(1.0) as usize;
    let mut all_lines: Vec<Line> = Vec::new();
    for entry in &state.results {
        for (i, text) in entry.lines(lang).into_iter().enumerate() {
            all_lines.push(Line {
                text,
                level: entry.level,
                first: i == 0,
            });
        }
    }
    let mut lines: Vec<Line> = Vec::new();
    if compact && detail_offset == 0 {
        // In the short stacked pane, keep complete newest entries and fall
        // back to the first line of an entry that does not fully fit, so the
        // green "Chip detected" heading is not replaced by a muted detail
        // line.
        let mut remaining = n;
        let mut picked: Vec<Vec<Line>> = Vec::new();
        for entry in state.results.iter().rev() {
            if remaining == 0 {
                break;
            }
            let entry_lines = entry.lines(lang);
            if entry_lines.is_empty() {
                continue;
            }
            if entry_lines.len() <= remaining {
                let block: Vec<Line> = entry_lines
                    .into_iter()
                    .enumerate()
                    .map(|(i, text)| Line {
                        text,
                        level: entry.level,
                        first: i == 0,
                    })
                    .collect();
                remaining -= block.len();
                picked.push(block);
            } else {
                picked.push(vec![Line {
                    text: entry_lines[0].clone(),
                    level: entry.level,
                    first: true,
                }]);
                break;
            }
        }
        for block in picked.into_iter().rev() {
            lines.extend(block);
        }
    } else {
        let end = all_lines.len().saturating_sub(detail_offset);
        let start = end.saturating_sub(n);
        lines.extend(all_lines[start..end].iter().map(|line| Line {
            text: line.text.clone(),
            level: line.level,
            first: line.first,
        }));
    }
    let text_x = body.x() + 24.0;
    let gutter = if max_scroll_results > 0 { 14.0 } else { 0.0 };
    for (i, line) in lines.iter().enumerate() {
        let y = body.y() + 2.0 + i as f64 * line_h;
        let dot_color = match line.level {
            Severity::Info => p.accent,
            Severity::Ok => p.green,
            Severity::Warn => p.amber,
            Severity::Error => p.red,
        };
        if line.first {
            let dot_cy = y + line_h / 2.0;
            ctx.fill_ellipse(
                brush(dot_color),
                rect(body.x() + 12.0, dot_cy - 2.5, 5.0, 5.0),
            )?;
        }
        let fg = if !line.first {
            p.muted
        } else {
            match line.level {
                Severity::Info => p.ink_soft,
                Severity::Ok => p.green_text,
                Severity::Warn => p.amber_text,
                Severity::Error => p.red_text,
            }
        };
        let max_w = (body.x() + body.width() - 10.0 - gutter - text_x).max(20.0);
        put_fit(
            ctx,
            &line.text,
            rect(text_x, y, max_w, line_h),
            ui_font_family(),
            line.first,
            font_size,
            9.0,
            fg,
            0.0,
            0.5,
        )?;
    }
    paint_scrollbar(
        ctx,
        layout.results_scrollbar_rect(),
        detail_offset,
        max_scroll_results,
        n,
        state.result_line_count(),
        p,
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Footer: status, two-level progress, speed placeholders, selection summary
// ---------------------------------------------------------------------------

fn fmt_duration(ms: u64, lang: Lang) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else if lang == Lang::Zh {
        format!("{} 分 {:.1} s", ms / 60_000, (ms % 60_000) as f64 / 1000.0)
    } else {
        format!("{} min {:.1} s", ms / 60_000, (ms % 60_000) as f64 / 1000.0)
    }
}

fn fmt_rate(rate_bps: Option<f64>) -> String {
    let Some(rate) = rate_bps.filter(|rate| rate.is_finite() && *rate > 0.0) else {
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

fn fmt_progress_metrics(
    progress: f32,
    elapsed_ms: u64,
    eta_ms: Option<u64>,
    rate_bps: Option<f64>,
    lang: Lang,
) -> String {
    let pct = (progress * 100.0).clamp(0.0, 100.0).round();
    let elapsed = fmt_duration(elapsed_ms, lang);
    let eta = eta_ms
        .map(|ms| fmt_duration(ms, lang))
        .unwrap_or_else(|| "--".to_string());
    let rate = fmt_rate(rate_bps);
    match lang {
        Lang::Zh => format!("{pct:.0}% · 已用时间 {elapsed} · 预计时间 {eta} · 瞬时速率 {rate}"),
        Lang::En => format!("{pct:.0}% · Elapsed {elapsed} · ETA {eta} · Rate {rate}"),
    }
}

fn paint_footer(
    ctx: &mut DrawingContext,
    state: &WorkbenchState,
    layout: &Layout,
    p: &Palette,
    ps: &PaintState,
) -> winio::Result<()> {
    let lang = state.lang;
    let r = layout.footer;
    let compact = layout.compact;
    panel(ctx, r, p)?;

    let row1_cy = r.y() + if compact { 17.0 } else { 20.0 };
    let row2_y = r.y() + if compact { 30.0 } else { 35.0 };
    let row2_h = if compact { 18.0 } else { 17.0 };
    let inner_left = r.x() + 12.0;
    let inner_right = r.x() + r.width() - 12.0;
    let inner_w = inner_right - inner_left;

    // ---- Row 1: status dot/text -----------------------------------------
    let dot_color = if state.uncertain {
        p.red
    } else if state.op.busy() {
        if state.op.stopping { p.red } else { p.accent }
    } else if state.connecting {
        p.accent
    } else if !state.connected {
        p.status_dot_off
    } else if state.notice().is_some() {
        p.amber
    } else {
        p.green
    };
    ctx.fill_ellipse(brush(dot_color), rect(inner_left, row1_cy - 4.0, 8.0, 8.0))?;
    let status_w = (inner_w * 0.28).clamp(210.0, 470.0);
    let status_rect = rect(inner_left + 15.0, row1_cy - 11.0, status_w - 15.0, 22.0);
    let status_text = if state.connected {
        match state.connection_summary(lang) {
            Some(summary) => format!("{} · {summary}", tr(lang, Key::StatusOnline)),
            None => tr(lang, Key::StatusOnline).to_string(),
        }
    } else if state.connecting {
        tr(lang, Key::StatusConnecting).to_string()
    } else {
        tr(lang, Key::StatusOfflineHint).to_string()
    };
    put_fit(
        ctx,
        &status_text,
        status_rect,
        ui_font_family(),
        false,
        12.0,
        9.2,
        if state.uncertain {
            p.red_text
        } else {
            p.ink_soft
        },
        0.0,
        0.5,
    )?;

    // ---- Row 1: two-level progress + metrics ----------------------------
    let cancel_rect = layout.footer_cancel_rect();
    let footer_activity = match &state.footer_text {
        crate::model::FooterText::Default => {
            if state.connected {
                tr(lang, Key::StatusReady).to_string()
            } else {
                String::new()
            }
        }
        other => other.text(lang),
    };
    let activity_w = if footer_activity.is_empty() {
        0.0
    } else if compact {
        96.0
    } else {
        150.0
    };
    let metrics_w = if compact { 235.0 } else { 390.0 };
    let prog_x = inner_left + status_w + 12.0;
    let row_right = (cancel_rect.x() - 8.0 - activity_w).min(inner_right);
    let prog_w = (row_right - metrics_w - 14.0 - prog_x).max(120.0);
    let busy = state.op.busy();
    let stopping = state.op.stopping;
    let active_display = busy || state.op.active();
    let dash = tr(lang, Key::Dash);

    let chip_size = state
        .op
        .chip_size
        .filter(|size| *size > 0)
        .or_else(|| state.selected_chip_info().map(|chip| chip.size_bytes))
        .unwrap_or(0);
    let overall_offset = state.op.offset.map(|offset| {
        if chip_size > 0 {
            offset.min(chip_size)
        } else {
            offset
        }
    });
    let (overall_pct, overall_fill) = match (overall_offset, chip_size > 0) {
        (Some(offset), true) => {
            let fraction = (offset as f64 / chip_size as f64).clamp(0.0, 1.0);
            (fraction * 100.0, fraction)
        }
        _ => (0.0, 0.0),
    };
    let mut overall_label = if chip_size > 0 {
        if let Some(offset) = overall_offset {
            format!(
                "{} {overall_pct:.1}% · 0x{offset:X} / 0x{chip_size:X}",
                tr(lang, Key::UiProgressOverall)
            )
        } else {
            format!(
                "{} -- · 0x0 / 0x{chip_size:X}",
                tr(lang, Key::UiProgressOverall)
            )
        }
    } else {
        format!("{} --", tr(lang, Key::UiProgressOverall))
    };
    if let Some(segment) = state.op.segment {
        let end = segment.offset.saturating_add(segment.len);
        overall_label.push_str(&match lang {
            Lang::Zh => format!(" · RMW段 0x{:X} - 0x{:X}", segment.offset, end),
            Lang::En => format!(" · RMW segment 0x{:X} - 0x{:X}", segment.offset, end),
        });
    }

    let total_w = (prog_w * 0.54).floor();
    let chunk_x = prog_x + total_w + 14.0;
    let chunk_w = (prog_w - total_w - 14.0).max(80.0);
    let label_y = r.y() + if compact { 2.0 } else { 3.0 };
    let label_h = 12.0;
    put_fit(
        ctx,
        &overall_label,
        rect(prog_x, label_y, total_w, label_h),
        ui_font_family(),
        false,
        9.5,
        8.2,
        if busy { p.ink_soft } else { p.muted },
        0.0,
        0.5,
    )?;

    let chunk = if active_display {
        state.op.chunk_progress() as f64
    } else {
        0.0
    };
    let chunk_text = if active_display {
        let (cur, total) = state.op.phase();
        if total > 1 {
            format!("{cur}/{total} {}%", (chunk * 100.0).round() as u32)
        } else {
            format!("{}%", (chunk * 100.0).round() as u32)
        }
    } else {
        dash.to_string()
    };
    let chunk_label = format!("{} {}", tr(lang, Key::CurrentBlock), chunk_text);
    put_fit(
        ctx,
        &chunk_label,
        rect(chunk_x, label_y, chunk_w, label_h),
        ui_font_family(),
        false,
        9.5,
        8.2,
        p.muted,
        0.0,
        0.5,
    )?;

    let bar_h = if compact { 7.0 } else { 8.0 };
    let bar_y = r.y() + if compact { 15.0 } else { 18.0 };
    let track = rect(prog_x, bar_y, total_w, bar_h);
    draw_progress_bar(ctx, track, overall_fill, active_display, stopping, p)?;
    if chip_size > 0
        && let Some(segment) = state.op.segment
    {
        let start = ((segment.offset.min(chip_size) as f64 / chip_size as f64) * total_w)
            .clamp(0.0, total_w);
        let end = (((segment.offset.saturating_add(segment.len)).min(chip_size) as f64
            / chip_size as f64)
            * total_w)
            .clamp(0.0, total_w);
        let seg_w = (end - start).max(2.0).min(total_w - start);
        if seg_w > 0.0 {
            ctx.fill_rect(brush(p.amber), rect(prog_x + start, bar_y, seg_w, bar_h))?;
        }
    }
    let ctrack = rect(chunk_x, bar_y, chunk_w, bar_h);
    draw_progress_bar(ctx, ctrack, chunk, active_display, stopping, p)?;

    // Metrics: percentage / elapsed / ETA / instantaneous rate.
    let metrics_text = fmt_progress_metrics(
        state.op.chunk_progress(),
        state.op.elapsed_ms(),
        state.op.eta_ms(),
        state.op.rate_bps(),
        lang,
    );
    let metrics_cy = bar_y + bar_h / 2.0;
    let m_right = row_right;
    let m_left = (row_right - metrics_w).max(prog_x + prog_w + 8.0);
    let avail = (m_right - m_left).max(40.0);
    let (mfont, mfit) = fit_text(
        ctx,
        ui_font_family(),
        false,
        if compact { 10.2 } else { 11.0 },
        8.4,
        &metrics_text,
        avail,
    );
    let mw = measure_w(ctx, &mfont, &mfit);
    let mx = (m_right - mw).max(m_left);
    put(
        ctx,
        &mfit,
        mx,
        metrics_cy - measure_size(ctx, &mfont, &mfit).height / 2.0,
        mfont,
        p.ink_soft,
    )?;

    if !footer_activity.is_empty() {
        put_fit(
            ctx,
            &footer_activity,
            rect(
                cancel_rect.x() - 8.0 - activity_w,
                label_y,
                activity_w,
                row2_y - label_y - 2.0,
            ),
            ui_font_family(),
            false,
            11.0,
            9.0,
            p.ink_soft,
            1.0,
            0.5,
        )?;
    }

    // Footer cancel button (disabled for firmware updates / already stopping).
    let cancel_enabled = busy && state.op.kind != Some(OpKind::Firmware) && !stopping;
    let (cbg, cborder, cfg) = if cancel_enabled {
        if ps.hover == HoverTarget::FooterCancel {
            (p.border_strong, p.border_strong, p.ink)
        } else {
            (p.panel_alt, p.border_strong, p.ink)
        }
    } else {
        (blend(p.panel, p.panel_alt, 0.35), p.border, p.dim)
    };
    let (cfont, cfit) = fit_text(
        ctx,
        ui_font_family(),
        true,
        11.5,
        9.2,
        tr(lang, Key::CancelLabel),
        cancel_rect.width() - 10.0,
    );
    draw_button(ctx, cancel_rect, &cfit, cbg, cborder, cfg, cfont)?;

    // ---- Row 2: selection range / raw bytes / CRC32 ---------------------
    let row2_rect = rect(inner_left, row2_y, inner_w, row2_h);
    if let Some(info) = state.selection_info() {
        let mut raw = String::new();
        for i in 0..info.raw_count {
            if i > 0 {
                raw.push(' ');
            }
            raw.push_str(&format!("{:02X}", info.raw[i]));
        }
        if info.len > info.raw_count {
            raw.push_str(" …");
        }
        let pending_text = info
            .pending_high
            .map(|high| match lang {
                Lang::Zh => format!(" · 高半字节 {high:X}_"),
                Lang::En => format!(" · high nibble {high:X}_"),
            })
            .unwrap_or_default();
        let scope = match state.tab {
            crate::model::RegionTab::Spare => " · spare".to_string(),
            crate::model::RegionTab::Security => state
                .security_current()
                .map(|reg| format!(" · {} {}", tr(lang, Key::SecurityTitle), reg.number))
                .unwrap_or_default(),
            crate::model::RegionTab::Main => String::new(),
        };
        let ascii: String = info.raw[..info.raw_count]
            .iter()
            .map(|b| {
                if (0x20..=0x7E).contains(b) {
                    *b as char
                } else {
                    '.'
                }
            })
            .collect();
        let crc_text = if info.len <= 4096 {
            format!(" · CRC32 0x{:08X}", info.crc32)
        } else {
            String::new()
        };
        let text = format!(
            "{} {} – {} · {} B{} · {} {} · ASCII {}{}{}",
            tr(lang, Key::SelectionLabel),
            fmt_addr(info.start as u64),
            fmt_addr(info.end_inclusive as u64),
            info.len,
            scope,
            tr(lang, Key::RawLabel),
            raw,
            ascii,
            crc_text,
            pending_text
        );
        put_fit(
            ctx,
            &text,
            row2_rect,
            ui_font_family(),
            false,
            if compact { 11.2 } else { 11.5 },
            9.2,
            p.ink_soft,
            0.0,
            0.5,
        )?;
    } else {
        put_fit(
            ctx,
            tr(lang, Key::NoSelectionHint),
            row2_rect,
            ui_font_family(),
            false,
            if compact { 11.0 } else { 11.3 },
            9.0,
            p.muted,
            0.0,
            0.5,
        )?;
    }
    Ok(())
}

fn draw_progress_bar(
    ctx: &mut DrawingContext,
    track: Rect,
    value: f64,
    busy: bool,
    stopping: bool,
    p: &Palette,
) -> winio::Result<()> {
    let rad = track.height() / 2.0;
    ctx.fill_round_rect(brush(p.progress_track), track, Size::new(rad, rad))?;
    if busy && value > 0.0 {
        let v = value.clamp(0.0, 1.0);
        let w = (track.width() * v).max(track.height());
        let fill_color = if stopping {
            p.red
        } else if v >= 1.0 {
            p.progress_fill_done
        } else {
            p.progress_fill
        };
        ctx.fill_round_rect(
            brush(fill_color),
            rect(track.x(), track.y(), w, track.height()),
            Size::new(rad, rad),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_formatting_is_stable() {
        assert_eq!(fmt_duration(0, Lang::Zh), "0 ms");
        assert_eq!(fmt_duration(1250, Lang::Zh), "1.2 s");
        assert_eq!(fmt_duration(65_400, Lang::Zh), "1 分 5.4 s");
        assert_eq!(fmt_duration(65_400, Lang::En), "1 min 5.4 s");
        assert_eq!(fmt_rate(None), "--");
        assert_eq!(fmt_rate(Some(1536.0)), "1.50 KiB/s");
        assert_eq!(fmt_rate(Some(12.0 * 1024.0 * 1024.0)), "12.0 MiB/s");
    }

    #[test]
    fn progress_metrics_match_legacy_bilingual_format() {
        assert_eq!(
            fmt_progress_metrics(0.63, 1250, Some(65_400), Some(1536.0), Lang::Zh),
            "63% · 已用时间 1.2 s · 预计时间 1 分 5.4 s · 瞬时速率 1.50 KiB/s"
        );
        assert_eq!(
            fmt_progress_metrics(1.0, 0, None, None, Lang::En),
            "100% · Elapsed 0 ms · ETA -- · Rate --"
        );
    }

    #[test]
    fn color_helpers_clamp() {
        let c = Rgba::rgb(100, 100, 100);
        assert_eq!(darken(c, 1.0), Rgba::rgb(0, 0, 0));
        assert_eq!(lighten(c, 1.0), Rgba::rgb(255, 255, 255));
        assert_eq!(blend(c, c, 0.5), c);
    }

    #[test]
    fn tool_colors_follow_semantic_roles() {
        let p = &crate::theme::DARK;
        // Green auto program only when enabled.
        let (bg, _, fg) = tool_colors(Tool::Auto, true, false, false, false, p);
        assert_eq!(bg, p.green);
        assert_eq!(fg, Rgba::rgb(255, 255, 255));
        let (bg, _, _) = tool_colors(Tool::Auto, false, false, false, false, p);
        assert_eq!(bg, p.green_disabled_bg);
        // Erase uses the red-tinted surface when enabled.
        let (bg, border, fg) = tool_colors(Tool::Erase, true, false, false, false, p);
        assert_eq!(bg, p.erase_bg);
        assert_eq!(border, p.erase_border);
        assert_eq!(fg, p.red_text);
        // Stop uses the filled red surface.
        let (bg, border, _) = tool_colors(Tool::Stop, true, false, false, false, p);
        assert_eq!(bg, p.stop_bg);
        assert_eq!(border, p.stop_border);
        // Light mapping keeps the same roles with different pixels.
        let lp = &crate::theme::LIGHT;
        assert_ne!(
            tool_colors(Tool::Auto, true, false, false, false, lp).0,
            p.green
        );
        assert_ne!(
            tool_colors(Tool::Erase, true, false, false, false, lp).0,
            p.erase_bg
        );
    }
}
