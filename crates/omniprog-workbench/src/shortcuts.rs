// SPDX-License-Identifier: GPL-3.0-or-later
//! Single source of truth for workbench keyboard shortcuts.
//!
//! Chords are matched with exact modifier state (no implicit Shift tolerance)
//! and displayed in menus and tooltips using platform-native glyphs. The table
//! resolves conflicts explicitly per platform: Windows/Linux keep Ctrl+W for
//! Program while macOS uses Cmd+W to close the window and Control+W to program;
//! macOS Cmd+V verifies (QuickFlash convention) while Control+V pastes.

use crate::model::Action;

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Linux,
    MacOs,
}

impl Platform {
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self::Linux
        }
    }

    pub fn is_macos(self) -> bool {
        matches!(self, Self::MacOs)
    }
}

/// Literal keyboard modifiers captured from key events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub super_: bool,
}

/// Chords in the table: `mod_` is Ctrl on Windows/Linux and Command on macOS;
/// `ctrl`/`super_` are literal modifiers on every platform.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ChordMods {
    mod_: bool,
    ctrl: bool,
    shift: bool,
    alt: bool,
    super_: bool,
}

impl ChordMods {
    const NONE: Self = Self {
        mod_: false,
        ctrl: false,
        shift: false,
        alt: false,
        super_: false,
    };
    const MOD: Self = Self {
        mod_: true,
        ..Self::NONE
    };
    const CTRL: Self = Self {
        ctrl: true,
        ..Self::NONE
    };
    const SUPER: Self = Self {
        super_: true,
        ..Self::NONE
    };
    const MOD_SHIFT: Self = Self {
        mod_: true,
        shift: true,
        ..Self::NONE
    };

    fn matches(self, platform: Platform, mods: Mods) -> bool {
        let want_super = self.super_ || (self.mod_ && platform.is_macos());
        let want_ctrl = self.ctrl || (self.mod_ && !platform.is_macos());
        mods.ctrl == want_ctrl
            && mods.super_ == want_super
            && mods.shift == self.shift
            && mods.alt == self.alt
    }
}

/// Portable key identifier used by the table and the UI key handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyId {
    Char(char),
    F(u8),
    Delete,
    Enter,
}

impl KeyId {
    fn label(self) -> String {
        match self {
            KeyId::Char(c) => c.to_ascii_uppercase().to_string(),
            KeyId::F(n) => format!("F{n}"),
            KeyId::Delete => "Delete".to_string(),
            KeyId::Enter => "Enter".to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlatformMask(u8);

impl PlatformMask {
    const ALL: Self = Self(0b111);
    const WIN_LINUX: Self = Self(0b011);
    const MAC: Self = Self(0b100);

    fn contains(self, platform: Platform) -> bool {
        let bit = match platform {
            Platform::Windows => 0b001,
            Platform::Linux => 0b010,
            Platform::MacOs => 0b100,
        };
        self.0 & bit != 0
    }
}

#[derive(Clone, Copy, Debug)]
struct Shortcut {
    action: Action,
    key: KeyId,
    mods: ChordMods,
    platforms: PlatformMask,
    display: bool,
}

const fn sc(
    action: Action,
    key: KeyId,
    mods: ChordMods,
    platforms: PlatformMask,
    display: bool,
) -> Shortcut {
    Shortcut {
        action,
        key,
        mods,
        platforms,
        display,
    }
}

/// Ordered table. The first `display: true` entry for an action on a platform
/// is used for menu/tooltip labels; aliases stay resolvable but hidden.
static SHORTCUTS: &[Shortcut] = &[
    // File
    sc(
        Action::OpenFile,
        KeyId::Char('O'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::SaveBuffer,
        KeyId::Char('S'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::SaveSelection,
        KeyId::Char('S'),
        ChordMods::MOD_SHIFT,
        PlatformMask::ALL,
        true,
    ),
    // Edit / buffer
    sc(
        Action::Copy,
        KeyId::Char('C'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::SelectAll,
        KeyId::Char('A'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::Paste,
        KeyId::Char('V'),
        ChordMods::MOD,
        PlatformMask::WIN_LINUX,
        true,
    ),
    sc(
        Action::Paste,
        KeyId::Char('V'),
        ChordMods::CTRL,
        PlatformMask::MAC,
        true,
    ),
    sc(
        Action::InsertPaste,
        KeyId::Char('V'),
        ChordMods::MOD_SHIFT,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::FillDialog,
        KeyId::Char('F'),
        ChordMods::MOD_SHIFT,
        PlatformMask::WIN_LINUX,
        true,
    ),
    sc(
        Action::FillDialog,
        KeyId::Char('B'),
        ChordMods::MOD,
        PlatformMask::MAC,
        true,
    ),
    sc(
        Action::FillFF,
        KeyId::Char('B'),
        ChordMods::MOD_SHIFT,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::JumpTo,
        KeyId::Char('G'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::CopyReadToWrite,
        KeyId::Char('R'),
        ChordMods::MOD_SHIFT,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::FocusSearch,
        KeyId::Char('F'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    // Device
    sc(
        Action::DetectChip,
        KeyId::F(1),
        ChordMods::NONE,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::DetectChip,
        KeyId::Char('D'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::Connect,
        KeyId::Char('C'),
        ChordMods::MOD_SHIFT,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::Disconnect,
        KeyId::Char('D'),
        ChordMods::MOD_SHIFT,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::RefreshDevices,
        KeyId::F(5),
        ChordMods::NONE,
        PlatformMask::ALL,
        true,
    ),
    // Application / window
    sc(
        Action::Exit,
        KeyId::Char('Q'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::Exit,
        KeyId::Char('W'),
        ChordMods::MOD,
        PlatformMask::MAC,
        false,
    ),
    // Operations
    sc(
        Action::Read,
        KeyId::Char('R'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::Blank,
        KeyId::Char('J'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::Verify,
        KeyId::Char('V'),
        ChordMods::SUPER,
        PlatformMask::MAC,
        true,
    ),
    sc(
        Action::Verify,
        KeyId::Char('T'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::Program,
        KeyId::Char('W'),
        ChordMods::CTRL,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::Program,
        KeyId::Char('W'),
        ChordMods::MOD_SHIFT,
        PlatformMask::ALL,
        false,
    ),
    sc(
        Action::Erase,
        KeyId::Char('E'),
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::AutoProgram,
        KeyId::Char('A'),
        ChordMods::MOD_SHIFT,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::StartAuto,
        KeyId::Enter,
        ChordMods::MOD,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::RepeatWrite,
        KeyId::F(2),
        ChordMods::NONE,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::DefineBlock,
        KeyId::Char('B'),
        ChordMods::CTRL,
        PlatformMask::ALL,
        true,
    ),
    sc(
        Action::ClearAll,
        KeyId::Delete,
        ChordMods::NONE,
        PlatformMask::ALL,
        true,
    ),
];

/// Compile-time sanity check kept in the table definition so accidental
/// duplicated literal chords are caught in tests, not at runtime.
fn chord_matches(spec: &Shortcut, platform: Platform, key: KeyId, mods: Mods) -> bool {
    spec.platforms.contains(platform) && spec.key == key && spec.mods.matches(platform, mods)
}

pub fn resolve(platform: Platform, key: KeyId, mods: Mods) -> Option<Action> {
    SHORTCUTS
        .iter()
        .find(|spec| chord_matches(spec, platform, key, mods))
        .map(|spec| spec.action)
}

fn format_chord(platform: Platform, key: KeyId, mods: ChordMods) -> String {
    let key_text = key.label();
    if platform.is_macos() {
        let mut out = String::new();
        if mods.ctrl {
            out.push('⌃');
        }
        if mods.alt {
            out.push('⌥');
        }
        if mods.shift {
            out.push('⇧');
        }
        if mods.super_ || mods.mod_ {
            out.push('⌘');
        }
        out.push_str(&key_text);
        out
    } else {
        let mut parts = Vec::new();
        if mods.ctrl || mods.mod_ {
            parts.push("Ctrl");
        }
        if mods.alt {
            parts.push("Alt");
        }
        if mods.shift {
            parts.push("Shift");
        }
        if mods.super_ {
            parts.push("Win");
        }
        parts.push(&key_text);
        parts.join("+")
    }
}

/// Platform-native label for the primary chord bound to `action`.
pub fn chord_for(action: Action, platform: Platform) -> Option<String> {
    SHORTCUTS
        .iter()
        .find(|spec| spec.display && spec.action == action && spec.platforms.contains(platform))
        .map(|spec| format_chord(platform, spec.key, spec.mods))
}

/// All display chords bound to `action` (used by tooltips when an action has
/// multiple standard bindings, e.g. Detect Chip: F1 / Ctrl+D).
pub fn all_chords_for(action: Action, platform: Platform) -> Vec<String> {
    SHORTCUTS
        .iter()
        .filter(|spec| spec.display && spec.action == action && spec.platforms.contains(platform))
        .map(|spec| format_chord(platform, spec.key, spec.mods))
        .collect()
}

pub fn menu_label(base: &str, action: Action, platform: Platform) -> String {
    match chord_for(action, platform) {
        Some(chord) => format!("{base}  {chord}"),
        None => base.to_string(),
    }
}

pub fn tooltip_with_shortcut(base: &str, action: Action, platform: Platform) -> String {
    let chords = all_chords_for(action, platform);
    if chords.is_empty() {
        base.to_string()
    } else {
        format!("{base}  [{}]", chords.join(" / "))
    }
}

pub fn classify_key(key: winio::prelude::KeyCode) -> Option<KeyId> {
    use winio::prelude::KeyCode;
    match key {
        KeyCode::Char(c) if c.is_ascii_alphanumeric() => Some(KeyId::Char(c.to_ascii_uppercase())),
        KeyCode::F(n) => Some(KeyId::F(n)),
        KeyCode::Delete => Some(KeyId::Delete),
        KeyCode::Enter => Some(KeyId::Enter),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, shift: bool, alt: bool, super_: bool) -> Mods {
        Mods {
            ctrl,
            shift,
            alt,
            super_,
        }
    }

    #[test]
    fn literal_chords_are_unique_per_platform() {
        for platform in [Platform::Windows, Platform::Linux, Platform::MacOs] {
            let mut seen = std::collections::HashMap::<(KeyId, Mods), Action>::new();
            for spec in SHORTCUTS
                .iter()
                .filter(|spec| spec.platforms.contains(platform))
            {
                let literal = if platform.is_macos() {
                    mods(
                        spec.mods.ctrl,
                        spec.mods.shift,
                        spec.mods.alt,
                        spec.mods.super_ || spec.mods.mod_,
                    )
                } else {
                    mods(
                        spec.mods.ctrl || spec.mods.mod_,
                        spec.mods.shift,
                        spec.mods.alt,
                        spec.mods.super_,
                    )
                };
                let key = (spec.key, literal);
                if let Some(prev) = seen.insert(key, spec.action) {
                    panic!(
                        "{platform:?}: chord {:?} {:?} maps to both {:?} and {:?}",
                        spec.key, literal, prev, spec.action
                    );
                }
            }
        }
    }

    #[test]
    fn platform_conflict_rules_resolve_as_documented() {
        let w = Platform::Windows;
        let l = Platform::Linux;
        let m = Platform::MacOs;
        // Windows/Linux: Ctrl+W programs, Ctrl+B defines the block, Ctrl+V pastes.
        for p in [w, l] {
            assert_eq!(
                resolve(p, KeyId::Char('W'), mods(true, false, false, false)),
                Some(Action::Program)
            );
            assert_eq!(
                resolve(p, KeyId::Char('B'), mods(true, false, false, false)),
                Some(Action::DefineBlock)
            );
            assert_eq!(
                resolve(p, KeyId::Char('V'), mods(true, false, false, false)),
                Some(Action::Paste)
            );
            assert_eq!(
                resolve(p, KeyId::Char('W'), mods(false, false, false, true)),
                None
            );
        }
        // macOS: Cmd+W quits (close window path), Ctrl+W programs,
        // Cmd+V verifies, Ctrl+V pastes, Cmd+B fills, Ctrl+B defines.
        assert_eq!(
            resolve(m, KeyId::Char('W'), mods(false, false, false, true)),
            Some(Action::Exit)
        );
        assert_eq!(
            resolve(m, KeyId::Char('W'), mods(true, false, false, false)),
            Some(Action::Program)
        );
        assert_eq!(
            resolve(m, KeyId::Char('V'), mods(false, false, false, true)),
            Some(Action::Verify)
        );
        assert_eq!(
            resolve(m, KeyId::Char('V'), mods(true, false, false, false)),
            Some(Action::Paste)
        );
        assert_eq!(
            resolve(m, KeyId::Char('B'), mods(false, false, false, true)),
            Some(Action::FillDialog)
        );
        assert_eq!(
            resolve(m, KeyId::Char('B'), mods(true, false, false, false)),
            Some(Action::DefineBlock)
        );
    }

    #[test]
    fn standard_keys_are_bound() {
        let p = Platform::Linux;
        let none = mods(false, false, false, false);
        assert_eq!(resolve(p, KeyId::F(1), none), Some(Action::DetectChip));
        assert_eq!(resolve(p, KeyId::F(2), none), Some(Action::RepeatWrite));
        assert_eq!(resolve(p, KeyId::F(5), none), Some(Action::RefreshDevices));
        assert_eq!(resolve(p, KeyId::Delete, none), Some(Action::ClearAll));
        assert_eq!(
            resolve(p, KeyId::Char('Q'), mods(true, false, false, false)),
            Some(Action::Exit)
        );
        assert_eq!(
            resolve(p, KeyId::Char('B'), mods(true, false, false, false)),
            Some(Action::DefineBlock)
        );
    }

    #[test]
    fn modifiers_match_exactly() {
        let p = Platform::Linux;
        // Mod+Shift+V is insert paste, not paste; extra Alt disqualifies.
        assert_eq!(
            resolve(p, KeyId::Char('V'), mods(true, true, false, false)),
            Some(Action::InsertPaste)
        );
        assert_eq!(
            resolve(p, KeyId::Char('V'), mods(true, false, true, false)),
            None
        );
        assert_eq!(
            resolve(p, KeyId::Char('D'), mods(true, true, false, false)),
            Some(Action::Disconnect)
        );
        assert_eq!(
            resolve(p, KeyId::Char('D'), mods(true, false, false, false)),
            Some(Action::DetectChip)
        );
    }

    #[test]
    fn labels_use_platform_glyphs_and_hidden_aliases() {
        assert_eq!(
            chord_for(Action::SaveSelection, Platform::Linux).as_deref(),
            Some("Ctrl+Shift+S")
        );
        assert_eq!(
            chord_for(Action::SaveSelection, Platform::MacOs).as_deref(),
            Some("⇧⌘S")
        );
        assert_eq!(
            chord_for(Action::Verify, Platform::MacOs).as_deref(),
            Some("⌘V")
        );
        assert_eq!(
            chord_for(Action::Program, Platform::MacOs).as_deref(),
            Some("⌃W")
        );
        assert_eq!(
            chord_for(Action::Program, Platform::Windows).as_deref(),
            Some("Ctrl+W")
        );
        assert_eq!(
            chord_for(Action::RepeatWrite, Platform::Linux).as_deref(),
            Some("F2")
        );
        assert_eq!(
            menu_label("Read", Action::Read, Platform::Linux),
            "Read  Ctrl+R"
        );
        assert_eq!(
            tooltip_with_shortcut("Detect", Action::DetectChip, Platform::Linux),
            "Detect  [F1 / Ctrl+D]"
        );
        // Hidden alias does not replace the primary display chord.
        assert_eq!(
            chord_for(Action::Program, Platform::Linux).as_deref(),
            Some("Ctrl+W")
        );
    }
}
