// SPDX-License-Identifier: GPL-3.0-or-later
//! Native menu bar for the workbench.
//!
//! The bar lives in the platform window chrome (QMenuBar on Qt, the system
//! menubar on macOS, Win32/WinUI menus on Windows). Labels come from the i18n
//! catalog so switching languages updates the existing native menus in place.

use std::future::Future;
use std::pin::Pin;

use winio::prelude::*;

use crate::i18n::{Key, Lang, tr};
use crate::model::{Action, WorkbenchState};
use crate::shortcuts::{self, Platform};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuEvent {
    Action(Action),
    Toggle(Action),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuMsg {
    Action(Action),
    Toggle(Action),
}

struct Spec {
    top: Key,
    entries: &'static [SpecEntry],
}

fn menu_text(lang: Lang, key: Key, action: Action) -> String {
    shortcuts::menu_label(tr(lang, key), action, Platform::current())
}

#[derive(Clone, Copy)]
enum SpecEntry {
    Item(Key, Action),
    Check(Key, Action),
    Sep,
}

const MENU_SPECS: &[Spec] = &[
    Spec {
        top: Key::MenuFile,
        entries: &[
            SpecEntry::Item(Key::MiOpenFile, Action::OpenFile),
            SpecEntry::Item(Key::MiSaveBuffer, Action::SaveBuffer),
            SpecEntry::Item(Key::MiSaveSelection, Action::SaveSelection),
            SpecEntry::Item(Key::MiExportBackup, Action::ExportBackup),
            SpecEntry::Item(Key::MiSaveBackupDir, Action::SaveBackupDir),
            SpecEntry::Item(Key::MiSaveReadBuffer, Action::SaveReadBuffer),
            SpecEntry::Sep,
            SpecEntry::Item(Key::MiCloseBuffer, Action::CloseBuffer),
            SpecEntry::Item(Key::MiExit, Action::Exit),
        ],
    },
    Spec {
        top: Key::MenuEdit,
        entries: &[
            SpecEntry::Item(Key::MiCopy, Action::Copy),
            SpecEntry::Item(Key::MiCopyLog, Action::CopyLog),
            SpecEntry::Item(Key::MiCopyResults, Action::CopyResults),
            SpecEntry::Item(Key::MiCopyChipInfo, Action::CopyChipInfo),
            SpecEntry::Sep,
            SpecEntry::Item(Key::MiPaste, Action::Paste),
            SpecEntry::Item(Key::MiInsertPaste, Action::InsertPaste),
            SpecEntry::Item(Key::MiFill, Action::FillFF),
            SpecEntry::Item(Key::MiFillDialog, Action::FillDialog),
            SpecEntry::Sep,
            SpecEntry::Item(Key::MiSelectAll, Action::SelectAll),
            SpecEntry::Item(Key::MiJumpTo, Action::JumpTo),
            SpecEntry::Item(Key::MiDefineBlock, Action::DefineBlock),
        ],
    },
    Spec {
        top: Key::MenuBuffer,
        entries: &[
            SpecEntry::Item(Key::MiCopyReadToWrite, Action::CopyReadToWrite),
            SpecEntry::Item(Key::MiSwapBuffers, Action::SwapBuffers),
            SpecEntry::Item(Key::MiClearRead, Action::ClearRead),
            SpecEntry::Sep,
            SpecEntry::Item(Key::MiLoadDemo, Action::LoadDemo),
            SpecEntry::Item(Key::MiClearAll, Action::ClearAll),
        ],
    },
    Spec {
        top: Key::MenuDevice,
        entries: &[
            SpecEntry::Item(Key::MiAutoConnect, Action::AutoConnect),
            SpecEntry::Item(Key::MiConnect, Action::Connect),
            SpecEntry::Item(Key::MiDisconnect, Action::Disconnect),
            SpecEntry::Sep,
            SpecEntry::Item(Key::MiRefreshDevices, Action::RefreshDevices),
            SpecEntry::Item(Key::MiDeviceDetails, Action::DeviceDetails),
            SpecEntry::Item(Key::MiDetectNor, Action::DetectNor),
            SpecEntry::Item(Key::MiDetectNand, Action::DetectNand),
            SpecEntry::Item(Key::MiProbeI2c, Action::ProbeI2c),
        ],
    },
    Spec {
        top: Key::MenuOps,
        entries: &[
            SpecEntry::Item(Key::MiRead, Action::Read),
            SpecEntry::Item(Key::MiBlank, Action::Blank),
            SpecEntry::Item(Key::MiVerify, Action::Verify),
            SpecEntry::Sep,
            SpecEntry::Item(Key::MiAutoProgram, Action::AutoProgram),
            SpecEntry::Item(Key::MiStartAuto, Action::StartAuto),
            SpecEntry::Item(Key::MiProgram, Action::Program),
            SpecEntry::Item(Key::MiRepeatWrite, Action::RepeatWrite),
            SpecEntry::Item(Key::MiErase, Action::Erase),
            SpecEntry::Sep,
            SpecEntry::Item(Key::MiPreviewPlan, Action::PreviewPlan),
            SpecEntry::Item(Key::MiPatternCheck, Action::PatternCheck),
            SpecEntry::Sep,
            SpecEntry::Item(Key::MiStop, Action::Stop),
        ],
    },
    Spec {
        top: Key::MenuTools,
        entries: &[
            SpecEntry::Item(Key::MiSfdp, Action::Sfdp),
            SpecEntry::Item(Key::MiBadBlock, Action::BadBlock),
            SpecEntry::Item(Key::MiBenchmark, Action::Benchmark),
            SpecEntry::Item(Key::MiMassCopy, Action::MassCopy),
            SpecEntry::Item(Key::MiCopyDirection, Action::ToggleCopyDirection),
            SpecEntry::Sep,
            SpecEntry::Item(Key::MiFwUpgrade, Action::FirmwareUpgrade),
            SpecEntry::Item(Key::MiAdvanced, Action::Advanced),
            SpecEntry::Item(Key::MiMoreTools, Action::More),
        ],
    },
    Spec {
        top: Key::MenuView,
        entries: &[
            SpecEntry::Item(Key::MiLanguage, Action::ToggleLang),
            SpecEntry::Sep,
            SpecEntry::Check(Key::MiSingleView, Action::ToggleSingleView),
            SpecEntry::Check(Key::MiSyncScroll, Action::ToggleSyncScroll),
            SpecEntry::Check(Key::MiAlwaysOnTop, Action::ToggleAlwaysOnTop),
            SpecEntry::Check(Key::MiAutoPanel, Action::ToggleAutoPanel),
            SpecEntry::Sep,
            SpecEntry::Item(Key::MiChipDetails, Action::OpenChipDetails),
        ],
    },
];

enum EntryKind {
    Item {
        key: Key,
        action: Action,
        child: Child<MenuItem>,
    },
    Check {
        key: Key,
        action: Action,
        child: Child<CheckMenuItem>,
    },
    Sep {
        #[allow(dead_code)]
        child: Child<SeparatorMenuItem>,
    },
}

struct Section {
    entries: Vec<EntryKind>,
}

pub struct AppMenu {
    #[allow(dead_code)]
    bar: Child<MenuBar>,
    tops: Vec<Child<MenuBarItem>>,
    sections: Vec<Section>,
    last_lang: Option<Lang>,
}

impl AppMenu {
    /// Push the current language, enabled/disabled state and check states to
    /// the native menu items.
    pub fn sync(&mut self, state: &WorkbenchState, single_view: bool) -> winio::Result<()> {
        let lang = state.lang;
        let lang_changed = self.last_lang != Some(lang);
        if lang_changed {
            for (top, spec) in self.tops.iter_mut().zip(MENU_SPECS.iter()) {
                top.set_text(tr(lang, spec.top))?;
            }
        }
        for section in &mut self.sections {
            for entry in &mut section.entries {
                match entry {
                    EntryKind::Item { key, action, child } => {
                        if lang_changed {
                            child.set_text(menu_text(lang, *key, *action))?;
                        }
                        child.set_enabled(state.action_enabled(*action))?;
                    }
                    EntryKind::Check { key, action, child } => {
                        if lang_changed {
                            child.set_text(menu_text(lang, *key, *action))?;
                        }
                        child.set_enabled(state.action_enabled(*action))?;
                        let checked = match action {
                            Action::ToggleSingleView => single_view,
                            Action::ToggleSyncScroll => state.hex.sync_scroll,
                            Action::ToggleAlwaysOnTop => state.always_on_top,
                            Action::ToggleAutoPanel => state.auto_panel_open,
                            _ => false,
                        };
                        child.set_checked(checked)?;
                    }
                    EntryKind::Sep { .. } => {}
                }
            }
        }
        self.last_lang = Some(lang);
        Ok(())
    }
}

impl Component for AppMenu {
    type Error = winio::Error;
    type Event = MenuEvent;
    type Init<'a> = (BorrowedWindow<'a>, Lang);
    type Message = MenuMsg;

    async fn init(init: Self::Init<'_>, _sender: &ComponentSender<Self>) -> winio::Result<Self> {
        let (window, lang) = init;
        let bar = Child::<MenuBar>::init(window).await?;
        let mut tops = Vec::new();
        let mut sections = Vec::new();
        for spec in MENU_SPECS {
            let mut top = Child::<MenuBarItem>::init(&*bar).await?;
            top.set_text(tr(lang, spec.top))?;
            let mut entries = Vec::new();
            for se in spec.entries {
                match se {
                    SpecEntry::Sep => {
                        let child = Child::<SeparatorMenuItem>::init(&top).await?;
                        entries.push(EntryKind::Sep { child });
                    }
                    SpecEntry::Item(key, action) => {
                        let mut child = Child::<MenuItem>::init(&top).await?;
                        child.set_text(menu_text(lang, *key, *action))?;
                        entries.push(EntryKind::Item {
                            key: *key,
                            action: *action,
                            child,
                        });
                    }
                    SpecEntry::Check(key, action) => {
                        let mut child = Child::<CheckMenuItem>::init(&top).await?;
                        child.set_text(menu_text(lang, *key, *action))?;
                        entries.push(EntryKind::Check {
                            key: *key,
                            action: *action,
                            child,
                        });
                    }
                }
            }
            tops.push(top);
            sections.push(Section { entries });
        }
        Ok(Self {
            bar,
            tops,
            sections,
            last_lang: Some(lang),
        })
    }

    async fn start(&mut self, sender: &ComponentSender<Self>) -> ! {
        let mut futs: Vec<Pin<Box<dyn Future<Output = ()> + '_>>> = Vec::new();
        for section in &mut self.sections {
            for entry in &mut section.entries {
                match entry {
                    EntryKind::Item { action, child, .. } => {
                        let action = *action;
                        futs.push(Box::pin(async move {
                            child
                                .start(sender, |e| match e {
                                    MenuItemEvent::Click => Some(MenuMsg::Action(action)),
                                    _ => None,
                                })
                                .await;
                        }));
                    }
                    EntryKind::Check { action, child, .. } => {
                        let action = *action;
                        futs.push(Box::pin(async move {
                            child
                                .start(sender, |e| match e {
                                    CheckMenuItemEvent::Click => Some(MenuMsg::Toggle(action)),
                                    _ => None,
                                })
                                .await;
                        }));
                    }
                    EntryKind::Sep { .. } => {}
                }
            }
        }
        futures_util::future::join_all(futs).await;
        std::future::pending().await
    }

    async fn update(
        &mut self,
        message: Self::Message,
        sender: &ComponentSender<Self>,
    ) -> winio::Result<bool> {
        match message {
            MenuMsg::Action(action) => sender.output(MenuEvent::Action(action)),
            MenuMsg::Toggle(action) => sender.output(MenuEvent::Toggle(action)),
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_specs_cover_the_seven_required_top_level_menus() {
        let tops: Vec<Key> = MENU_SPECS.iter().map(|s| s.top).collect();
        assert_eq!(
            tops,
            vec![
                Key::MenuFile,
                Key::MenuEdit,
                Key::MenuBuffer,
                Key::MenuDevice,
                Key::MenuOps,
                Key::MenuTools,
                Key::MenuView
            ]
        );
        for spec in MENU_SPECS {
            assert!(!spec.entries.is_empty());
            let mut actions = std::collections::HashSet::new();
            for e in spec.entries {
                match e {
                    SpecEntry::Item(k, a) | SpecEntry::Check(k, a) => {
                        assert!(!tr(Lang::Zh, *k).is_empty());
                        assert!(!tr(Lang::En, *k).is_empty());
                        assert!(actions.insert(format!("{a:?}")), "duplicate action in menu");
                    }
                    SpecEntry::Sep => {}
                }
            }
        }
        let all: Vec<Action> = MENU_SPECS
            .iter()
            .flat_map(|s| s.entries.iter())
            .filter_map(|e| match e {
                SpecEntry::Item(_, a) | SpecEntry::Check(_, a) => Some(*a),
                SpecEntry::Sep => None,
            })
            .collect();
        for need in [
            Action::OpenFile,
            Action::SaveBuffer,
            Action::SaveSelection,
            Action::ExportBackup,
            Action::SaveBackupDir,
            Action::SaveReadBuffer,
            Action::AutoProgram,
            Action::StartAuto,
            Action::Read,
            Action::Blank,
            Action::Verify,
            Action::Program,
            Action::Erase,
            Action::Stop,
            Action::Sfdp,
            Action::BadBlock,
            Action::PatternCheck,
            Action::PreviewPlan,
            Action::Benchmark,
            Action::DetectNor,
            Action::DetectNand,
            Action::ProbeI2c,
            Action::MassCopy,
            Action::ToggleCopyDirection,
            Action::FirmwareUpgrade,
            Action::ToggleLang,
            Action::ToggleSingleView,
            Action::ToggleAlwaysOnTop,
            Action::ToggleAutoPanel,
            Action::DefineBlock,
            Action::RepeatWrite,
            Action::OpenChipDetails,
        ] {
            assert!(all.contains(&need), "menu missing {need:?}");
        }
    }
}
