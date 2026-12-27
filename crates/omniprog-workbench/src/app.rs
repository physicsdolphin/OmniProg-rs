// SPDX-License-Identifier: GPL-3.0-or-later
//! Winio component that wires the native widgets, painted canvas and the
//! platform-neutral [`WorkbenchState`] together.

use std::path::PathBuf;
use std::time::Duration;

use futures_util::StreamExt;
use winio::prelude::*;

use crate::hex::{HEX_ROW_BYTES, HexMetrics, HexSide, HitArea, NavKey};
use crate::i18n::{FileUiError, Key, LogMsg, Severity, UiError, tr};
use crate::layout::{self, Layout, LayoutFlags, OverlayKind, RectExt};
use crate::menu::{AppMenu, MenuEvent};
use crate::model::{
    Action, AutoStepChoice, Config, FillField, FillMode, OpKind, Overlay, RangeMode, RegionTab,
    TICK_MS, Tool, TransportChoice, UiAction, WorkbenchState,
};
use crate::paint::{self, HoverTarget, PaintState};
use crate::platform::{self, ButtonStyle};
use crate::shortcuts::{self, KeyId, Mods, Platform};
use crate::theme::Theme;

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

pub enum MainMessage {
    Close,
    Resize,
    ThemeChanged,
    MenuAction(Action),
    MenuToggle(Action),
    InterfaceCombo,
    ProfileCombo,
    DeviceCombo,
    ChannelCombo,
    SpeedCombo,
    VccCombo,
    FamilyCombo,
    SearchChanged,
    CandidatePicked,
    DetectionCandidatePicked,
    FindClick,
    LangClick,
    DetectClick,
    DetectNorClick,
    DetectNandClick,
    ProbeI2cClick,
    AutoClick,
    ConnectClick,
    DisconnectClick,
    RefreshClick,
    PinClick,
    TrainClick,
    FirmwareClick,
    ReadBoostChanged,
    WriteBoostChanged,
    BenchmarkClick,
    ChipDetailsClick,
    AutoIdChanged,
    AutoEraseChanged,
    AutoBlankChanged,
    AutoWriteChanged,
    AutoVerifyChanged,
    StartAutoClick,
    SecurityReadClick,
    SecurityWriteClick,
    SecurityEraseClick,
    FillFieldChanged(FillField),
    PatternDwordChanged,
    PatternValueChanged,
    OptionChanged,
    OffsetChanged,
    LengthChanged,
    CanvasMouseMove(Point),
    CanvasMouseDown(MouseButton),
    CanvasMouseUp(MouseButton),
    CanvasWheel(Vector),
    CanvasKeyDown(KeyCode),
    CanvasKeyUp(KeyCode),
    CanvasKeyChar(char),
    Tick,
}

// ---------------------------------------------------------------------------
// Native widget group (kept separate from Canvas for disjoint borrows)
// ---------------------------------------------------------------------------

struct Widgets {
    combo_interface: Child<ComboBox>,
    combo_profile: Child<ComboBox>,
    combo_device: Child<ComboBox>,
    btn_auto: Child<Button>,
    btn_connect: Child<Button>,
    btn_disconnect: Child<Button>,
    btn_refresh: Child<Button>,
    btn_pin: Child<Button>,
    btn_lang: Child<Button>,
    combo_channel: Child<ComboBox>,
    btn_train: Child<Button>,
    combo_speed: Child<ComboBox>,
    check_read_boost: Child<CheckBox>,
    check_write_boost: Child<CheckBox>,
    combo_vcc: Child<ComboBox>,
    btn_firmware: Child<Button>,

    btn_detect: Child<Button>,
    combo_type: Child<ComboBox>,
    edit_search: Child<Edit>,
    btn_find: Child<Button>,
    btn_detect_nor: Child<Button>,
    btn_detect_nand: Child<Button>,
    btn_detect_i2c: Child<Button>,
    combo_detection_candidates: Child<ComboBox>,
    list_candidates: Child<ListBox>,
    btn_chip_details: Child<Button>,
    check_verify: Child<CheckBox>,
    check_diff: Child<CheckBox>,
    check_skip: Child<CheckBox>,
    btn_benchmark: Child<Button>,

    edit_offset: Child<Edit>,
    edit_length: Child<Edit>,

    check_auto_id: Child<CheckBox>,
    check_auto_erase: Child<CheckBox>,
    check_auto_blank: Child<CheckBox>,
    check_auto_write: Child<CheckBox>,
    check_auto_verify: Child<CheckBox>,
    btn_start_auto: Child<Button>,

    btn_sec_read: Child<Button>,
    btn_sec_write: Child<Button>,
    btn_sec_erase: Child<Button>,

    fill_offset: Child<Edit>,
    fill_length: Child<Edit>,
    fill_start: Child<Edit>,
    fill_end: Child<Edit>,
    fill_value: Child<Edit>,

    check_pattern_dword: Child<CheckBox>,
    edit_pattern_value: Child<Edit>,
}

fn style_widgets(w: &Widgets) {
    platform::style_button(&*w.btn_auto, ButtonStyle::Primary);
    platform::style_button(&*w.btn_connect, ButtonStyle::Primary);
    platform::style_button(&*w.btn_disconnect, ButtonStyle::Neutral);
    platform::style_button(&*w.btn_lang, ButtonStyle::Subdued);
    platform::style_button(&*w.btn_find, ButtonStyle::Subdued);
    platform::style_button(&*w.btn_detect, ButtonStyle::Primary);
    platform::style_button(&*w.btn_detect_nor, ButtonStyle::Subdued);
    platform::style_button(&*w.btn_detect_nand, ButtonStyle::Subdued);
    platform::style_button(&*w.btn_detect_i2c, ButtonStyle::Subdued);
    platform::style_button(&*w.btn_refresh, ButtonStyle::Subdued);
    platform::style_button(&*w.btn_pin, ButtonStyle::Subdued);
    platform::style_button(&*w.btn_train, ButtonStyle::Primary);
    platform::style_button(&*w.btn_firmware, ButtonStyle::Danger);
    platform::style_button(&*w.btn_chip_details, ButtonStyle::Subdued);
    platform::style_button(&*w.btn_benchmark, ButtonStyle::Subdued);
    platform::style_button(&*w.btn_start_auto, ButtonStyle::Primary);
    platform::style_button(&*w.btn_sec_read, ButtonStyle::Neutral);
    platform::style_button(&*w.btn_sec_write, ButtonStyle::Neutral);
    platform::style_button(&*w.btn_sec_erase, ButtonStyle::Danger);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VisibilityState {
    main: bool,
    xtw: bool,
    auto_panel: bool,
    detection_candidates: bool,
    security: bool,
    fill: bool,
    fill_offset_length: bool,
    fill_start_end: bool,
    pattern: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EnabledState {
    interface: bool,
    profile: bool,
    device: bool,
    auto_: bool,
    connect: bool,
    disconnect: bool,
    refresh: bool,
    pin: bool,
    channel: bool,
    speed: bool,
    train: bool,
    read_boost: bool,
    write_boost: bool,
    vcc: bool,
    firmware: bool,
    detect: bool,
    detect_nor: bool,
    detect_nand: bool,
    detect_i2c: bool,
    detection_candidates: bool,
    chip_type: bool,
    search: bool,
    find: bool,
    list: bool,
    chip_details: bool,
    opt_verify: bool,
    opt_diff: bool,
    opt_skip: bool,
    benchmark: bool,
    offset: bool,
    length: bool,
    auto_id: bool,
    auto_erase: bool,
    auto_blank: bool,
    auto_write: bool,
    auto_verify: bool,
    start_auto: bool,
    sec_read: bool,
    sec_write: bool,
    sec_erase: bool,
    fill: bool,
    pattern: bool,
}

struct SyncCache {
    lang: Option<crate::i18n::Lang>,
    device_rev: Option<u64>,
    interface_lang: Option<u8>,
    profile_key: Option<(usize, u8)>,
    vcc_lang: Option<u8>,
    channel_items: Option<(u64, u8)>,
    speed_items: Option<(u64, u8)>,
    family_lang: Option<u8>,
    list_items: Option<(u64, u8)>,
    detection_items: Option<String>,
    pattern_hint: Option<(bool, u8)>,
    boost_tips: Option<(u8, bool)>,
    options_compact: Option<bool>,
    enabled: Option<EnabledState>,
    visibility: Option<VisibilityState>,
    menu_sig: Option<u64>,
}

impl SyncCache {
    fn new() -> Self {
        Self {
            lang: None,
            device_rev: None,
            interface_lang: None,
            profile_key: None,
            vcc_lang: None,
            channel_items: None,
            speed_items: None,
            family_lang: None,
            list_items: None,
            detection_items: None,
            pattern_hint: None,
            boost_tips: None,
            options_compact: None,
            enabled: None,
            visibility: None,
            menu_sig: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PaneScroll {
    Log,
    Results,
}

#[derive(Clone, Copy, Debug)]
struct HexScrollDrag {
    side: HexSide,
    grab_offset: f64,
}

/// Window-space anchor captured when a HEX byte row is pressed, matching the
/// legacy `HexDragState` (drag selection is computed from the press origin
/// rather than from the current scroll position).
#[derive(Clone, Copy, Debug)]
struct HexDragAnchor {
    side: HexSide,
    row_start: usize,
    cell_width: f64,
    origin_x: f64,
    origin_y: f64,
    press_point: Point,
    press_global: Option<(f64, f64)>,
}

pub struct MainModel {
    window: Child<Window>,
    canvas: Child<Canvas>,
    menu: Child<AppMenu>,
    timer: Child<Timer>,
    clipboard: Child<Clipboard>,
    w: Widgets,
    state: WorkbenchState,
    theme: Theme,
    caches: SyncCache,
    last_layout: Option<Layout>,
    last_metrics: Option<HexMetrics>,
    pointer: Option<Point>,
    last_mouse: Point,
    shift_down: bool,
    ctrl_down: bool,
    alt_down: bool,
    super_down: bool,
    /// Set when a Cmd/Ctrl shortcut was handled on key-down so the matching
    /// character event (Qt emits control chars, AppKit suppresses them) is
    /// not applied a second time.
    shortcut_char_consumed: bool,
    hover: HoverTarget,
    last_tooltip: Option<String>,
    pressed_tool: Option<Tool>,
    scroll_drag: Option<PaneScroll>,
    hex_scroll_drag: Option<HexScrollDrag>,
    hex_drag: Option<HexDragAnchor>,
}

impl Component for MainModel {
    type Error = winio::Error;
    type Event = ();
    type Init<'a> = Config;
    type Message = MainMessage;

    async fn init(init: Self::Init<'_>, _sender: &ComponentSender<Self>) -> winio::Result<Self> {
        let config = init;
        let state = WorkbenchState::new(config.clone());
        let lang = state.lang;
        let theme = platform::init_theme();
        let title = tr(lang, Key::AppTitle);
        let size = Size::new(config.width, config.height);

        init! {
            window: Window = (()) => {
                text: title,
                size: size,
                loc: Point::new(0.0, 0.0),
            },
            canvas: Canvas = (&window),
            menu: AppMenu = ((BorrowedWindow::from(&window), lang)),
            timer: Timer = (Duration::from_millis(TICK_MS)),
            clipboard: Clipboard = (()),

            combo_interface: ComboBox = (&window),
            combo_profile: ComboBox = (&window),
            combo_device: ComboBox = (&window),
            btn_auto: Button = (&window) => { text: tr(lang, Key::AutoConnect) },
            btn_connect: Button = (&window) => { text: tr(lang, Key::Connect) },
            btn_disconnect: Button = (&window) => { text: tr(lang, Key::Disconnect) },
            btn_refresh: Button = (&window) => { text: tr(lang, Key::Refresh) },
            btn_pin: Button = (&window) => { text: tr(lang, Key::PinOff) },
            btn_lang: Button = (&window) => { text: tr(lang, Key::LangSwitch) },
            combo_channel: ComboBox = (&window),
            btn_train: Button = (&window) => { text: tr(lang, Key::Train) },
            combo_speed: ComboBox = (&window),
            check_read_boost: CheckBox = (&window) => { text: tr(lang, Key::ReadBoost), checked: state.read_boost_enabled },
            check_write_boost: CheckBox = (&window) => { text: tr(lang, Key::WriteBoost), checked: state.write_boost_enabled },
            combo_vcc: ComboBox = (&window),
            btn_firmware: Button = (&window) => { text: tr(lang, Key::FwUpgradeShort) },

            btn_detect: Button = (&window) => { text: tr(lang, Key::DetectChip) },
            combo_type: ComboBox = (&window),
            edit_search: Edit = (&window) => { hint: tr(lang, Key::SearchHint) },
            btn_find: Button = (&window) => { text: tr(lang, Key::Find) },
            btn_detect_nor: Button = (&window) => { text: tr(lang, Key::DetectNorButton) },
            btn_detect_nand: Button = (&window) => { text: tr(lang, Key::DetectNandButton) },
            btn_detect_i2c: Button = (&window) => { text: tr(lang, Key::ProbeI2cButton) },
            combo_detection_candidates: ComboBox = (&window),
            list_candidates: ListBox = (&window),
            btn_chip_details: Button = (&window) => { text: tr(lang, Key::InfoLabel) },
            check_verify: CheckBox = (&window) => { text: tr(lang, Key::OptVerify), checked: state.options.verify_after_write },
            check_diff: CheckBox = (&window) => { text: tr(lang, Key::OptDiff), checked: state.options.differential_write },
            check_skip: CheckBox = (&window) => { text: tr(lang, Key::OptSkip), checked: state.options.skip_blank },
            btn_benchmark: Button = (&window) => { text: tr(lang, Key::Benchmark) },

            edit_offset: Edit = (&window) => { text: state.offset_text.clone(), hint: "0x00000000" },
            edit_length: Edit = (&window) => { text: state.length_text.clone(), hint: "0x00010000" },

            check_auto_id: CheckBox = (&window) => { text: tr(lang, Key::AutoIdCheck), checked: state.auto_steps.id_check },
            check_auto_erase: CheckBox = (&window) => { text: tr(lang, Key::AutoErase), checked: state.auto_steps.erase },
            check_auto_blank: CheckBox = (&window) => { text: tr(lang, Key::AutoBlank), checked: state.auto_steps.blank },
            check_auto_write: CheckBox = (&window) => { text: tr(lang, Key::AutoWrite), checked: state.auto_steps.write },
            check_auto_verify: CheckBox = (&window) => { text: tr(lang, Key::AutoVerify), checked: state.auto_steps.verify },
            btn_start_auto: Button = (&window) => { text: tr(lang, Key::AutoStart) },

            btn_sec_read: Button = (&window) => { text: tr(lang, Key::SecRead) },
            btn_sec_write: Button = (&window) => { text: tr(lang, Key::SecWrite) },
            btn_sec_erase: Button = (&window) => { text: tr(lang, Key::SecErase) },

            fill_offset: Edit = (&window) => { hint: "0x00000000" },
            fill_length: Edit = (&window) => { hint: "0x00000100" },
            fill_start: Edit = (&window) => { hint: "0x00000000" },
            fill_end: Edit = (&window) => { hint: "0x00000100" },
            fill_value: Edit = (&window) => { hint: "FF" },

            check_pattern_dword: CheckBox = (&window) => { text: tr(lang, Key::PatternDword) },
            edit_pattern_value: Edit = (&window) => { hint: tr(lang, Key::PatternHintByte) },
        }

        // Populate combos/lists.
        combo_interface.set_items(state.interface_labels())?;
        combo_interface.set_selection(state.interface_selection())?;
        combo_profile.set_items(state.profile_labels())?;
        combo_profile.set_selection(
            state
                .profile_index
                .min(state.profile_labels().len().saturating_sub(1)),
        )?;
        combo_device.set_items(state.fork_device_labels())?;
        combo_device.set_selection(state.device_combo_selection())?;
        combo_channel.set_items(state.channel_labels())?;
        combo_channel.set_selection(state.channel_index)?;
        combo_speed.set_items(state.speed_labels())?;
        combo_speed.set_selection(state.speed_selector_index())?;
        combo_vcc.set_items(state.vcc_labels())?;
        combo_vcc.set_selection(state.vcc_index)?;
        combo_type.set_items(state.family_labels())?;
        combo_type.set_selection(state.family_index)?;
        combo_type.set_tooltip(tr(lang, Key::Type))?;
        combo_detection_candidates.set_items(state.detection_candidate_labels())?;
        list_candidates.set_items(state.candidate_labels())?;
        let desired = state
            .selected_chip
            .and_then(|chip| state.candidates.iter().position(|&c| c == chip));
        sync_list_selection(&mut list_candidates, desired)?;
        check_verify.set_tooltip(tr(lang, Key::OptVerifyHint))?;
        check_diff.set_tooltip(tr(lang, Key::OptDiffHint))?;
        check_skip.set_tooltip(tr(lang, Key::OptSkipHint))?;

        combo_interface.set_tooltip(tr(lang, Key::Interface))?;
        combo_profile.set_tooltip(tr(lang, Key::Profile))?;
        combo_device.set_tooltip(tr(lang, Key::Device))?;
        combo_channel.set_tooltip(tr(lang, Key::ChannelXtwTip))?;
        combo_speed.set_tooltip(tr(lang, Key::SpeedTip))?;
        combo_vcc.set_tooltip(tr(lang, Key::Vcc))?;
        btn_train.set_tooltip(tr(lang, Key::TrainTip))?;
        check_read_boost.set_tooltip(tr(lang, Key::ReadBoostTip))?;
        check_write_boost.set_tooltip(tr(lang, Key::WriteBoostTip))?;
        btn_firmware.set_tooltip(tr(lang, Key::FirmwareTip))?;
        btn_pin.set_tooltip(tr(lang, Key::MiAlwaysOnTop))?;
        btn_chip_details.set_tooltip(tr(lang, Key::ChipDetailsTitle))?;
        btn_benchmark.set_tooltip(tr(lang, Key::BenchmarkTip))?;
        btn_detect.set_tooltip(shortcuts::tooltip_with_shortcut(
            tr(lang, Key::DetectChip),
            Action::DetectChip,
            Platform::current(),
        ))?;
        btn_detect_nor.set_tooltip(tr(lang, Key::DetectNor))?;
        btn_detect_nand.set_tooltip(tr(lang, Key::DetectNand))?;
        btn_detect_i2c.set_tooltip(tr(lang, Key::ProbeI2c))?;
        btn_connect.set_tooltip(shortcuts::tooltip_with_shortcut(
            tr(lang, Key::Connect),
            Action::Connect,
            Platform::current(),
        ))?;
        btn_disconnect.set_tooltip(shortcuts::tooltip_with_shortcut(
            tr(lang, Key::Disconnect),
            Action::Disconnect,
            Platform::current(),
        ))?;
        btn_refresh.set_tooltip(shortcuts::tooltip_with_shortcut(
            tr(lang, Key::Refresh),
            Action::RefreshDevices,
            Platform::current(),
        ))?;
        edit_search.set_tooltip(shortcuts::tooltip_with_shortcut(
            tr(lang, Key::SearchHint),
            Action::FocusSearch,
            Platform::current(),
        ))?;
        edit_offset.set_tooltip(shortcuts::tooltip_with_shortcut(
            tr(lang, Key::OffsetLabel),
            Action::DefineBlock,
            Platform::current(),
        ))?;
        edit_length.set_tooltip(tr(lang, Key::LengthLabel))?;
        btn_lang.set_tooltip(tr(
            lang,
            if lang == crate::i18n::Lang::Zh {
                Key::LangTipToEn
            } else {
                Key::LangTipToZh
            },
        ))?;

        platform::install_search_enter(&*edit_search);
        platform::apply_window_icon(&*window);
        window.show()?;
        platform::set_min_window_size(&*window, min_outer_size(&window)?);
        enforce_min_client_size(&mut window)?;

        let w = Widgets {
            combo_interface,
            combo_profile,
            combo_device,
            btn_auto,
            btn_connect,
            btn_disconnect,
            btn_refresh,
            btn_pin,
            btn_lang,
            combo_channel,
            btn_train,
            combo_speed,
            check_read_boost,
            check_write_boost,
            combo_vcc,
            btn_firmware,
            btn_detect,
            combo_type,
            edit_search,
            btn_find,
            btn_detect_nor,
            btn_detect_nand,
            btn_detect_i2c,
            combo_detection_candidates,
            list_candidates,
            btn_chip_details,
            check_verify,
            check_diff,
            check_skip,
            btn_benchmark,
            edit_offset,
            edit_length,
            check_auto_id,
            check_auto_erase,
            check_auto_blank,
            check_auto_write,
            check_auto_verify,
            btn_start_auto,
            btn_sec_read,
            btn_sec_write,
            btn_sec_erase,
            fill_offset,
            fill_length,
            fill_start,
            fill_end,
            fill_value,
            check_pattern_dword,
            edit_pattern_value,
        };
        style_widgets(&w);
        Ok(Self {
            window,
            canvas,
            menu,
            timer,
            clipboard,
            w,
            state,
            theme,
            caches: SyncCache::new(),
            last_layout: None,
            last_metrics: None,
            pointer: None,
            last_mouse: Point::new(0.0, 0.0),
            shift_down: false,
            ctrl_down: false,
            alt_down: false,
            super_down: false,
            shortcut_char_consumed: false,
            hover: HoverTarget::None,
            last_tooltip: None,
            pressed_tool: None,
            scroll_drag: None,
            hex_scroll_drag: None,
            hex_drag: None,
        })
    }

    async fn start(&mut self, sender: &ComponentSender<Self>) -> ! {
        let _ = Timer::start(&mut self.timer);
        start! {
            sender,
            self.window => {
                WindowEvent::Close => MainMessage::Close,
                WindowEvent::Resize => MainMessage::Resize,
                WindowEvent::ThemeChanged => MainMessage::ThemeChanged,
            },
            self.canvas => {
                CanvasEvent::MouseMove(p) => MainMessage::CanvasMouseMove(p),
                CanvasEvent::MouseDown(b) => MainMessage::CanvasMouseDown(b),
                CanvasEvent::MouseUp(b) => MainMessage::CanvasMouseUp(b),
                CanvasEvent::MouseWheel(v) => MainMessage::CanvasWheel(v),
                CanvasEvent::KeyDown(k) => MainMessage::CanvasKeyDown(k),
                CanvasEvent::KeyUp(k) => MainMessage::CanvasKeyUp(k),
                CanvasEvent::KeyChar(c) => MainMessage::CanvasKeyChar(c),
            },
            self.menu => {
                MenuEvent::Action(a) => MainMessage::MenuAction(a),
                MenuEvent::Toggle(a) => MainMessage::MenuToggle(a),
            },
            self.w.combo_interface => { ComboBoxEvent::Select => MainMessage::InterfaceCombo },
            self.w.combo_profile => { ComboBoxEvent::Select => MainMessage::ProfileCombo },
            self.w.combo_device => { ComboBoxEvent::Select => MainMessage::DeviceCombo },
            self.w.btn_auto => { ButtonEvent::Click => MainMessage::AutoClick },
            self.w.btn_connect => { ButtonEvent::Click => MainMessage::ConnectClick },
            self.w.btn_disconnect => { ButtonEvent::Click => MainMessage::DisconnectClick },
            self.w.btn_refresh => { ButtonEvent::Click => MainMessage::RefreshClick },
            self.w.btn_pin => { ButtonEvent::Click => MainMessage::PinClick },
            self.w.btn_lang => { ButtonEvent::Click => MainMessage::LangClick },
            self.w.combo_channel => { ComboBoxEvent::Select => MainMessage::ChannelCombo },
            self.w.btn_train => { ButtonEvent::Click => MainMessage::TrainClick },
            self.w.combo_speed => { ComboBoxEvent::Select => MainMessage::SpeedCombo },
            self.w.check_read_boost => { CheckBoxEvent::Click => MainMessage::ReadBoostChanged },
            self.w.check_write_boost => { CheckBoxEvent::Click => MainMessage::WriteBoostChanged },
            self.w.combo_vcc => { ComboBoxEvent::Select => MainMessage::VccCombo },
            self.w.btn_firmware => { ButtonEvent::Click => MainMessage::FirmwareClick },
            self.w.btn_detect => { ButtonEvent::Click => MainMessage::DetectClick },
            self.w.combo_type => { ComboBoxEvent::Select => MainMessage::FamilyCombo },
            self.w.edit_search => { EditEvent::Change => MainMessage::SearchChanged },
            self.w.btn_find => { ButtonEvent::Click => MainMessage::FindClick },
            self.w.btn_detect_nor => { ButtonEvent::Click => MainMessage::DetectNorClick },
            self.w.btn_detect_nand => { ButtonEvent::Click => MainMessage::DetectNandClick },
            self.w.btn_detect_i2c => { ButtonEvent::Click => MainMessage::ProbeI2cClick },
            self.w.combo_detection_candidates => { ComboBoxEvent::Select => MainMessage::DetectionCandidatePicked },
            self.w.list_candidates => { ListBoxEvent::Select => MainMessage::CandidatePicked },
            self.w.btn_chip_details => { ButtonEvent::Click => MainMessage::ChipDetailsClick },
            self.w.check_verify => { CheckBoxEvent::Click => MainMessage::OptionChanged },
            self.w.check_diff => { CheckBoxEvent::Click => MainMessage::OptionChanged },
            self.w.check_skip => { CheckBoxEvent::Click => MainMessage::OptionChanged },
            self.w.btn_benchmark => { ButtonEvent::Click => MainMessage::BenchmarkClick },
            self.w.edit_offset => { EditEvent::Change => MainMessage::OffsetChanged },
            self.w.edit_length => { EditEvent::Change => MainMessage::LengthChanged },
            self.w.check_auto_id => { CheckBoxEvent::Click => MainMessage::AutoIdChanged },
            self.w.check_auto_erase => { CheckBoxEvent::Click => MainMessage::AutoEraseChanged },
            self.w.check_auto_blank => { CheckBoxEvent::Click => MainMessage::AutoBlankChanged },
            self.w.check_auto_write => { CheckBoxEvent::Click => MainMessage::AutoWriteChanged },
            self.w.check_auto_verify => { CheckBoxEvent::Click => MainMessage::AutoVerifyChanged },
            self.w.btn_start_auto => { ButtonEvent::Click => MainMessage::StartAutoClick },
            self.w.btn_sec_read => { ButtonEvent::Click => MainMessage::SecurityReadClick },
            self.w.btn_sec_write => { ButtonEvent::Click => MainMessage::SecurityWriteClick },
            self.w.btn_sec_erase => { ButtonEvent::Click => MainMessage::SecurityEraseClick },
            self.w.fill_offset => { EditEvent::Change => MainMessage::FillFieldChanged(FillField::Offset) },
            self.w.fill_length => { EditEvent::Change => MainMessage::FillFieldChanged(FillField::Length) },
            self.w.fill_start => { EditEvent::Change => MainMessage::FillFieldChanged(FillField::Start) },
            self.w.fill_end => { EditEvent::Change => MainMessage::FillFieldChanged(FillField::End) },
            self.w.fill_value => { EditEvent::Change => MainMessage::FillFieldChanged(FillField::Value) },
            self.w.check_pattern_dword => { CheckBoxEvent::Click => MainMessage::PatternDwordChanged },
            self.w.edit_pattern_value => { EditEvent::Change => MainMessage::PatternValueChanged },
            self.timer => { TimerEvent::Tick => MainMessage::Tick },
        }
    }

    async fn update_children(&mut self) -> winio::Result<bool> {
        let mut changed = false;
        let r: winio::Result<bool> = update_children!(
            self.window,
            self.canvas,
            self.menu,
            self.timer,
            self.clipboard,
            self.w.combo_interface,
            self.w.combo_profile,
            self.w.combo_device,
            self.w.btn_auto,
            self.w.btn_connect,
            self.w.btn_disconnect,
            self.w.btn_refresh,
            self.w.btn_pin,
            self.w.btn_lang,
            self.w.combo_channel,
        );
        changed |= r?;
        let r: winio::Result<bool> = update_children!(
            self.w.btn_train,
            self.w.combo_speed,
            self.w.check_read_boost,
            self.w.check_write_boost,
            self.w.combo_vcc,
            self.w.btn_firmware,
            self.w.btn_detect,
            self.w.combo_type,
            self.w.edit_search,
            self.w.btn_find,
            self.w.btn_detect_nor,
            self.w.btn_detect_nand,
            self.w.btn_detect_i2c,
            self.w.combo_detection_candidates,
            self.w.list_candidates,
        );
        changed |= r?;
        let r: winio::Result<bool> = update_children!(
            self.w.btn_chip_details,
            self.w.check_verify,
            self.w.check_diff,
            self.w.check_skip,
            self.w.btn_benchmark,
            self.w.edit_offset,
            self.w.edit_length,
            self.w.check_auto_id,
            self.w.check_auto_erase,
            self.w.check_auto_blank,
            self.w.check_auto_write,
            self.w.check_auto_verify,
            self.w.btn_start_auto,
            self.w.btn_sec_read,
        );
        changed |= r?;
        let r: winio::Result<bool> = update_children!(
            self.w.btn_sec_write,
            self.w.btn_sec_erase,
            self.w.fill_offset,
            self.w.fill_length,
            self.w.fill_start,
            self.w.fill_end,
            self.w.fill_value,
            self.w.check_pattern_dword,
            self.w.edit_pattern_value,
        );
        changed |= r?;
        Ok(changed)
    }

    async fn update(
        &mut self,
        message: MainMessage,
        sender: &ComponentSender<Self>,
    ) -> winio::Result<bool> {
        match message {
            MainMessage::Close => {
                if self.state.op.busy() {
                    self.state.request_stop();
                    if self.state.op.kind != Some(crate::model::OpKind::Firmware) {
                        self.state.push_log(Severity::Warn, LogMsg::BusyRefused);
                    }
                    return Ok(true);
                }
                sender.output(());
                Ok(false)
            }
            MainMessage::Resize => {
                enforce_min_client_size(&mut self.window)?;
                Ok(true)
            }
            MainMessage::ThemeChanged => {
                let theme = platform::refresh_theme();
                if theme != self.theme {
                    self.theme = theme;
                    style_widgets(&self.w);
                }
                Ok(true)
            }
            MainMessage::MenuAction(action) | MainMessage::MenuToggle(action) => {
                // Painted overlays are modal like the legacy ContentDialogs;
                // native menu commands must not run underneath them.
                if self.state.overlay.is_open() {
                    return Ok(false);
                }
                self.handle_action(action, sender).await
            }
            MainMessage::InterfaceCombo => {
                let live = self.w.combo_interface.selection()?;
                if let Some(row) = live
                    && let Some(choice) = TransportChoice::from_combo_index(row)
                    && choice.index() != self.state.interface_index
                {
                    let switched = self.state.set_interface_index(choice.index());
                    if !switched {
                        sync_combo_selection(
                            &mut self.w.combo_interface,
                            Some(self.state.interface_selection()),
                        )?;
                    }
                    return Ok(switched);
                }
                Ok(false)
            }
            MainMessage::ProfileCombo => {
                let live = self.w.combo_profile.selection()?;
                if let Some(i) = live
                    && i != self.state.profile_index
                {
                    return Ok(self.state.set_profile_index(i));
                }
                Ok(false)
            }
            MainMessage::DeviceCombo => {
                let live = self.w.combo_device.selection()?;
                if let Some(i) = live
                    && i != self.state.device_combo_selection()
                {
                    return Ok(self.state.select_device_combo(i));
                }
                Ok(false)
            }
            MainMessage::ChannelCombo => {
                let live = self.w.combo_channel.selection()?;
                if let Some(i) = live
                    && i != self.state.channel_index
                {
                    return Ok(self.state.set_channel_index(i));
                }
                Ok(false)
            }
            MainMessage::SpeedCombo => {
                let live = self.w.combo_speed.selection()?;
                if let Some(i) = live
                    && i != self.state.speed_selector_index()
                {
                    return Ok(self.state.set_speed_selector_index(i));
                }
                Ok(false)
            }
            MainMessage::VccCombo => {
                let live = self.w.combo_vcc.selection()?;
                if let Some(i) = live
                    && i != self.state.vcc_index
                {
                    return Ok(self.state.set_vcc_index(i));
                }
                Ok(false)
            }
            MainMessage::FamilyCombo => {
                let live = self.w.combo_type.selection()?;
                if let Some(i) = live {
                    let changed = self.state.set_family_index(i);
                    if !changed {
                        sync_combo_selection(
                            &mut self.w.combo_type,
                            Some(self.state.family_index),
                        )?;
                    }
                    return Ok(changed);
                }
                Ok(false)
            }
            MainMessage::SearchChanged => {
                let text = self.w.edit_search.text()?;
                let changed = self.state.set_search_query(text);
                Ok(changed)
            }
            MainMessage::CandidatePicked => {
                let mut selected = None;
                let len = self.w.list_candidates.len()?;
                for i in 0..len {
                    if self.w.list_candidates.is_selected(i)? {
                        selected = Some(i);
                        break;
                    }
                }
                if let Some(list_idx) = selected
                    && let Some(&chip_idx) = self.state.candidates.get(list_idx)
                    && self.state.selected_chip != Some(chip_idx)
                {
                    self.state.select_candidate_chip(chip_idx);
                    return Ok(true);
                }
                Ok(false)
            }
            MainMessage::DetectionCandidatePicked => {
                let live = self.w.combo_detection_candidates.selection()?;
                if let Some(i) = live {
                    let changed = self.state.select_detection_candidate(i);
                    return Ok(changed);
                }
                Ok(false)
            }
            MainMessage::FindClick => {
                self.state.find_candidates();
                Ok(true)
            }
            MainMessage::DetectClick => {
                self.state.detect_chip();
                Ok(true)
            }
            MainMessage::DetectNorClick => {
                self.state
                    .detect_family(omniprog_core::model::ChipFamily::SpiNor);
                Ok(true)
            }
            MainMessage::DetectNandClick => {
                self.state
                    .detect_family(omniprog_core::model::ChipFamily::SpiNand);
                Ok(true)
            }
            MainMessage::ProbeI2cClick => {
                self.state.probe_i2c();
                Ok(true)
            }
            MainMessage::AutoClick => self.handle_action(Action::AutoConnect, sender).await,
            MainMessage::ConnectClick => self.handle_action(Action::Connect, sender).await,
            MainMessage::DisconnectClick => self.handle_action(Action::Disconnect, sender).await,
            MainMessage::RefreshClick => self.handle_action(Action::RefreshDevices, sender).await,
            MainMessage::PinClick => self.handle_action(Action::ToggleAlwaysOnTop, sender).await,
            MainMessage::LangClick => self.handle_action(Action::ToggleLang, sender).await,
            MainMessage::TrainClick => {
                let _ = self.state.train_spi();
                Ok(true)
            }
            MainMessage::FirmwareClick => {
                self.pick_firmware().await;
                Ok(true)
            }
            MainMessage::ReadBoostChanged => {
                if self.state.op.busy() {
                    return Ok(true);
                }
                let checked = self.w.check_read_boost.is_checked()?;
                let _ = self.state.apply_read_boost_selection(checked);
                Ok(true)
            }
            MainMessage::WriteBoostChanged => {
                if self.state.op.busy() {
                    return Ok(true);
                }
                let checked = self.w.check_write_boost.is_checked()?;
                let _ = self.state.apply_write_boost_selection(checked);
                Ok(true)
            }
            MainMessage::BenchmarkClick => self.handle_action(Action::Benchmark, sender).await,
            MainMessage::ChipDetailsClick => {
                self.handle_action(Action::OpenChipDetails, sender).await
            }
            MainMessage::AutoIdChanged => {
                let checked = self.w.check_auto_id.is_checked()?;
                let _ = self
                    .state
                    .toggle_auto_step(AutoStepChoice::IdCheck, checked);
                Ok(true)
            }
            MainMessage::AutoEraseChanged => {
                let checked = self.w.check_auto_erase.is_checked()?;
                let _ = self.state.toggle_auto_step(AutoStepChoice::Erase, checked);
                Ok(true)
            }
            MainMessage::AutoBlankChanged => {
                let checked = self.w.check_auto_blank.is_checked()?;
                let _ = self.state.toggle_auto_step(AutoStepChoice::Blank, checked);
                Ok(true)
            }
            MainMessage::AutoWriteChanged => {
                let checked = self.w.check_auto_write.is_checked()?;
                let _ = self.state.toggle_auto_step(AutoStepChoice::Write, checked);
                Ok(true)
            }
            MainMessage::AutoVerifyChanged => {
                let checked = self.w.check_auto_verify.is_checked()?;
                let _ = self.state.toggle_auto_step(AutoStepChoice::Verify, checked);
                Ok(true)
            }
            MainMessage::StartAutoClick => self.handle_action(Action::StartAuto, sender).await,
            MainMessage::SecurityReadClick => {
                Ok(self.state.apply_ui_action(UiAction::SecurityRead))
            }
            MainMessage::SecurityWriteClick => {
                Ok(self.state.apply_ui_action(UiAction::SecurityWrite))
            }
            MainMessage::SecurityEraseClick => {
                Ok(self.state.apply_ui_action(UiAction::SecurityErase))
            }
            MainMessage::FillFieldChanged(field) => {
                let text = match field {
                    FillField::Offset => self.w.fill_offset.text()?,
                    FillField::Length => self.w.fill_length.text()?,
                    FillField::Start => self.w.fill_start.text()?,
                    FillField::End => self.w.fill_end.text()?,
                    FillField::Value => self.w.fill_value.text()?,
                };
                Ok(self.state.fill_dialog_set_field(field, text))
            }
            MainMessage::PatternDwordChanged => {
                let checked = self.w.check_pattern_dword.is_checked()?;
                Ok(self.state.pattern_dialog_set_dword(checked))
            }
            MainMessage::PatternValueChanged => {
                let text = self.w.edit_pattern_value.text()?;
                Ok(self.state.pattern_dialog_set_value(text))
            }
            MainMessage::OptionChanged => {
                if self.state.op.busy() {
                    return Ok(true);
                }
                self.state.options.verify_after_write = self.w.check_verify.is_checked()?;
                self.state.options.differential_write = self.w.check_diff.is_checked()?;
                self.state.options.skip_blank = self.w.check_skip.is_checked()?;
                Ok(true)
            }
            MainMessage::OffsetChanged => {
                if self.state.op.busy() {
                    return Ok(true);
                }
                let text = self.w.edit_offset.text()?;
                Ok(self.state.set_offset_text(text))
            }
            MainMessage::LengthChanged => {
                if self.state.op.busy() {
                    return Ok(true);
                }
                let text = self.w.edit_length.text()?;
                Ok(self.state.set_length_text(text))
            }
            MainMessage::Tick => {
                let mut changed = self.state.tick();
                if self.state.active_hex().dragging {
                    if platform::left_button_down() == Some(false) {
                        self.finish_hex_drag();
                    } else {
                        let p = self.last_mouse;
                        changed |= self.extend_hex_drag(p);
                    }
                }
                if platform::take_search_enter() {
                    self.state.find_candidates();
                    return Ok(true);
                }
                Ok(changed)
            }
            MainMessage::CanvasMouseMove(p) => self.on_mouse_move(p).await,
            MainMessage::CanvasMouseDown(b) => {
                self.pointer = Some(self.last_mouse);
                match b {
                    MouseButton::Left => {
                        if !self.state.overlay.is_open() && self.try_scrollbar_press() {
                            return Ok(true);
                        }
                        self.handle_click(sender).await
                    }
                    MouseButton::Right => self.handle_right_click(),
                    _ => Ok(false),
                }
            }
            MainMessage::CanvasMouseUp(b) => {
                if b == MouseButton::Left {
                    let dragging = self.state.active_hex().dragging;
                    let was = dragging
                        || self.pressed_tool.is_some()
                        || self.scroll_drag.take().is_some()
                        || self.hex_scroll_drag.take().is_some();
                    self.finish_hex_drag();
                    self.pressed_tool = None;
                    if was {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            MainMessage::CanvasWheel(v) => Ok(self.on_wheel(v)),
            MainMessage::CanvasKeyDown(k) => self.on_key_down(k, sender).await,
            MainMessage::CanvasKeyUp(k) => {
                match k {
                    KeyCode::Shift => self.shift_down = false,
                    KeyCode::Control => {
                        self.ctrl_down = false;
                        self.shortcut_char_consumed = false;
                    }
                    KeyCode::Alt => self.alt_down = false,
                    KeyCode::Super => {
                        self.super_down = false;
                        self.shortcut_char_consumed = false;
                    }
                    _ => {}
                }
                Ok(false)
            }
            MainMessage::CanvasKeyChar(c) => self.on_key_char(c, sender).await,
        }
    }

    fn render(&mut self, _sender: &ComponentSender<Self>) -> winio::Result<()> {
        let lang = self.state.lang;
        if self.caches.lang != Some(lang) {
            self.window.set_text(tr(lang, Key::AppTitle))?;
        }
        let size = self.window.client_size()?;
        self.canvas.set_rect(Rect::new(Point::zero(), size))?;
        let mut ctx = self.canvas.context()?;

        let cw = {
            let font = Font::builder()
                .family(crate::theme::mono_font_family())
                .size(13.0)
                .build();
            let sz = ctx.measure_str(font, "00")?;
            (sz.width / 2.0).max(4.0)
        };
        let mut tool_widths = [0.0_f64; 12];
        for tool in Tool::ALL {
            let font = Font::builder()
                .family(crate::theme::ui_font_family())
                .size(13.4)
                .bold(true)
                .build();
            let mut w = ctx
                .measure_str(font.clone(), tr(lang, tool.label_key()))?
                .width;
            if tool == Tool::Stop {
                let w2 = ctx.measure_str(font, tr(lang, Key::ToolStopping))?.width;
                w = w.max(w2);
            }
            tool_widths[tool.index()] = (w + 28.0).max(50.0);
        }

        let security_view = self.state.tab == RegionTab::Security;
        let flags = LayoutFlags {
            busy: self.state.op.busy(),
            xtw5: self.state.is_xtw5_interface(),
            force_single: self.state.force_single || security_view,
            has_notice: self.state.visible_notice().is_some(),
            auto_panel: self.state.auto_panel_open,
            security_view,
            security_registers: self.state.security_register_count(),
            spare_available: self.state.spare_available(),
            has_detection: self.state.detection.is_some(),
            multiple_candidates: self.state.detection_candidate_labels().len() > 1,
            overlay: overlay_kind(&self.state.overlay),
            hex_menu: match &self.state.overlay {
                Overlay::HexMenu { x, y } => Some((*x, *y)),
                _ => None,
            },
        };
        let layout = Layout::compute(size, &flags, &tool_widths);
        let panel_rect = layout
            .hex_panel_rect(HexSide::Write)
            .unwrap_or(layout.right.hex);
        let metrics = HexMetrics::compute(cw, panel_rect.width());
        let rows = metrics.view_rows(panel_rect.height()).max(1);
        self.state
            .set_hex_layout(layout.right.single_view, metrics.show_ascii, rows);
        let log_rect = layout.right.bottom.log;
        let log_line_h = if log_rect.height() < 80.0 { 15.5 } else { 19.0 };
        let log_n = ((layout.log_body_rect().height() - 4.0) / log_line_h)
            .floor()
            .max(1.0) as usize;
        let res_rect = layout.right.bottom.results;
        let res_line_h = if res_rect.height() < 80.0 { 15.5 } else { 17.5 };
        let res_n = ((layout.results_body_rect().height() - 4.0) / res_line_h)
            .floor()
            .max(1.0) as usize;
        self.state.set_pane_view_lines(log_n, res_n);

        sync_widgets(&mut self.w, &self.state, &mut self.caches, &layout)?;
        if self.state.chip_list_focus_pending {
            let _ = platform::focus_widget(&*self.w.list_candidates);
            self.state.chip_list_focus_pending = false;
        }

        let menu_sig = compute_menu_sig(&self.state, layout.right.single_view);
        if self.caches.menu_sig != Some(menu_sig) {
            self.menu.sync(&self.state, layout.right.single_view)?;
            self.caches.menu_sig = Some(menu_sig);
        }

        if let Some(p) = self.pointer {
            self.hover = compute_hover(&self.state, &layout, &metrics, p);
        } else {
            self.hover = HoverTarget::None;
        }
        let tooltip = hover_tooltip_text(&self.state, &layout, self.hover);
        self.last_layout = Some(layout.clone());
        self.last_metrics = Some(metrics);

        let ps = PaintState {
            theme: self.theme,
            hover: self.hover,
            pressed_tool: self.pressed_tool,
        };
        paint::paint(&mut ctx, size, &self.state, &layout, &metrics, &ps)?;
        drop(ctx);
        if self.last_tooltip != tooltip {
            self.canvas.set_tooltip(tooltip.as_deref().unwrap_or(""))?;
            self.last_tooltip = tooltip;
        }
        Ok(())
    }
}

fn tool_tip_key(tool: Tool) -> Option<Key> {
    Some(match tool {
        Tool::Open => Key::TipToolOpen,
        Tool::Save => Key::TipToolSave,
        Tool::Auto => Key::TipToolAuto,
        Tool::Read => Key::TipToolRead,
        Tool::Blank => Key::TipToolBlank,
        Tool::Verify => Key::TipToolVerify,
        Tool::Program => Key::TipToolProgram,
        Tool::Erase => Key::TipToolErase,
        Tool::Stop => Key::TipToolStop,
        Tool::Sfdp => Key::TipToolSfdp,
        Tool::BadBlock => Key::TipToolBadBlock,
        Tool::More => Key::TipToolMore,
    })
}

fn hover_tooltip_text(
    state: &WorkbenchState,
    _layout: &Layout,
    target: HoverTarget,
) -> Option<String> {
    let lang = state.lang;
    let platform = Platform::current();
    let (title, shortcut, detail): (String, Option<String>, Option<Key>) = match target {
        HoverTarget::Tool(tool) => {
            let title = if tool == Tool::Stop && state.op.stopping {
                tr(lang, Key::ToolStopping).to_string()
            } else {
                tr(lang, tool.label_key()).to_string()
            };
            let shortcut = if tool == Tool::Stop {
                Some("Esc".to_string())
            } else if tool == Tool::Save {
                shortcuts::chord_for(Action::SaveBuffer, platform)
            } else {
                shortcuts::chord_for(tool.action(), platform)
            };
            (title, shortcut, tool_tip_key(tool))
        }
        HoverTarget::Tab(tab) => {
            let label = match tab {
                RegionTab::Main => tr(lang, Key::TabMain).to_string(),
                RegionTab::Spare => tr(lang, Key::TabSpare).to_string(),
                RegionTab::Security => {
                    let number = state.security_current().map(|reg| reg.number).unwrap_or(1);
                    format!("{} {}", tr(lang, Key::SecurityTitle), number)
                }
            };
            (label, None, Some(Key::TipTab))
        }
        HoverTarget::SecurityTab(index) => {
            let number = state
                .security_regs
                .get(index)
                .map(|reg| reg.number)
                .unwrap_or((index + 1) as u8);
            (
                format!("{} {}", tr(lang, Key::SecurityTitle), number),
                None,
                Some(Key::TipTab),
            )
        }
        HoverTarget::RangeMode => (
            match state.range_mode {
                RangeMode::OffsetLength => tr(lang, Key::RangeModeOffset).to_string(),
                RangeMode::StartEnd => tr(lang, Key::RangeModeStartEnd).to_string(),
            },
            None,
            Some(Key::TipRangeMode),
        ),
        HoverTarget::RangeFill => (
            tr(lang, Key::FillAll).to_string(),
            None,
            Some(Key::TipRangeFill),
        ),
        HoverTarget::RangeJump => (
            tr(lang, Key::Jump).to_string(),
            shortcuts::chord_for(Action::JumpTo, platform),
            Some(Key::TipRangeJump),
        ),
        HoverTarget::RangeCopyReadToWrite => (
            tr(lang, Key::CopyReadToWriteShort).to_string(),
            shortcuts::chord_for(Action::CopyReadToWrite, platform),
            Some(Key::TipRangeCopyToWrite),
        ),
        HoverTarget::LogLatest => (
            tr(lang, Key::UiLatest).to_string(),
            None,
            Some(Key::LogLatestTip),
        ),
        HoverTarget::ResultsLatest => (
            tr(lang, Key::UiLatest).to_string(),
            None,
            Some(Key::ResultsLatestTip),
        ),
        HoverTarget::FooterCancel => (
            tr(lang, Key::CancelLabel).to_string(),
            Some("Esc".to_string()),
            Some(Key::TipFooterCancel),
        ),
        HoverTarget::NoticeClose => (
            tr(lang, Key::CloseLabel).to_string(),
            None,
            Some(Key::TipNoticeClose),
        ),
        HoverTarget::HexTitle(side) => (
            match side {
                HexSide::Write => tr(lang, Key::WriteBuffer),
                HexSide::Read => tr(lang, Key::ChipReadout),
            }
            .to_string(),
            None,
            Some(Key::TipHexSelect),
        ),
        HoverTarget::OverlayClose => (tr(lang, Key::CloseLabel).to_string(), None, None),
        HoverTarget::OverlayInfo => (
            if state.confirm_details {
                tr(lang, Key::ConfirmDetailsHide).to_string()
            } else {
                tr(lang, Key::ConfirmDetailsShow).to_string()
            },
            None,
            None,
        ),
        _ => return None,
    };
    let mut lines = Vec::new();
    match shortcut {
        Some(chord) => lines.push(format!("{title}  [{chord}]")),
        None => lines.push(title),
    }
    if let Some(key) = detail {
        let text = tr(lang, key);
        if !text.is_empty() {
            lines.push(text.to_string());
        }
    }
    Some(lines.join("\n"))
}

fn overlay_kind(overlay: &Overlay) -> OverlayKind {
    match overlay {
        Overlay::None => OverlayKind::None,
        Overlay::Advanced => OverlayKind::Advanced,
        Overlay::More => OverlayKind::More,
        Overlay::Confirm(_) => OverlayKind::Confirm,
        Overlay::Fill(_) => OverlayKind::Fill,
        Overlay::Pattern(_) => OverlayKind::Pattern,
        Overlay::ReadBoostRisk(_) => OverlayKind::ReadBoostRisk,
        Overlay::FirmwareConfirm(_) => OverlayKind::FirmwareConfirm,
        Overlay::ChipDetails => OverlayKind::ChipDetails,
        Overlay::HexMenu { .. } => OverlayKind::HexMenu,
    }
}

// ---------------------------------------------------------------------------
// Native widget synchronisation
// ---------------------------------------------------------------------------

fn min_outer_size(window: &Child<Window>) -> winio::Result<Size> {
    let client = window.client_size()?;
    let outer = window.size()?;
    let chrome_w = (outer.width - client.width).max(0.0);
    let chrome_h = (outer.height - client.height).max(0.0);
    Ok(Size::new(
        layout::MIN_WINDOW_WIDTH + chrome_w,
        layout::MIN_WINDOW_HEIGHT + chrome_h,
    ))
}

fn enforce_min_client_size(window: &mut Child<Window>) -> winio::Result<()> {
    let client = window.client_size()?;
    if client.width >= layout::MIN_WINDOW_WIDTH - 0.5
        && client.height >= layout::MIN_WINDOW_HEIGHT - 0.5
    {
        return Ok(());
    }
    let target = min_outer_size(window)?;
    let outer = window.size()?;
    if (outer.width - target.width).abs() > 1.0 || (outer.height - target.height).abs() > 1.0 {
        window.set_size(target)?;
    }
    Ok(())
}

fn sync_combo_selection(combo: &mut Child<ComboBox>, desired: Option<usize>) -> winio::Result<()> {
    if combo.selection()? != desired
        && let Some(i) = desired
        && i < combo.len()?
    {
        combo.set_selection(i)?;
    }
    Ok(())
}

fn sync_list_selection(list: &mut Child<ListBox>, desired: Option<usize>) -> winio::Result<()> {
    let len = list.len()?;
    let mut current = None;
    for i in 0..len {
        if list.is_selected(i)? {
            current = Some(i);
            break;
        }
    }
    if current != desired {
        for i in 0..len {
            let want = desired == Some(i);
            if list.is_selected(i)? != want {
                list.set_selected(i, want)?;
            }
        }
    }
    Ok(())
}

fn set_button_text(button: &mut Child<Button>, text: &str) -> winio::Result<()> {
    if button.text()? != text {
        button.set_text(text)?;
    }
    Ok(())
}

macro_rules! set_visibility {
    ($vis:expr, $($widget:expr),* $(,)?) => {
        $(
            if $widget.is_visible()? != $vis {
                $widget.set_visible($vis)?;
            }
        )*
    };
}

fn sync_widgets(
    w: &mut Widgets,
    state: &WorkbenchState,
    cache: &mut SyncCache,
    layout: &Layout,
) -> winio::Result<()> {
    let lang = state.lang;

    // ---- geometry --------------------------------------------------------
    let c = &layout.connection;
    w.combo_interface.set_rect(c.interface_combo)?;
    w.combo_profile.set_rect(c.profile_combo)?;
    w.combo_device.set_rect(c.device)?;
    w.btn_auto.set_rect(c.auto)?;
    w.btn_connect.set_rect(c.connect)?;
    w.btn_disconnect.set_rect(c.disconnect)?;
    w.btn_refresh.set_rect(c.refresh)?;
    w.btn_pin.set_rect(c.pin)?;
    w.btn_lang.set_rect(c.lang)?;
    w.combo_channel.set_rect(c.channel)?;
    w.btn_train.set_rect(c.train)?;
    w.combo_speed.set_rect(c.speed)?;
    w.check_read_boost.set_rect(c.read_boost)?;
    w.check_write_boost.set_rect(c.write_boost)?;
    w.combo_vcc.set_rect(c.vcc)?;
    w.btn_firmware.set_rect(c.firmware)?;

    let l = &layout.left;
    w.btn_detect.set_rect(l.detect)?;
    w.combo_type.set_rect(l.chip_type)?;
    w.edit_search.set_rect(l.search)?;
    w.btn_find.set_rect(l.find)?;
    w.btn_detect_nor.set_rect(l.detect_nor)?;
    w.btn_detect_nand.set_rect(l.detect_nand)?;
    w.btn_detect_i2c.set_rect(l.detect_i2c)?;
    if let Some(dr) = l.detection_candidates {
        w.combo_detection_candidates.set_rect(dr)?;
    }
    w.list_candidates.set_rect(l.candidates_list)?;
    w.btn_chip_details.set_rect(l.chip_details)?;
    w.check_verify.set_rect(l.opt_verify)?;
    w.check_diff.set_rect(l.opt_diff)?;
    w.check_skip.set_rect(l.opt_skip)?;
    w.btn_benchmark.set_rect(l.benchmark)?;

    let r = &layout.right.range;
    w.edit_offset.set_rect(r.offset)?;
    w.edit_length.set_rect(r.length)?;

    if let Some(auto) = &layout.auto_panel {
        w.check_auto_id.set_rect(auto.check_id)?;
        w.check_auto_erase.set_rect(auto.check_erase)?;
        w.check_auto_blank.set_rect(auto.check_blank)?;
        w.check_auto_write.set_rect(auto.check_write)?;
        w.check_auto_verify.set_rect(auto.check_verify)?;
        w.btn_start_auto.set_rect(auto.start)?;
    }
    if let Some(bar) = &layout.right.tab_strip.security_actions {
        w.btn_sec_read.set_rect(bar.read)?;
        w.btn_sec_write.set_rect(bar.write)?;
        w.btn_sec_erase.set_rect(bar.erase)?;
    }
    if let layout::OverlayLayout::Fill {
        offset,
        length,
        start,
        end,
        value,
        ..
    } = &layout.overlay
    {
        w.fill_offset.set_rect(*offset)?;
        w.fill_length.set_rect(*length)?;
        w.fill_start.set_rect(*start)?;
        w.fill_end.set_rect(*end)?;
        w.fill_value.set_rect(*value)?;
    }
    if let layout::OverlayLayout::Pattern { dword, value, .. } = &layout.overlay {
        w.check_pattern_dword.set_rect(*dword)?;
        w.edit_pattern_value.set_rect(*value)?;
    }

    // ---- visibility ------------------------------------------------------
    let overlay_open = state.overlay.is_open();
    let vis = VisibilityState {
        main: !overlay_open,
        xtw: !overlay_open && state.is_xtw5_interface(),
        auto_panel: !overlay_open && state.auto_panel_open,
        detection_candidates: !overlay_open && state.detection_candidate_labels().len() > 1,
        security: !overlay_open
            && state.tab == RegionTab::Security
            && state.security_register_count() > 0,
        fill: matches!(
            &state.overlay,
            Overlay::Fill(dialog) if dialog.fill_mode != FillMode::Random
        ),
        fill_offset_length: matches!(
            &state.overlay,
            Overlay::Fill(dialog) if dialog.mode == RangeMode::OffsetLength
        ),
        fill_start_end: matches!(
            &state.overlay,
            Overlay::Fill(dialog) if dialog.mode == RangeMode::StartEnd
        ),
        pattern: matches!(state.overlay, Overlay::Pattern(_)),
    };
    if cache.visibility != Some(vis) {
        set_visibility!(
            vis.main,
            w.combo_interface,
            w.combo_profile,
            w.combo_device,
            w.btn_auto,
            w.btn_connect,
            w.btn_disconnect,
            w.btn_refresh,
            w.btn_pin,
            w.btn_lang,
            w.btn_firmware,
            w.btn_detect,
            w.combo_type,
            w.edit_search,
            w.btn_find,
            w.btn_detect_nor,
            w.btn_detect_nand,
            w.btn_detect_i2c,
            w.list_candidates,
            w.btn_chip_details,
            w.check_verify,
            w.check_diff,
            w.check_skip,
            w.btn_benchmark,
            w.edit_offset,
            w.edit_length,
        );
        set_visibility!(
            vis.xtw,
            w.combo_channel,
            w.btn_train,
            w.combo_speed,
            w.check_read_boost,
            w.check_write_boost,
            w.combo_vcc,
        );
        set_visibility!(
            vis.auto_panel,
            w.check_auto_id,
            w.check_auto_erase,
            w.check_auto_blank,
            w.check_auto_write,
            w.check_auto_verify,
            w.btn_start_auto,
        );
        set_visibility!(vis.detection_candidates, w.combo_detection_candidates);
        set_visibility!(
            vis.security,
            w.btn_sec_read,
            w.btn_sec_write,
            w.btn_sec_erase,
        );
        set_visibility!(vis.fill, w.fill_value);
        set_visibility!(vis.fill_offset_length, w.fill_offset, w.fill_length);
        set_visibility!(vis.fill_start_end, w.fill_start, w.fill_end);
        set_visibility!(vis.pattern, w.check_pattern_dword, w.edit_pattern_value,);
        cache.visibility = Some(vis);
    }

    // ---- language-dependent text ----------------------------------------
    let lang_changed = cache.lang != Some(lang);
    if lang_changed {
        w.btn_auto.set_text(tr(lang, Key::AutoConnect))?;
        w.btn_connect.set_text(tr(lang, Key::Connect))?;
        w.btn_disconnect.set_text(tr(lang, Key::Disconnect))?;
        w.btn_refresh.set_text(tr(lang, Key::Refresh))?;
        w.btn_lang.set_text(tr(lang, Key::LangSwitch))?;
        w.btn_train.set_text(tr(lang, Key::Train))?;
        w.check_read_boost.set_text(tr(lang, Key::ReadBoost))?;
        w.check_write_boost.set_text(tr(lang, Key::WriteBoost))?;
        w.btn_firmware.set_text(tr(lang, Key::FwUpgradeShort))?;
        w.btn_detect.set_text(tr(lang, Key::DetectChip))?;
        w.edit_search.set_hint(tr(lang, Key::SearchHint))?;
        w.btn_find.set_text(tr(lang, Key::Find))?;
        w.btn_detect_nor.set_text(tr(lang, Key::DetectNorButton))?;
        w.btn_detect_nand
            .set_text(tr(lang, Key::DetectNandButton))?;
        w.btn_detect_i2c.set_text(tr(lang, Key::ProbeI2cButton))?;
        w.btn_detect_nor.set_tooltip(tr(lang, Key::DetectNor))?;
        w.btn_detect_nand.set_tooltip(tr(lang, Key::DetectNand))?;
        w.btn_detect_i2c.set_tooltip(tr(lang, Key::ProbeI2c))?;
        w.btn_chip_details.set_text(tr(lang, Key::InfoLabel))?;
        w.check_verify.set_tooltip(tr(lang, Key::OptVerifyHint))?;
        w.check_diff.set_tooltip(tr(lang, Key::OptDiffHint))?;
        w.check_skip.set_tooltip(tr(lang, Key::OptSkipHint))?;
        w.btn_benchmark.set_text(tr(lang, Key::Benchmark))?;
        w.check_auto_id.set_text(tr(lang, Key::AutoIdCheck))?;
        w.check_auto_erase.set_text(tr(lang, Key::AutoErase))?;
        w.check_auto_blank.set_text(tr(lang, Key::AutoBlank))?;
        w.check_auto_write.set_text(tr(lang, Key::AutoWrite))?;
        w.check_auto_verify.set_text(tr(lang, Key::AutoVerify))?;
        w.btn_start_auto.set_text(tr(lang, Key::AutoStart))?;
        w.btn_sec_write.set_text(tr(lang, Key::SecWrite))?;
        w.btn_sec_erase.set_text(tr(lang, Key::SecErase))?;
        w.check_pattern_dword
            .set_text(tr(lang, Key::PatternDword))?;
        w.combo_interface.set_tooltip(tr(lang, Key::Interface))?;
        w.combo_profile.set_tooltip(tr(lang, Key::Profile))?;
        w.combo_device.set_tooltip(tr(lang, Key::Device))?;
        w.combo_channel.set_tooltip(tr(lang, Key::ChannelXtwTip))?;
        w.combo_speed.set_tooltip(tr(lang, Key::SpeedTip))?;
        w.combo_vcc.set_tooltip(tr(lang, Key::Vcc))?;
        w.btn_train.set_tooltip(tr(lang, Key::TrainTip))?;
        w.btn_firmware.set_tooltip(tr(lang, Key::FirmwareTip))?;
        w.btn_pin.set_tooltip(tr(lang, Key::MiAlwaysOnTop))?;
        w.btn_chip_details
            .set_tooltip(tr(lang, Key::ChipDetailsTitle))?;
        w.btn_benchmark.set_tooltip(tr(lang, Key::BenchmarkTip))?;
        w.btn_detect.set_tooltip(shortcuts::tooltip_with_shortcut(
            tr(lang, Key::DetectChip),
            Action::DetectChip,
            Platform::current(),
        ))?;
        w.btn_connect.set_tooltip(shortcuts::tooltip_with_shortcut(
            tr(lang, Key::Connect),
            Action::Connect,
            Platform::current(),
        ))?;
        w.btn_disconnect
            .set_tooltip(shortcuts::tooltip_with_shortcut(
                tr(lang, Key::Disconnect),
                Action::Disconnect,
                Platform::current(),
            ))?;
        w.btn_refresh.set_tooltip(shortcuts::tooltip_with_shortcut(
            tr(lang, Key::Refresh),
            Action::RefreshDevices,
            Platform::current(),
        ))?;
        w.edit_search.set_tooltip(shortcuts::tooltip_with_shortcut(
            tr(lang, Key::SearchHint),
            Action::FocusSearch,
            Platform::current(),
        ))?;
        w.edit_offset.set_tooltip(shortcuts::tooltip_with_shortcut(
            tr(lang, Key::OffsetLabel),
            Action::DefineBlock,
            Platform::current(),
        ))?;
        w.edit_length.set_tooltip(tr(lang, Key::LengthLabel))?;
        w.btn_lang.set_tooltip(tr(
            lang,
            if lang == crate::i18n::Lang::Zh {
                Key::LangTipToEn
            } else {
                Key::LangTipToZh
            },
        ))?;
        cache.lang = Some(lang);
        cache.boost_tips = None;
    }
    // Every mode keeps the three operation options on one row; the full
    // explanations stay in the checkbox tooltips.
    let compact_options = true;
    if lang_changed || cache.options_compact != Some(compact_options) {
        w.check_verify.set_text(tr(lang, Key::OptVerifyCompact))?;
        w.check_diff.set_text(tr(lang, Key::OptDiffCompact))?;
        w.check_skip.set_text(tr(lang, Key::OptSkipCompact))?;
        platform::style_checkbox(&*w.check_verify, compact_options);
        platform::style_checkbox(&*w.check_diff, compact_options);
        platform::style_checkbox(&*w.check_skip, compact_options);
        cache.options_compact = Some(compact_options);
    }
    let pin_text = if state.always_on_top {
        tr(lang, Key::PinOn)
    } else {
        tr(lang, Key::PinOff)
    };
    set_button_text(&mut w.btn_pin, pin_text)?;
    let boost_tips = (lang.code(), state.xtw_channel_allows_boost());
    if cache.boost_tips != Some(boost_tips) {
        let allows = boost_tips.1;
        w.check_read_boost.set_tooltip(tr(
            lang,
            if allows {
                Key::ReadBoostTip
            } else {
                Key::ReadBoostChannelOneTip
            },
        ))?;
        w.check_write_boost.set_tooltip(tr(
            lang,
            if allows {
                Key::WriteBoostTip
            } else {
                Key::WriteBoostChannelOneTip
            },
        ))?;
        cache.boost_tips = Some(boost_tips);
    }

    // ---- interface / profile combos -------------------------------------
    if cache.interface_lang != Some(lang.code()) || lang_changed {
        w.combo_interface.set_items(state.interface_labels())?;
        cache.interface_lang = Some(lang.code());
    }
    sync_combo_selection(&mut w.combo_interface, Some(state.interface_selection()))?;
    let profile_key = (state.interface_index, lang.code());
    if cache.profile_key != Some(profile_key) || lang_changed {
        w.combo_profile.set_items(state.profile_labels())?;
        cache.profile_key = Some(profile_key);
    }
    sync_combo_selection(
        &mut w.combo_profile,
        Some(
            state
                .profile_index
                .min(state.profile_labels().len().saturating_sub(1)),
        ),
    )?;

    // ---- device / channel / speed / vcc combos --------------------------
    if cache.device_rev != Some(state.device_rev) || lang_changed {
        w.combo_device.set_items(state.fork_device_labels())?;
        cache.device_rev = Some(state.device_rev);
    }
    sync_combo_selection(&mut w.combo_device, Some(state.device_combo_selection()))?;

    let chan_key = (state.device_rev, lang.code());
    if cache.channel_items != Some(chan_key) || lang_changed {
        w.combo_channel.set_items(state.channel_labels())?;
        cache.channel_items = Some(chan_key);
    }
    sync_combo_selection(&mut w.combo_channel, Some(state.channel_index))?;

    let speed_key = (state.device_rev, lang.code());
    if cache.speed_items != Some(speed_key) || lang_changed {
        w.combo_speed.set_items(state.speed_labels())?;
        cache.speed_items = Some(speed_key);
    }
    sync_combo_selection(&mut w.combo_speed, Some(state.speed_selector_index()))?;

    if cache.vcc_lang != Some(lang.code()) || lang_changed {
        w.combo_vcc.set_items(state.vcc_labels())?;
        cache.vcc_lang = Some(lang.code());
    }
    sync_combo_selection(&mut w.combo_vcc, Some(state.vcc_index))?;

    let fam_lang = lang.code();
    if cache.family_lang != Some(fam_lang) || lang_changed {
        w.combo_type.set_items(state.family_labels())?;
        cache.family_lang = Some(fam_lang);
    }
    sync_combo_selection(&mut w.combo_type, Some(state.family_index))?;

    // ---- candidate list --------------------------------------------------
    let list_key = (state.candidates_rev, lang.code());
    if cache.list_items != Some(list_key) || lang_changed {
        w.list_candidates.set_items(state.candidate_labels())?;
        cache.list_items = Some(list_key);
    }
    let desired = state
        .selected_chip
        .and_then(|chip| state.candidates.iter().position(|&c| c == chip));
    sync_list_selection(&mut w.list_candidates, desired)?;

    // ---- detection candidates -------------------------------------------
    let labels = state.detection_candidate_labels();
    let detection_key = labels.join("\u{1f}");
    if cache.detection_items.as_deref() != Some(detection_key.as_str()) {
        w.combo_detection_candidates.set_items(labels)?;
        cache.detection_items = Some(detection_key);
    }
    let detection_desired = state.detection.as_ref().and_then(|det| {
        det.candidate_indices
            .iter()
            .position(|idx| Some(*idx) == state.selected_chip)
    });
    sync_combo_selection(&mut w.combo_detection_candidates, detection_desired)?;

    // ---- checkboxes ------------------------------------------------------
    if w.check_verify.is_checked()? != state.options.verify_after_write {
        w.check_verify
            .set_checked(state.options.verify_after_write)?;
    }
    if w.check_diff.is_checked()? != state.options.differential_write {
        w.check_diff.set_checked(state.options.differential_write)?;
    }
    if w.check_skip.is_checked()? != state.options.skip_blank {
        w.check_skip.set_checked(state.options.skip_blank)?;
    }
    if w.check_read_boost.is_checked()? != state.read_boost_enabled {
        w.check_read_boost.set_checked(state.read_boost_enabled)?;
    }
    if w.check_write_boost.is_checked()? != state.write_boost_enabled {
        w.check_write_boost.set_checked(state.write_boost_enabled)?;
    }
    for (widget, checked) in [
        (&mut w.check_auto_id, state.auto_steps.id_check),
        (&mut w.check_auto_erase, state.auto_steps.erase),
        (&mut w.check_auto_blank, state.auto_steps.blank),
        (&mut w.check_auto_write, state.auto_steps.write),
        (&mut w.check_auto_verify, state.auto_steps.verify),
    ] {
        if widget.is_checked()? != checked {
            widget.set_checked(checked)?;
        }
    }

    // ---- range edits -----------------------------------------------------
    if w.edit_offset.text()? != state.offset_text {
        w.edit_offset.set_text(&state.offset_text)?;
    }
    if w.edit_length.text()? != state.length_text {
        w.edit_length.set_text(&state.length_text)?;
    }

    // ---- fill / pattern overlay native values ---------------------------
    if let Overlay::Fill(dialog) = &state.overlay {
        let value_text = match dialog.fill_mode {
            FillMode::Byte => dialog.value_text.as_str(),
            FillMode::Word => dialog.word_text.as_str(),
            FillMode::Random => dialog.value_text.as_str(),
        };
        for (widget, text) in [
            (&mut w.fill_offset, dialog.offset_text.as_str()),
            (&mut w.fill_length, dialog.length_text.as_str()),
            (&mut w.fill_start, dialog.start_text.as_str()),
            (&mut w.fill_end, dialog.end_text.as_str()),
            (&mut w.fill_value, value_text),
        ] {
            if widget.text()? != text {
                widget.set_text(text)?;
            }
        }
    }
    if let Overlay::Pattern(dialog) = &state.overlay {
        if w.check_pattern_dword.is_checked()? != dialog.dword {
            w.check_pattern_dword.set_checked(dialog.dword)?;
        }
        if w.edit_pattern_value.text()? != dialog.value_text {
            w.edit_pattern_value.set_text(&dialog.value_text)?;
        }
        let hint_key = if dialog.dword {
            Key::PatternHintDword
        } else {
            Key::PatternHintByte
        };
        if cache.pattern_hint != Some((dialog.dword, lang.code())) {
            w.edit_pattern_value.set_hint(tr(lang, hint_key))?;
            cache.pattern_hint = Some((dialog.dword, lang.code()));
        }
    }

    // Security read button becomes "Refresh" once register data is loaded.
    let has_sec = state.security_regs.get(state.security_index);
    let sec_read_label = if has_sec.is_some_and(|reg| reg.data.is_some()) {
        tr(lang, Key::SecRefresh)
    } else {
        tr(lang, Key::SecRead)
    };
    if w.btn_sec_read.text()? != sec_read_label {
        w.btn_sec_read.set_text(sec_read_label)?;
    }

    // ---- enabled states --------------------------------------------------
    let busy = state.op.busy();
    let idle = !busy && !state.connecting;
    let en = EnabledState {
        interface: state.can_edit_interface(),
        profile: state.can_edit_profile(),
        device: !busy && !state.connecting && state.interface_index != 0,
        auto_: state.action_enabled(Action::AutoConnect),
        connect: state.action_enabled(Action::Connect),
        disconnect: state.action_enabled(Action::Disconnect),
        refresh: state.action_enabled(Action::RefreshDevices),
        pin: true,
        channel: state.can_edit_channel(),
        speed: state.can_edit_speed(),
        train: state.can_train_spi(),
        read_boost: state.can_edit_read_boost(),
        write_boost: state.can_edit_write_boost(),
        vcc: state.can_edit_vcc(),
        firmware: state.action_enabled(Action::FirmwareUpgrade),
        detect: idle && state.connected,
        detect_nor: state.action_enabled(Action::DetectNor),
        detect_nand: state.action_enabled(Action::DetectNand),
        detect_i2c: state.action_enabled(Action::ProbeI2c),
        detection_candidates: idle,
        chip_type: idle,
        search: idle,
        find: idle,
        list: idle,
        chip_details: state.action_enabled(Action::OpenChipDetails),
        opt_verify: idle,
        opt_diff: idle,
        opt_skip: idle,
        benchmark: state.action_enabled(Action::Benchmark),
        offset: idle,
        length: idle,
        auto_id: idle,
        auto_erase: idle,
        auto_blank: idle,
        auto_write: idle,
        auto_verify: idle,
        start_auto: state.action_enabled(Action::StartAuto),
        sec_read: idle && state.connected,
        sec_write: idle && state.connected && has_sec.is_some_and(|reg| reg.data.is_some()),
        sec_erase: idle
            && state.connected
            && has_sec.is_some_and(|reg| reg.data.is_some())
            && state.security_erase_supported(),
        fill: true,
        pattern: true,
    };
    if cache.enabled != Some(en) {
        w.combo_interface.set_enabled(en.interface)?;
        w.combo_profile.set_enabled(en.profile)?;
        w.combo_device.set_enabled(en.device)?;
        w.btn_auto.set_enabled(en.auto_)?;
        w.btn_connect.set_enabled(en.connect)?;
        w.btn_disconnect.set_enabled(en.disconnect)?;
        w.btn_refresh.set_enabled(en.refresh)?;
        w.btn_pin.set_enabled(en.pin)?;
        w.combo_channel.set_enabled(en.channel)?;
        w.btn_train.set_enabled(en.train)?;
        w.combo_speed.set_enabled(en.speed)?;
        w.check_read_boost.set_enabled(en.read_boost)?;
        w.check_write_boost.set_enabled(en.write_boost)?;
        w.combo_vcc.set_enabled(en.vcc)?;
        w.btn_firmware.set_enabled(en.firmware)?;
        w.btn_detect.set_enabled(en.detect)?;
        w.combo_type.set_enabled(en.chip_type)?;
        w.edit_search.set_enabled(en.search)?;
        w.btn_find.set_enabled(en.find)?;
        w.btn_detect_nor.set_enabled(en.detect_nor)?;
        w.btn_detect_nand.set_enabled(en.detect_nand)?;
        w.btn_detect_i2c.set_enabled(en.detect_i2c)?;
        w.combo_detection_candidates
            .set_enabled(en.detection_candidates)?;
        w.list_candidates.set_enabled(en.list)?;
        w.btn_chip_details.set_enabled(en.chip_details)?;
        w.check_verify.set_enabled(en.opt_verify)?;
        w.check_diff.set_enabled(en.opt_diff)?;
        w.check_skip.set_enabled(en.opt_skip)?;
        w.btn_benchmark.set_enabled(en.benchmark)?;
        w.edit_offset.set_enabled(en.offset)?;
        w.edit_length.set_enabled(en.length)?;
        w.check_auto_id.set_enabled(en.auto_id)?;
        w.check_auto_erase.set_enabled(en.auto_erase)?;
        w.check_auto_blank.set_enabled(en.auto_blank)?;
        w.check_auto_write.set_enabled(en.auto_write)?;
        w.check_auto_verify.set_enabled(en.auto_verify)?;
        w.btn_start_auto.set_enabled(en.start_auto)?;
        w.btn_sec_read.set_enabled(en.sec_read)?;
        w.btn_sec_write.set_enabled(en.sec_write)?;
        w.btn_sec_erase.set_enabled(en.sec_erase)?;
        w.fill_offset.set_enabled(en.fill)?;
        w.fill_length.set_enabled(en.fill)?;
        w.fill_start.set_enabled(en.fill)?;
        w.fill_end.set_enabled(en.fill)?;
        w.fill_value.set_enabled(en.fill)?;
        w.check_pattern_dword.set_enabled(en.pattern)?;
        w.edit_pattern_value.set_enabled(en.pattern)?;
        cache.enabled = Some(en);
    }
    Ok(())
}

/// Maps a window-space pointer position to an absolute byte offset using the
/// row bytes panel origin captured at press time (legacy
/// `hex_window_drag_offset`). `origin_x` is the bytes panel's left edge
/// (4 px before the first byte cell) and `origin_y` is the pressed row top.
fn hex_window_drag_offset(
    row_start: usize,
    cell_width: f64,
    origin_x: f64,
    origin_y: f64,
    window_x: f64,
    window_y: f64,
) -> usize {
    const BYTES_PAD_LEFT: f64 = 4.0;
    if cell_width <= 0.0 || !cell_width.is_finite() {
        return row_start;
    }
    let column = (((window_x - origin_x - BYTES_PAD_LEFT) / cell_width).floor() as isize)
        .clamp(0, HEX_ROW_BYTES as isize - 1) as usize;
    let base_row = (row_start / HEX_ROW_BYTES) as isize;
    let row_delta = ((window_y - origin_y) / crate::hex::HEX_ROW_H).floor() as isize;
    let row = base_row.saturating_add(row_delta).max(0) as usize;
    row.saturating_mul(HEX_ROW_BYTES).saturating_add(column)
}

fn compute_menu_sig(state: &WorkbenchState, single_view: bool) -> u64 {
    let mut h = 1469598103934665603_u64;
    let mut mix = |v: u64| {
        h ^= v;
        h = h.wrapping_mul(1099511628211);
    };
    mix(state.lang.code() as u64);
    mix(state.ui_rev);
    mix(state.op.busy() as u64);
    mix(state.op.stopping as u64);
    mix(state.connected as u64);
    mix(state.connecting as u64);
    mix(state.is_read_only() as u64);
    mix(state.selected_device as u64);
    mix(state.device_rev);
    mix(state.selected_chip.map(|v| v as u64 + 1).unwrap_or(0));
    mix(state.chip_source.map(|s| s as u64 + 1).unwrap_or(0));
    mix(state.uncertain as u64);
    let ws = state.active_hex();
    for side in [HexSide::Write, HexSide::Read] {
        let b = ws.buffer(side);
        mix(b.len() as u64);
        mix(b.dirty as u64);
        mix(b.simulated as u64);
    }
    mix(state.hex.buffer(HexSide::Write).len() as u64);
    mix(state.hex.buffer(HexSide::Read).len() as u64);
    mix(ws.active as u64);
    mix(ws.sync_scroll as u64);
    mix(state.force_single as u64);
    mix(single_view as u64);
    mix(ws.selected_bytes(ws.active).is_some() as u64);
    mix(ws
        .selected_bytes(ws.active)
        .map(|b| b.len() as u64)
        .unwrap_or(0));
    mix(state.tab as u64);
    mix(state.always_on_top as u64);
    mix(state.auto_panel_open as u64);
    mix(state.auto_steps.id_check as u64);
    mix(state.auto_steps.erase as u64);
    mix(state.auto_steps.blank as u64);
    mix(state.auto_steps.write as u64);
    mix(state.auto_steps.verify as u64);
    mix(state.security_regs.len() as u64);
    mix(state.has_backup as u64);
    mix(state.overlay.is_open() as u64);
    h
}

// ---------------------------------------------------------------------------
// Model helpers
// ---------------------------------------------------------------------------

impl MainModel {
    async fn handle_action(
        &mut self,
        action: Action,
        sender: &ComponentSender<Self>,
    ) -> winio::Result<bool> {
        match action {
            Action::Exit => {
                if self.state.op.busy() {
                    self.state.request_stop();
                    if self.state.op.kind != Some(crate::model::OpKind::Firmware) {
                        self.state.push_log(Severity::Warn, LogMsg::BusyRefused);
                    }
                    return Ok(true);
                }
                sender.output(());
                Ok(false)
            }
            Action::OpenFile => {
                self.open_file().await;
                Ok(true)
            }
            Action::SaveBuffer => {
                self.save_buffer().await;
                Ok(true)
            }
            Action::SaveSelection => {
                self.save_selection().await;
                Ok(true)
            }
            Action::ExportBackup | Action::SaveBackupDir => {
                self.save_backup_dir().await;
                Ok(true)
            }
            Action::SaveReadBuffer => {
                self.export_read_buffer().await;
                Ok(true)
            }
            Action::Copy => {
                self.copy_to_clipboard().await;
                Ok(true)
            }
            Action::CopyLog => {
                let text = self.state.copy_log_text();
                self.copy_text_to_clipboard(text, Key::UiCopiedLog).await;
                Ok(true)
            }
            Action::CopyResults => {
                let text = self.state.copy_results_text();
                self.copy_text_to_clipboard(text, Key::UiCopiedResults)
                    .await;
                Ok(true)
            }
            Action::CopyChipInfo => {
                let text = self.state.copy_chip_info_text();
                self.copy_text_to_clipboard(text, Key::UiCopiedChipInfo)
                    .await;
                Ok(true)
            }
            Action::Paste => {
                self.paste_from_clipboard(false).await;
                Ok(true)
            }
            Action::InsertPaste => {
                self.paste_from_clipboard(true).await;
                Ok(true)
            }
            Action::FirmwareUpgrade => {
                self.pick_firmware().await;
                Ok(true)
            }
            Action::ToggleAlwaysOnTop => {
                let changed = self.state.apply_action(action);
                if changed {
                    platform::set_always_on_top(&*self.window, self.state.always_on_top);
                }
                Ok(changed)
            }
            Action::FocusSearch => {
                platform::focus_and_select(&*self.w.edit_search);
                Ok(true)
            }
            Action::DefineBlock => {
                let changed = self.state.sync_range_from_selection();
                platform::focus_and_select(&*self.w.edit_offset);
                Ok(changed)
            }
            Action::RepeatWrite => Ok(self.state.repeat_write()),
            _ => Ok(self.state.apply_action(action)),
        }
    }

    async fn open_file(&mut self) {
        if self.state.op.busy() {
            self.state.push_log(Severity::Warn, LogMsg::BusyRefused);
            return;
        }
        if self.state.buffer.layout.is_none() {
            self.state.push_log(
                Severity::Warn,
                LogMsg::Blocked(crate::model::WriteDeny::NoBuffer),
            );
            return;
        }
        let lang = self.state.lang;
        let title = tr(lang, Key::UiLoadTitle).to_string();
        let filter_image = FileFilter::new(tr(lang, Key::UiFirmwareFilter), "*.bin");
        let filter_rom = FileFilter::new(tr(lang, Key::UiRomFilter), "*.rom");
        let filter_img = FileFilter::new(tr(lang, Key::UiImgFilter), "*.img");
        let filter_hex = FileFilter::new(tr(lang, Key::UiHexFilter), "*.hex");
        let filter_ihex = FileFilter::new(tr(lang, Key::UiIhexFilter), "*.ihex");
        let filter_all = FileFilter::new(tr(lang, Key::UiAllFiles), "*");
        let fut = match FileBox::new()
            .title(title)
            .add_filter(filter_image)
            .add_filter(filter_rom)
            .add_filter(filter_img)
            .add_filter(filter_hex)
            .add_filter(filter_ihex)
            .add_filter(filter_all)
            .open(&self.window)
        {
            Ok(f) => f,
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::Dialog(format!("{e}"))));
                return;
            }
        };
        self.pressed_tool = None;
        match fut.await {
            Ok(Some(path)) => {
                let offset = match self.state.parse_load_offset() {
                    Ok(offset) => offset,
                    Err(err) => {
                        self.state
                            .ui_local_error(UiError::file(FileUiError::LoadFile(err)));
                        return;
                    }
                };
                let path = PathBuf::from(path);
                self.state.focus_write_view();
                self.state.request_load_file_at(path, offset);
            }
            Ok(None) => {
                self.state.push_log(
                    Severity::Info,
                    LogMsg::Ui {
                        key: Key::UiCancelLoad,
                    },
                );
            }
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::Dialog(format!("{e}"))));
            }
        }
    }

    async fn save_buffer(&mut self) {
        if !self.state.hex_has_data(HexSide::Write) {
            return;
        }
        let default_name = self
            .state
            .hex
            .buffer(HexSide::Write)
            .file_name
            .clone()
            .unwrap_or_else(|| "firmware.bin".to_string());
        let default_name = if default_name.ends_with(".bin")
            || default_name.ends_with(".rom")
            || default_name.ends_with(".hex")
        {
            default_name
        } else {
            format!("{default_name}.bin")
        };
        let lang = self.state.lang;
        let title = tr(lang, Key::MiSaveBuffer).to_string();
        let fut = match FileBox::new()
            .title(title)
            .filename(default_name)
            .add_filter(FileFilter::new(tr(lang, Key::UiBinFilter), "*.bin"))
            .add_filter(FileFilter::new(tr(lang, Key::UiAllFiles), "*"))
            .save(&self.window)
        {
            Ok(f) => f,
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::Dialog(format!("{e}"))));
                return;
            }
        };
        self.pressed_tool = None;
        match fut.await {
            Ok(Some(path)) => {
                let mut path = PathBuf::from(path);
                if path.extension().is_none() {
                    path.set_extension("bin");
                }
                self.state.request_save_buffer(path);
            }
            Ok(None) => {}
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::Dialog(format!("{e}"))));
            }
        }
    }

    async fn save_selection(&mut self) {
        if self.state.op.busy() {
            self.state.push_log(Severity::Warn, LogMsg::BusyRefused);
            return;
        }
        if self.state.legacy_range_or_local_error().is_none() {
            return;
        }
        let lang = self.state.lang;
        let title = tr(lang, Key::UiSaveSelectionTitle).to_string();
        let fut = match FileBox::new()
            .title(title)
            .filename("firmware.bin")
            .add_filter(FileFilter::new(tr(lang, Key::UiBinFilter), "*.bin"))
            .add_filter(FileFilter::new(tr(lang, Key::UiHexFilter), "*.hex"))
            .add_filter(FileFilter::new(tr(lang, Key::UiIhexFilter), "*.ihex"))
            .add_filter(FileFilter::new(tr(lang, Key::UiAllFiles), "*"))
            .save(&self.window)
        {
            Ok(f) => f,
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::Dialog(format!("{e}"))));
                return;
            }
        };
        self.pressed_tool = None;
        match fut.await {
            Ok(Some(path)) => {
                let mut path = PathBuf::from(path);
                if path.extension().is_none() {
                    path.set_extension("bin");
                }
                self.state.request_save_selection(path);
            }
            Ok(None) => {
                self.state.push_log(
                    Severity::Info,
                    LogMsg::Ui {
                        key: Key::UiCancelSave,
                    },
                );
            }
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::Dialog(format!("{e}"))));
            }
        }
    }

    async fn export_read_buffer(&mut self) {
        if !self.state.hex_has_data(HexSide::Read) {
            return;
        }
        let lang = self.state.lang;
        let title = tr(lang, Key::MiSaveReadBuffer).to_string();
        let fut = match FileBox::new()
            .title(title)
            .filename("chip-readout-backup.bin")
            .add_filter(FileFilter::new(tr(lang, Key::UiBinFilter), "*.bin"))
            .add_filter(FileFilter::new(tr(lang, Key::UiAllFiles), "*"))
            .save(&self.window)
        {
            Ok(f) => f,
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::Dialog(format!("{e}"))));
                return;
            }
        };
        self.pressed_tool = None;
        match fut.await {
            Ok(Some(path)) => {
                let mut path = PathBuf::from(path);
                if path.extension().is_none() {
                    path.set_extension("bin");
                }
                self.state.request_export_backup(path);
            }
            Ok(None) => {}
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::Dialog(format!("{e}"))));
            }
        }
    }

    async fn save_backup_dir(&mut self) {
        if self.state.op.busy() {
            self.state.push_log(Severity::Warn, LogMsg::BusyRefused);
            return;
        }
        if !self.state.has_backup {
            return;
        }
        let title = tr(self.state.lang, Key::UiBackupDirTitle).to_string();
        let fut = match FileBox::new().title(title).open_folder(&self.window) {
            Ok(f) => f,
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::FolderDialog(format!("{e}"))));
                return;
            }
        };
        self.pressed_tool = None;
        match fut.await {
            Ok(Some(path)) => {
                self.state.request_save_backup_dir(PathBuf::from(path));
            }
            Ok(None) => {
                self.state.push_log(
                    Severity::Info,
                    LogMsg::Ui {
                        key: Key::UiCancelBackupDir,
                    },
                );
            }
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::FolderDialog(format!("{e}"))));
            }
        }
    }

    async fn pick_firmware(&mut self) {
        if self.state.op.busy() || self.state.connecting {
            self.state.push_log(Severity::Warn, LogMsg::BusyRefused);
            return;
        }
        if !self.state.is_xtw5_interface() {
            self.state.ui_error(Key::UiFirmwareNeedsXtw5);
            return;
        }
        let lang = self.state.lang;
        let title = tr(lang, Key::FwPickTitle).to_string();
        let fut = match FileBox::new()
            .title(title)
            .add_filter(FileFilter::new(tr(lang, Key::FwFilter), "*.iap"))
            .add_filter(FileFilter::new(tr(lang, Key::UiAllFiles), "*"))
            .open(&self.window)
        {
            Ok(f) => f,
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::Dialog(format!("{e}"))));
                return;
            }
        };
        self.pressed_tool = None;
        match fut.await {
            Ok(Some(path)) => {
                self.state.overlay_scroll = 0;
                self.state.overlay = Overlay::FirmwareConfirm(PathBuf::from(path));
            }
            Ok(None) => {
                self.state.push_log(
                    Severity::Info,
                    LogMsg::Ui {
                        key: Key::UiFirmwarePickCancelled,
                    },
                );
            }
            Err(e) => {
                self.state
                    .ui_local_error(UiError::file(FileUiError::Dialog(format!("{e}"))));
            }
        }
    }

    async fn copy_to_clipboard(&mut self) {
        if let Some(copy) = self.state.copy_selection() {
            match Data::new(DataEntry::Text(copy.text.clone())).await {
                Ok(data) => match self.clipboard.write(&data).await {
                    Ok(()) => self.state.confirm_copied(&copy),
                    Err(e) => self.state.copy_clipboard_error(format!("{e}")),
                },
                Err(e) => self.state.copy_clipboard_error(format!("{e}")),
            }
        }
    }

    async fn copy_text_to_clipboard(&mut self, text: Option<String>, log_key: Key) {
        let Some(text) = text else {
            self.state.log_nothing_to_copy();
            return;
        };
        match Data::new(DataEntry::Text(text)).await {
            Ok(data) => match self.clipboard.write(&data).await {
                Ok(()) => self.state.confirm_text_copied(log_key),
                Err(e) => self.state.copy_clipboard_error(format!("{e}")),
            },
            Err(e) => self.state.copy_clipboard_error(format!("{e}")),
        }
    }

    async fn paste_from_clipboard(&mut self, insert: bool) {
        let mut text: Option<String> = None;
        match self.clipboard.read().await {
            Ok(Some(data)) => {
                let mut stream = data.into_stream();
                while let Some(Ok(entry)) = stream.next().await {
                    if let DataEntry::Text(s) = entry {
                        text = Some(s);
                        break;
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                self.state.paste_clipboard_error(insert, format!("{e}"));
                return;
            }
        }
        if text.as_deref().is_some_and(|t| t.len() > 64 * 1024 * 1024) {
            self.state.paste_clipboard_too_large(insert);
            return;
        }
        let _ = self.state.paste_mode(text.as_deref(), insert);
    }

    async fn on_mouse_move(&mut self, p: Point) -> winio::Result<bool> {
        self.pointer = Some(p);
        self.last_mouse = p;

        if self.scroll_drag.is_some() {
            return Ok(self.apply_pane_scroll_drag(p));
        }
        if self.hex_scroll_drag.is_some() {
            return Ok(self.apply_hex_scroll_drag(p));
        }

        if self.state.active_hex().dragging && self.extend_hex_drag(p) {
            return Ok(true);
        }

        if let (Some(layout), Some(metrics)) = (self.last_layout.as_ref(), self.last_metrics) {
            let new_hover = compute_hover(&self.state, layout, &metrics, p);
            if new_hover != self.hover {
                self.hover = new_hover;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// End a HEX drag selection and drop the press anchor.
    fn finish_hex_drag(&mut self) {
        self.state.active_hex_mut().end_drag();
        self.hex_drag = None;
    }

    /// Extend the active HEX drag selection using the legacy press-origin
    /// mapping. The viewport does not scroll while dragging; rows outside the
    /// visible grid are still selected by pixel offset.
    fn extend_hex_drag(&mut self, p: Point) -> bool {
        if !self.state.active_hex().dragging {
            self.hex_drag = None;
            return false;
        }
        let Some(anchor) = self.hex_drag else {
            return false;
        };
        let pointer = match (anchor.press_global, platform::cursor_position(&self.window)) {
            (Some((gx, gy)), Some((cx, cy))) => Point::new(
                anchor.press_point.x + (cx - gx),
                anchor.press_point.y + (cy - gy),
            ),
            _ => p,
        };
        let offset = hex_window_drag_offset(
            anchor.row_start,
            anchor.cell_width,
            anchor.origin_x,
            anchor.origin_y,
            pointer.x,
            pointer.y,
        );
        let max_len = self.state.active_hex().view_len();
        if max_len == 0 {
            return false;
        }
        self.hover = HoverTarget::Hex(anchor.side, offset.min(max_len - 1));
        let changed = self.state.active_hex_mut().drag_to(anchor.side, offset);
        if changed {
            self.state.sync_range_from_selection();
        }
        changed
    }

    fn try_scrollbar_press(&mut self) -> bool {
        let Some(layout) = self.last_layout.clone() else {
            return false;
        };
        let p = self.last_mouse;
        if self.try_hex_scrollbar_press(&layout, p) {
            return true;
        }
        if self.state.logs.len() > self.state.log_view_lines
            && layout::point_in(layout.log_scrollbar_rect(), p)
        {
            self.scroll_drag = Some(PaneScroll::Log);
            self.apply_pane_scroll_drag(p);
            return true;
        }
        if self.state.result_line_count() > self.state.detail_view_lines
            && layout::point_in(layout.results_scrollbar_rect(), p)
        {
            self.scroll_drag = Some(PaneScroll::Results);
            self.apply_pane_scroll_drag(p);
            return true;
        }
        false
    }

    fn hex_scrollbar_track(
        &self,
        layout: &Layout,
        side: HexSide,
        panel: Rect,
    ) -> Option<(Rect, f64, f64)> {
        let metrics = self.last_metrics?;
        let ws = self.state.active_hex();
        let total_rows = match self.state.tab {
            RegionTab::Main | RegionTab::Spare => ws.row_count(side),
            RegionTab::Security => self
                .state
                .security_current()
                .and_then(|r| r.data.as_deref())
                .map(|d| d.len().div_ceil(16))
                .unwrap_or(0),
        };
        let max_scroll = total_rows.saturating_sub(metrics.view_rows(panel.height()));
        let rows_h = metrics.rows_height(panel.height());
        if max_scroll == 0 || rows_h <= 20.0 {
            return None;
        }
        let track = Rect::new(
            Point::new(
                panel.x() + panel.width() - 13.0 - 4.0,
                panel.y() + metrics.rows_top() + 4.0,
            ),
            Size::new(14.0, rows_h - 8.0),
        );
        let thumb_h = ((track.height() * metrics.view_rows(panel.height()) as f64
            / total_rows.max(1) as f64)
            .max(24.0))
        .min(track.height());
        let _ = layout;
        Some((track, thumb_h, max_scroll as f64))
    }

    fn try_hex_scrollbar_press(&mut self, layout: &Layout, p: Point) -> bool {
        let active_side = self.state.active_hex().active;
        let Some((side, panel)) = layout.hex_panel_at(p, active_side) else {
            return false;
        };
        let Some((track, thumb_h, max_scroll)) = self.hex_scrollbar_track(layout, side, panel)
        else {
            return false;
        };
        if !layout::point_in(track, p) {
            return false;
        }
        let t = (self.state.active_hex().scroll(side) as f64 / max_scroll).clamp(0.0, 1.0);
        let thumb_top = track.y() + (track.height() - thumb_h) * t;
        let grab_offset = if p.y >= thumb_top && p.y <= thumb_top + thumb_h {
            p.y - thumb_top
        } else {
            thumb_h / 2.0
        };
        self.hex_scroll_drag = Some(HexScrollDrag { side, grab_offset });
        self.apply_hex_scroll_drag(p);
        true
    }

    fn apply_hex_scroll_drag(&mut self, p: Point) -> bool {
        let Some(drag) = self.hex_scroll_drag else {
            return false;
        };
        let Some(layout) = self.last_layout.clone() else {
            return false;
        };
        let Some((track, thumb_h, max_scroll)) = self.hex_scrollbar_track(&layout, drag.side, {
            let Some(panel) = layout.hex_panel_rect(drag.side) else {
                return false;
            };
            panel
        }) else {
            return false;
        };
        let travel = (track.height() - thumb_h).max(0.0);
        let top = (p.y - drag.grab_offset).clamp(track.y(), track.y() + travel);
        let t = if travel > 0.0 {
            (top - track.y()) / travel
        } else {
            0.0
        };
        let row = (t * max_scroll).round() as usize;
        self.state.active_hex_mut().scroll_to(drag.side, row)
    }

    fn apply_pane_scroll_drag(&mut self, p: Point) -> bool {
        let Some(pane) = self.scroll_drag else {
            return false;
        };
        let Some(layout) = self.last_layout.as_ref() else {
            return false;
        };
        let body = match pane {
            PaneScroll::Log => layout.log_body_rect(),
            PaneScroll::Results => layout.results_body_rect(),
        };
        let frac = ((p.y - body.y() - 2.0) / (body.height() - 4.0).max(1.0)).clamp(0.0, 1.0);
        match pane {
            PaneScroll::Log => {
                let max = self.state.log_max_scroll();
                let top_offset = (frac * max as f64).round() as usize;
                let new = max.saturating_sub(top_offset);
                if self.state.log_scroll == new {
                    return false;
                }
                self.state.log_scroll = new;
                true
            }
            PaneScroll::Results => {
                let max = self.state.detail_max_scroll();
                let top_offset = (frac * max as f64).round() as usize;
                let new = max.saturating_sub(top_offset);
                if self.state.detail_scroll == new {
                    return false;
                }
                self.state.detail_scroll = new;
                true
            }
        }
    }

    fn on_wheel(&mut self, v: Vector) -> bool {
        if v.y == 0.0 {
            return false;
        }
        let Some(layout) = self.last_layout.as_ref() else {
            return false;
        };
        let p = self.last_mouse;
        let notches = ((v.y.abs() / 120.0).ceil() as i32).max(1);
        let rows = 3 * notches;
        let top_delta = if v.y > 0.0 { -rows } else { rows };
        if self.state.overlay.is_open() {
            if let Some(body) = layout.overlay_body_rect()
                && layout::point_in(body, p)
            {
                return self.state.scroll_overlay_lines(top_delta);
            }
            return false;
        }
        if layout::point_in(layout.right.bottom.log, p) {
            return self.state.scroll_log_lines(-top_delta);
        }
        if layout::point_in(layout.right.bottom.results, p) {
            return self.state.scroll_detail_lines(-top_delta);
        }
        if !layout::point_in(layout.right.hex, p) {
            return false;
        }
        let active_side = self.state.active_hex().active;
        let side = layout
            .hex_panel_at(p, active_side)
            .map(|(s, _)| s)
            .unwrap_or(active_side);
        self.state.active_hex_mut().scroll_by(Some(side), top_delta)
    }

    async fn on_key_down(
        &mut self,
        key: KeyCode,
        sender: &ComponentSender<Self>,
    ) -> winio::Result<bool> {
        match key {
            KeyCode::Shift => {
                self.shift_down = true;
                return Ok(false);
            }
            KeyCode::Control => {
                self.ctrl_down = true;
                return Ok(false);
            }
            KeyCode::Alt => {
                self.alt_down = true;
                return Ok(false);
            }
            KeyCode::Super => {
                self.super_down = true;
                return Ok(false);
            }
            KeyCode::Esc => {
                if self.state.overlay.is_open() {
                    return Ok(self.state.close_overlay());
                }
                if self.state.action_enabled(Action::Stop) {
                    return self.handle_action(Action::Stop, sender).await;
                }
                self.state.cancel_pending_nibble();
                return Ok(true);
            }
            // Native dialogs default to their Close/Cancel action.
            KeyCode::Enter if self.state.overlay.is_open() => {
                return Ok(self.state.close_overlay());
            }
            KeyCode::Enter => {}
            _ => {}
        }
        if self.state.overlay.is_open() {
            return Ok(false);
        }
        // Native text controls keep their standard editing keys; global
        // shortcuts only fire from the workbench/HEX canvas.
        if platform::text_input_focused() {
            return Ok(false);
        }
        let mods = Mods {
            ctrl: self.ctrl_down,
            shift: self.shift_down,
            alt: self.alt_down,
            super_: self.super_down,
        };
        if let Some(key_id) = shortcuts::classify_key(key)
            && let Some(action) = shortcuts::resolve(Platform::current(), key_id, mods)
        {
            if matches!(key_id, KeyId::Char(_)) {
                self.shortcut_char_consumed = true;
            }
            if !self.state.action_enabled(action) {
                return Ok(true);
            }
            return self.handle_action(action, sender).await;
        }
        let nav = match key {
            KeyCode::Left => Some(NavKey::Left),
            KeyCode::Right => Some(NavKey::Right),
            KeyCode::Up => Some(NavKey::Up),
            KeyCode::Down => Some(NavKey::Down),
            KeyCode::PageUp => Some(NavKey::PageUp),
            KeyCode::PageDown => Some(NavKey::PageDown),
            KeyCode::Home => Some(NavKey::Home),
            KeyCode::End => Some(NavKey::End),
            _ => None,
        };
        let Some(nav) = nav else {
            return Ok(false);
        };
        if !self.state.active_has_data() {
            return Ok(false);
        }
        let ws = self.state.active_hex_mut();
        let changed = ws.navigate_with(nav, self.shift_down, self.ctrl_down);
        let side = ws.active;
        let cur = ws.cursor[side.index()];
        if changed && let Some(cur) = cur {
            self.hover = HoverTarget::Hex(side, cur.pos);
        }
        Ok(changed)
    }

    async fn on_key_char(
        &mut self,
        c: char,
        sender: &ComponentSender<Self>,
    ) -> winio::Result<bool> {
        if self.state.overlay.is_open() {
            return Ok(false);
        }
        if self.shortcut_char_consumed {
            self.shortcut_char_consumed = false;
            return Ok(true);
        }
        if platform::text_input_focused() {
            return Ok(false);
        }
        // AppKit suppresses key_char while Command is held; never let a
        // Command-letter fall through as a HEX digit.
        if cfg!(target_os = "macos") && self.super_down {
            return Ok(false);
        }
        match c {
            '\u{3}' => self.handle_action(Action::Copy, sender).await,
            '\u{16}' => self.handle_action(Action::Paste, sender).await,
            '\u{1}' => Ok(self.state.select_all_active()),
            '\u{11}'..='\u{1a}' => Ok(false),
            _ => {
                if let Some(digit) = hex_digit(c) {
                    Ok(self.state.type_hex_digit(digit))
                } else {
                    Ok(false)
                }
            }
        }
    }

    fn handle_right_click(&mut self) -> winio::Result<bool> {
        if matches!(self.state.overlay, Overlay::HexMenu { .. }) {
            self.state.overlay = Overlay::None;
        }
        let Some(layout) = self.last_layout.clone() else {
            return Ok(false);
        };
        if layout.overlay_open() {
            return Ok(false);
        }
        let Some(metrics) = self.last_metrics else {
            return Ok(false);
        };
        let p = self.last_mouse;
        let ws_active = self.state.active_hex().active;
        if let Some((side, panel_rect)) = layout.hex_panel_at(p, ws_active)
            && self.state.active_has_data()
        {
            let lx = p.x - panel_rect.x();
            let ly = p.y - panel_rect.y();
            let rows_top = metrics.rows_top();
            let rows_bottom = rows_top + metrics.rows_height(panel_rect.height());
            // Legacy attaches the context menu to the whole HEX body: a right
            // click anywhere in the row area opens it; only a byte-cell click
            // outside the current selection moves the selection.
            if ly >= rows_top && ly < rows_bottom {
                let hit =
                    self.state
                        .active_hex()
                        .hit_test(side, &metrics, lx, ly, panel_rect.height());
                if let Some(hit) = hit
                    && hit.area == HitArea::Hex
                {
                    let keep_selection = self
                        .state
                        .active_hex()
                        .selection(side)
                        .is_some_and(|sel| sel.contains(hit.index));
                    if !keep_selection {
                        {
                            let ws = self.state.active_hex_mut();
                            ws.begin_click(side, hit.index, hit.nibble);
                            ws.end_drag();
                        }
                        self.state.sync_range_from_selection();
                    }
                }
                self.finish_hex_drag();
                self.state.overlay = Overlay::HexMenu { x: p.x, y: p.y };
                self.hover = HoverTarget::None;
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn handle_click(&mut self, sender: &ComponentSender<Self>) -> winio::Result<bool> {
        let Some(layout) = self.last_layout.clone() else {
            return Ok(false);
        };
        let Some(metrics) = self.last_metrics else {
            return Ok(false);
        };
        let p = self.last_mouse;

        // Modal overlays capture every click.
        if layout.overlay_open() {
            if let Some(action) = layout.hex_menu_action_at(p) {
                self.state.overlay = Overlay::None;
                let _ = self.handle_action(action, sender).await?;
                return Ok(true);
            }
            if matches!(self.state.overlay, Overlay::HexMenu { .. }) {
                self.state.overlay = Overlay::None;
                return Ok(true);
            }
            if let Some(action) = layout.more_action_at(p) {
                if action != Action::CloseOverlay {
                    if action == Action::FillDialog {
                        let _ = self.state.open_fill_dialog();
                        return Ok(true);
                    }
                    if !self.state.action_enabled(action) {
                        return Ok(true);
                    }
                    if !matches!(
                        action,
                        Action::FillDialog
                            | Action::PreviewPlan
                            | Action::PatternCheck
                            | Action::OpenChipDetails
                            | Action::ToggleErasePreserveOutside
                            | Action::ToggleForceSlowVerify
                    ) {
                        self.state.overlay = Overlay::None;
                    }
                    let _ = self.handle_action(action, sender).await?;
                }
                return Ok(true);
            }
            if layout.overlay_close_at(p) {
                self.state.close_overlay();
                return Ok(true);
            }
            if layout.fill_mode_at(p) {
                self.state.fill_dialog_toggle_mode();
                return Ok(true);
            }
            if layout.fill_pattern_at(p) {
                self.state.fill_dialog_toggle_fill_mode();
                return Ok(true);
            }
            if layout.overlay_info_at(p) {
                self.state.toggle_confirm_details();
                return Ok(true);
            }
            if layout.overlay_primary_at(p) {
                match &self.state.overlay {
                    Overlay::Confirm(_) => {
                        self.state.confirm_accept();
                    }
                    Overlay::Fill(_) if self.state.fill_dialog_target().is_some() => {
                        self.state.fill_dialog_apply();
                    }
                    Overlay::Pattern(_) if self.state.pattern_dialog_target().is_some() => {
                        self.state.pattern_dialog_apply();
                    }
                    Overlay::ReadBoostRisk(_) => {
                        self.state.read_boost_risk_accept();
                    }
                    Overlay::FirmwareConfirm(_) => {
                        self.state.firmware_confirm_accept();
                    }
                    _ => {}
                }
                return Ok(true);
            }
            if layout.overlay_cancel_at(p) {
                match &self.state.overlay {
                    Overlay::Confirm(_) => {
                        self.state.confirm_cancel();
                    }
                    Overlay::ReadBoostRisk(_) => {
                        self.state.read_boost_risk_cancel();
                    }
                    Overlay::FirmwareConfirm(_) => {
                        self.state.firmware_confirm_cancel();
                    }
                    _ => {
                        self.state.close_overlay();
                    }
                }
                return Ok(true);
            }
            return Ok(true);
        }

        if layout.notice.is_some() && layout::point_in(layout.notice_close_rect(), p) {
            return Ok(self.state.dismiss_notice());
        }
        if self.state.op.busy()
            && self.state.op.kind != Some(OpKind::Firmware)
            && !self.state.op.stopping
            && layout::point_in(layout.footer_cancel_rect(), p)
        {
            return Ok(self.state.request_stop());
        }
        if layout::point_in(layout.log_latest_rect(), p) {
            return Ok(self.state.jump_log_latest());
        }
        if layout::point_in(
            layout.results_latest_rect(self.state.jump_target.is_some()),
            p,
        ) {
            return Ok(self.state.jump_detail_latest());
        }

        // Toolbar buttons (painted on the canvas).
        if let Some(tool) = layout.tool_at(p) {
            if self.state.tool_enabled(tool) {
                self.pressed_tool = Some(tool);
                let action = tool.action();
                self.handle_action(action, sender).await?;
                if matches!(
                    action,
                    Action::OpenFile
                        | Action::SaveBuffer
                        | Action::SaveSelection
                        | Action::ExportBackup
                        | Action::SaveReadBuffer
                        | Action::SaveBackupDir
                        | Action::FirmwareUpgrade
                ) {
                    self.pressed_tool = None;
                }
                return Ok(true);
            }
            return Ok(false);
        }

        if self.state.jump_target.is_some() && layout::point_in(layout.results_jump_rect(), p) {
            return Ok(self.state.apply_ui_action(UiAction::JumpFirstMismatch));
        }

        if let Some(tab) = layout.tab_at(p) {
            use layout::TabTarget;
            return match tab {
                TabTarget::Main => Ok(self
                    .state
                    .apply_ui_action(UiAction::SelectTab(RegionTab::Main))),
                TabTarget::Spare => {
                    if !self.state.tab_allowed(RegionTab::Spare) {
                        return Ok(false);
                    }
                    Ok(self
                        .state
                        .apply_ui_action(UiAction::SelectTab(RegionTab::Spare)))
                }
                TabTarget::Security(index) => Ok(self.state.select_security_register(index)),
            };
        }
        if let Some(ui) = layout.range_action_at(p) {
            if self.state.tab == RegionTab::Security
                && matches!(ui, UiAction::ToggleView | UiAction::CopyReadToWrite)
            {
                return Ok(false);
            }
            if matches!(ui, UiAction::ToggleView) && !self.state.view_toggle_enabled() {
                return Ok(false);
            }
            return Ok(self.state.apply_ui_action(ui));
        }
        if let Some(ui) = layout.tab_strip_action_at(p) {
            if self.state.tab == RegionTab::Security {
                return Ok(false);
            }
            return Ok(self.state.apply_ui_action(ui));
        }

        let active_side = self.state.active_hex().active;
        if self.state.active_has_data()
            && let Some((side, panel_rect)) = layout.hex_panel_at(p, active_side)
        {
            let lx = p.x - panel_rect.x();
            let ly = p.y - panel_rect.y();
            let hit = self
                .state
                .active_hex()
                .hit_test(side, &metrics, lx, ly, panel_rect.height());
            if let Some(hit) = hit {
                let clicked_row = hit.index / HEX_ROW_BYTES;
                let row_start = clicked_row * HEX_ROW_BYTES;
                let (row_off, cell_width) = {
                    let ws = self.state.active_hex_mut();
                    let scroll = ws.scroll(side);
                    ws.begin_click_with(side, hit.index, hit.nibble, self.shift_down);
                    (clicked_row.saturating_sub(scroll), metrics.cell_w)
                };
                // Legacy measures the drag from the pressed row's bytes-border
                // origin (cell 0 starts 4 px right of that border).
                let origin_x = panel_rect.x() + metrics.hex_x - 4.0;
                let origin_y = panel_rect.y() + metrics.rows_top() + row_off as f64 * metrics.row_h;
                self.hex_drag = Some(HexDragAnchor {
                    side,
                    row_start,
                    cell_width,
                    origin_x,
                    origin_y,
                    press_point: p,
                    press_global: platform::cursor_position(&self.window),
                });
                self.state.sync_range_from_selection();
                self.hover = HoverTarget::Hex(side, hit.index);
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn hex_digit(c: char) -> Option<u8> {
    match c {
        '0'..='9' => Some(c as u8 - b'0'),
        'a'..='f' => Some(c as u8 - b'a' + 10),
        'A'..='F' => Some(c as u8 - b'A' + 10),
        _ => None,
    }
}

fn compute_hover(
    state: &WorkbenchState,
    layout: &Layout,
    metrics: &HexMetrics,
    p: Point,
) -> HoverTarget {
    if layout.overlay_open() {
        match &layout.overlay {
            layout::OverlayLayout::More { .. } | layout::OverlayLayout::Advanced { .. } => {
                if let Some(action) = layout.more_action_at(p)
                    && action != Action::CloseOverlay
                    && state.action_enabled(action)
                {
                    return HoverTarget::OverlayMore(action);
                }
                if layout.overlay_close_at(p) {
                    return HoverTarget::OverlayClose;
                }
            }
            layout::OverlayLayout::HexMenu { .. } => {
                if let Some(action) = layout.hex_menu_action_at(p) {
                    return HoverTarget::OverlayMore(action);
                }
            }
            layout::OverlayLayout::ChipDetails { .. } => {
                if layout.overlay_close_at(p) {
                    return HoverTarget::OverlayClose;
                }
            }
            _ => {
                if layout.fill_mode_at(p) {
                    return HoverTarget::FillMode;
                }
                if layout.fill_pattern_at(p) {
                    return HoverTarget::FillPattern;
                }
                if layout.overlay_info_at(p) {
                    return HoverTarget::OverlayInfo;
                }
                if layout.overlay_primary_at(p) {
                    return HoverTarget::OverlayPrimary;
                }
                if layout.overlay_cancel_at(p) {
                    return HoverTarget::OverlayCancel;
                }
            }
        }
        return HoverTarget::None;
    }
    if let Some(tool) = layout.tool_at(p) {
        return if state.tool_enabled(tool) {
            HoverTarget::Tool(tool)
        } else {
            HoverTarget::None
        };
    }
    if let Some(tab) = layout.tab_at(p) {
        use layout::TabTarget;
        let allowed = match tab {
            TabTarget::Main => true,
            TabTarget::Spare => state.tab_allowed(RegionTab::Spare),
            TabTarget::Security(index) => index < state.security_register_count(),
        };
        if allowed {
            return match tab {
                TabTarget::Main => HoverTarget::Tab(RegionTab::Main),
                TabTarget::Spare => HoverTarget::Tab(RegionTab::Spare),
                TabTarget::Security(index) => HoverTarget::SecurityTab(index),
            };
        }
    }
    match layout.range_action_at(p) {
        Some(UiAction::ToggleRangeMode) if !state.op.busy() => {
            return HoverTarget::RangeMode;
        }
        Some(UiAction::FillAll) if !state.op.busy() => {
            return HoverTarget::RangeFill;
        }
        Some(UiAction::Jump) if !state.op.busy() => {
            return HoverTarget::RangeJump;
        }
        Some(UiAction::ToggleView)
            if state.tab != RegionTab::Security && state.view_toggle_enabled() =>
        {
            return HoverTarget::RangeToggle;
        }
        _ => {}
    }
    if matches!(
        layout.tab_strip_action_at(p),
        Some(UiAction::CopyReadToWrite)
    ) && state.tab != RegionTab::Security
        && !state.op.busy()
        && !state.connecting
        && state.buffer.layout.is_some()
    {
        return HoverTarget::RangeCopyReadToWrite;
    }
    if layout.notice.is_some() && layout::point_in(layout.notice_close_rect(), p) {
        return HoverTarget::NoticeClose;
    }
    if state.op.busy()
        && state.op.kind != Some(OpKind::Firmware)
        && !state.op.stopping
        && layout::point_in(layout.footer_cancel_rect(), p)
    {
        return HoverTarget::FooterCancel;
    }
    if layout::point_in(layout.log_latest_rect(), p) {
        return HoverTarget::LogLatest;
    }
    if layout::point_in(layout.results_latest_rect(state.jump_target.is_some()), p) {
        return HoverTarget::ResultsLatest;
    }
    if state.jump_target.is_some() && layout::point_in(layout.results_jump_rect(), p) {
        return HoverTarget::JumpResults;
    }
    let active_side = state.active_hex().active;
    if let Some((side, rect)) = layout.hex_panel_at(p, active_side)
        && p.y >= rect.y()
        && p.y < rect.y() + metrics.title_h
    {
        return HoverTarget::HexTitle(side);
    }
    if state.active_has_data()
        && let Some((side, rect)) = layout.hex_panel_at(p, active_side)
        && let Some(hit) = state.active_hex().hit_test(
            side,
            metrics,
            p.x - rect.x(),
            p.y - rect.y(),
            rect.height(),
        )
    {
        return HoverTarget::Hex(side, hit.index);
    }
    HoverTarget::None
}

#[cfg(test)]
mod drag_offset_tests {
    use super::hex_window_drag_offset;
    use crate::hex::HEX_ROW_H;

    const CELL_W: f64 = 18.0;

    #[test]
    fn hex_window_drag_offset_matches_legacy_mapping() {
        let origin_x = 100.0;
        let origin_y = 200.0;
        assert_eq!(
            hex_window_drag_offset(
                0x20,
                CELL_W,
                origin_x,
                origin_y,
                origin_x + 4.0 + CELL_W * 3.5,
                origin_y + 2.0,
            ),
            0x23
        );
        assert_eq!(
            hex_window_drag_offset(
                0x20,
                CELL_W,
                origin_x,
                origin_y,
                origin_x + 4.0 + CELL_W * 7.25,
                origin_y + HEX_ROW_H * 2.0 + 1.0,
            ),
            0x47
        );
        assert_eq!(
            hex_window_drag_offset(
                0x20,
                CELL_W,
                origin_x,
                origin_y,
                origin_x - 50.0,
                origin_y - 50.0,
            ),
            0
        );
        // Dragging past either side clamps the column to 0..15 and extends to
        // rows outside the visible viewport.
        assert_eq!(
            hex_window_drag_offset(
                0,
                CELL_W,
                origin_x,
                origin_y,
                origin_x + 10_000.0,
                origin_y + HEX_ROW_H * 100.0,
            ),
            100 * 16 + 15
        );
        assert_eq!(
            hex_window_drag_offset(
                0x30,
                CELL_W,
                origin_x,
                origin_y,
                origin_x,
                origin_y + HEX_ROW_H * 300.0,
            ),
            303 * 16
        );
    }
}
