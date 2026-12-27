# Legacy workbench feature parity

This document records the feature-by-feature comparison between the legacy
Windows-only workbench on `main` (`crates/omniprog-app/src/main.rs`,
`service.rs` and `i18n.rs` at `10adae4`) and the cross-platform Winio workbench
on `feat/cross-platform-native`. The legacy UI source was deleted in `20cb257`;
the archived files from `10adae4` were used as the reference for this audit.

## Inventory

| Layer | Legacy `main` at `10adae4` | Cross-platform branch |
| --- | --- | --- |
| Workbench UI messages | 99 `Message` variants | 60 `Action` variants + 12 `UiAction` variants + native widget events (`app.rs`) |
| Service/engine commands | 41 `Command` variants | 43 `omniprog-engine` `Command` variants |
| Service/engine events | 30 `Event` variants | 34 `omniprog-engine` `Event` variants |
| UI strings | Chinese literals translated through `i18n::tr` / `i18n::string` | 442 bilingual `Key` entries in `i18n.rs` plus typed `LogMsg` / `ResultMsg` formatting |
| Widgets/dialogs | WinUI `ComboBox`, `TextBox`, `CheckBox`, `Button`, `RichTextBlock`, four `ContentDialog`s, painted HEX/context menu | Native Winio `ComboBox`, `Edit`, `CheckBox`, `Button`, `ListBox`, native menu bar, painted overlays/HEX/context menu |

The new engine keeps the legacy operations and adds the typed prepare/execute
token gate, revisioned buffer updates, explicit Mock profiles, structured error
IDs and per-channel state. See `docs/architecture.md` for that boundary.

## Feature coverage

| Area | Legacy `main` capability | Cross-platform implementation | Representative tests |
| --- | --- | --- | --- |
| Window shell | Two-row top strip; device/interface controls, toolbar, left chip panel, dual HEX, range strip, log/results panes, footer; dark theme follows OS; minimum size; always-on-top; language toggle; close while busy refused | `layout.rs` painted workbench + native Winio widgets in `app.rs`; `WindowEvent::Resize` / `ThemeChanged` / `Close`; `platform.rs` min size, theme, always-on-top | `model_tests.rs`: `default_startup_selects_mock_disconnected_without_enumeration`, `pure_model_helpers_range_modes_selection_info_and_ui_toggles` |
| Connection | Interface/profile/device combos; refresh list; auto-probe `WinUSB → libusb → WCH → XTW-5` with per-backend skip lines, stop at first success, logged Mock fallback; connect/disconnect; hotplug refresh without reconnect; device details | `engine_sync.rs` `set_interface_index`, `set_profile_index`, `select_device_combo`, `refresh_devices`, `auto_probe`/`probe_step`, `connect`, `disconnect`, `device_details`, hotplug watcher; `omniprog-engine` `ListDevices` / `ConnectReal` / `ConnectMockProfile` | `auto_probe_walks_backends_sequentially_with_legacy_skip_lines`, `auto_probe_stops_at_first_success_without_touching_later_backends`, `auto_probe_from_connected_session_keeps_busy_without_disconnect_noise`, `hotplug_events_trigger_device_refresh_through_fake_watcher`, `hotplug_filters_unrelated_devices_and_defers_matching_refresh` |
| Mock | Explicit Mock profiles and demo buffers; auto-probe fallback; simulator labeled in connection summary | `Config`/`DeviceChoice`, `MockProfile` profiles, `ConnectMockProfile`; simulator marker in `connection_summary` and buffer names | `mock_xtw5f_is_explicit_simulator_and_allows_writes`, `ch341a_mock_demo_loads_write_and_read_buffers_through_engine`, `mock_connect_reports_selected_legacy_board_profile` |
| XTW-5 controls | Channel Auto / SPI1 / SPI2; speed Auto train / 18 / 9 / 4.5 / 2.25 / 1.125 MHz; read/write boost checkboxes; VCC override; SPI training; 36 MHz read-boost risk dialog accept/cancel; copy direction; production copy | `set_channel_index`, `set_speed_selector_index` (`speed_labels`, Auto-train synthetic entry), `is_xtw_36mhz_read_combo` + `Overlay::ReadBoostRisk`, `set_read_boost`/`set_write_boost`, `set_vcc_index`, `train_spi`, `toggle_copy_direction`, `request_production_copy`; engine `SetSpiSpeed`/`SetSpiChannel`/`SetSpiVcc`/`SetWriteBoost`/`SetReadBoost`/`TrainSpi` | `xtw_offline_controls_preselect_and_log_legacy_messages`, `xtw_auto_train_rejects_non_nor_selection_offline`, `xtw_disconnect_preserves_chip_selection_and_closes_only_risk_dialog`, `copy_direction_label_and_local_copy_errors_match_legacy` |
| XTW-5 firmware | Pick `.iap` file, confirmation dialog, BOOT recovery when disconnected, no cancel during flash, refresh/reapply after update | `app::pick_firmware`; `Overlay::FirmwareConfirm`; `firmware_confirm_accept/cancel`; engine `FlashFirmware` / `FlashFirmwareBoot`; `Event::FirmwareUpdated` path in `engine_sync.rs`; `request_stop` refuses while `OpKind::Firmware` | Desktop picker flow is platform-level; engine command and UI local-error paths covered in `model_tests.rs` (`model::tests` catalog and overlay tests) |
| Chip database | Family filter (immediate search) + debounced live query filter, Find/Enter flush, candidate list, detection result/candidates, manual selection, chip details/source-details toggle, NOR/NAND/I2C probes | `set_family_index` calls `send_search`; `set_search_query` schedules debounced search; `find_candidates` flushes and locates; `ComboBox`/`ListBox` widgets; `select_candidate_chip`; `detect_chip`/`detect_family`/`probe_i2c`; `select_detection_candidate`; `Overlay::ChipDetails`; `toggle_source_details`; `ChipInfo::detail_rows` / `source_details` | `engine_database_search_and_filters_populate_candidates`, `detect_select_manual_mismatch_blocks_program_until_redetect`, `overlay_and_source_scroll_clamp_to_painted_max` |
| Range and navigation | Offset/Length vs Start/End pair with mode toggle and sync; full-chip range; jump view; range validation messages; selection mirroring | `RangeMode`, `offset_text`/`length_text` + swapped alternate pair, `set_offset_text`, `set_length_text`, `toggle_range_mode`, `fill_all_range`, `jump_to_offset`, `legacy_range_or_local_error`, `checked_ui_range`, `sync_range_from_selection` | `pure_model_helpers_range_modes_selection_info_and_ui_toggles`, `jump_local_errors_and_quiet_success_match_legacy`, `shared_hex_selection_mirrors_panes_and_view_toggle_resets_like_legacy` |
| Buffers and HEX | Editable write buffer and read-only readback buffer; single/dual view; main/spare/security tabs; byte/nibble selection; arrow/Home/End/PageUp/PageDown/Shift/Ctrl+A/C/V; context menu Fill/Insert paste/Select all; copy/fill/insert/edit; sync scroll; diff coloring; row window virtualization | `hex.rs` `HexWorkspace`/`Selection`/`HexBuffer`; `model.rs` selection/paste/fill/clear/swap/copy helpers; `layout.rs` HEX layout and context menu; `paint.rs` virtualized rows; `app.rs` wheel, scrollbar drag, mouse drag and key handling; engine `EditBuffer`/`PasteBuffer`/`FillBuffer`/`SwapBuffers`/`ClearBuffer`/`CopyReadToWrite` | `edit_paste_fill_copy_and_clear_sync_engine_buffers`, `fill_dialog_matches_legacy_validation_messages_and_apply`, `pattern_dialog_matches_legacy_validation_messages_and_actions`, `channel_ui_cache_preserves_chip_source_pending_nibble_and_ranges` |
| Files and backups | Load BIN/ROM/IMG/HEX/IHEX at current range start; save selected range as BIN or extension-selected HEX/IHEX; pick backup folder; read-buffer export | `app.rs` `open_file`, `save_selection`, `save_buffer`, `export_read_buffer`, `save_backup_dir`; `model.rs` `request_load_file_at`, `request_save_selection`, `request_save_buffer`, `request_export_backup`, `write_save_range`/`read_save_range`; engine `LoadFile`/`SaveFile`/`SaveBackup` | `load_save_selection_and_backup_use_engine_file_commands` |
| Read/blank/verify/program/erase | Arbitrary-range operations; write confirmation with plan preview; differential write default; skip-blank independent warning; verify-after-write; fast verify when supported; erase literal with no verify; stop/cancel; busy guards | `begin_operation`, `request_confirm`, `preview_plan`, `confirm_accept` → `Prepare`/`Execute`, `request_stop`; `PlanView`; engine `PreviewPlan`/`Prepare`/`Execute`; fast verify selection via `fast_verify_enabled`; advanced `preserve_outside` and `force_slow_verify` options | `read_verify_blank_report_domain_results_and_jump_target`, `program_read_verify_erase_round_trip_through_engine`, `i2c_and_microwire_manual_selection_program_through_workbench`, `plan_preview_failures_match_legacy_bilingual_titles_and_results` |
| Auto sequence | Auto panel toggling; five steps (ID check, erase, blank, write, verify) all enabled by default; order and per-step sequence; differential/skip warnings; failure stops flow; simulation-aware logging | `toggle_auto_panel`, `toggle_auto_step`, `start_auto`, `dispatch_auto_stage`, `finish_auto_flow`; persisted `AutoSteps` and auto warnings in `i18n.rs` | `auto_program_runs_blank_erase_write_and_reports_completion`, `auto_start_silent_guards_and_local_errors_match_legacy` |
| Security registers | Security tabs per chip spec; auto-read on tab select; refresh; edit buffer and write; erase when supported; unsupported/not-read errors; cache cleared on connect/disconnect | `init_security_registers`, `sync_security_hex`, `select_security_register`, `select_tab`, `request_security_read/write/erase`, `apply_security_event`; engine `ReadSecurityRegister`, `Prepare` security mutations; `Event::SecurityRegister*` | `security_register_read_edit_write_erase_and_reconnect_match_legacy`, `security_register_local_errors_and_silent_guards_match_legacy`, `security_error_and_info_formatting_match_legacy_bilingual`, `security_register_prepare_failure_logs_and_results_match_legacy` |
| Tools | Pattern check dialog (byte/DWORD), preview plan, SFDP, bad-block scan, benchmark, device/chip details, copy direction, mass copy, firmware upgrade | `Overlay::Pattern`, `preview_plan`, `sfdp_info`, `scan_bad_blocks`, `benchmark`, `device_details`, `Overlay::ChipDetails`, `toggle_copy_direction`, `request_production_copy`, `pick_firmware`; engine commands for each | `pattern_dialog_matches_legacy_validation_messages_and_actions`, `copy_direction_label_and_local_copy_errors_match_legacy`, engine tests in `crates/omniprog-engine/tests/engine.rs` |
| Logs/results/notice | Scrollable log and result panes with follow/latest buttons, colored severity and selectable text; error InfoBar with dismiss; progress bars and elapsed/ETA/rate; status summary | Painted log/results panes with wheel/scrollbar follow and "latest" actions, `LogMsg`/`ResultMsg` localization, `dismiss_notice`, dual progress/footer; Edit-menu `CopyLog`/`CopyResults`/`CopyChipInfo` provide whole-pane diagnostic copy | `message_and_diagnostic_catalogs_are_complete_in_both_languages`, `overlay_and_source_scroll_clamp_to_painted_max` |
| Language/environment | Runtime Chinese/English switch re-rendering existing logs/results/dialogs; OS theme change; resize breakpoints | `i18n.rs` 442 keys + `set_lang`/`toggle_lang`; `LogMsg`/`ResultMsg`/`Overlay` formatting uses current `state.lang`; `WindowEvent::ThemeChanged` calls `platform::refresh_theme`; layout breakpoints in `layout.rs` | `message_and_diagnostic_catalogs_are_complete_in_both_languages`, `pure_model_helpers_range_modes_selection_info_and_ui_toggles` |

## Deliberate UI refactors and additions

These are intentional changes allowed by the port, not removed functionality:

1. **Diagnostic text copy replaces arbitrary text selection.** The legacy
   WinUI `TextBlock`/`RichTextBlock` panes allowed selecting a partial text
   range with the mouse. The Winio workbench paints those panes on a Canvas and
   provides Edit → Copy Operation Log / Copy Results / Copy Chip Info (full
   pane, localized log/result text) plus HEX selection copy. All diagnostic
   content remains available; only arbitrary partial text selection in the
   painted log/results/chip-detail panes changed. HEX selection copy/paste
   remains.
2. **Advanced operation options.** The legacy erase action hard-coded
   `preserve_outside = false` and had no force-slow-verify switch. The new Tools
   → Advanced overlay exposes both (`preserve_outside` default false,
   `force_slow_verify` default false); defaults preserve legacy behavior. The
   CLI exposes the same options.
3. **Extra buffer/file actions.** File → Save Buffer, Buffer → Swap Buffers /
   Clear Read / Load Demo / Clear All, File → Close Buffer and the explicit
   write/read/backup export actions are additive convenience actions over the
   legacy selection-save and read->write paths.
4. **Native menu bar.** File/Edit/Buffer/Device/Operations/Tools/View menus
   provide keyboard-accessible entry points for the same actions in addition to
   the painted toolbar and left-panel controls.

## Legacy message enumeration and new mapping

Every legacy `Message` variant in `crates/omniprog-app/src/main.rs:349` is
accounted for below. New entry points live in `app.rs`, `model.rs` and
`engine_sync.rs` unless noted.

| Legacy `Message` variant(s) | New counterpart |
| --- | --- |
| `Service(Event)` | `engine_sync.rs` `handle_event` (typed `Engine` event) |
| `TransportChanged`, `ProfileChanged`, `DeviceChanged`, `RefreshDevices` | `set_interface_index`, `set_profile_index`, `select_device` / `select_device_combo`, `refresh_devices` |
| `AutoProbe`, `Connect`, `Disconnect` | `auto_probe`, `connect`, `disconnect` |
| `SpiSpeedChanged`, `ChannelChanged`, `SpiVccChanged` | `set_speed_selector_index`, `set_channel_index`, `set_vcc_index` |
| `TrainXtwSpi`, `ReadBoostChanged`, `WriteBoostChanged` | `train_spi`, `set_read_boost`, `set_write_boost` |
| `PickXtwFirmware`, `XtwFirmwarePicked`, `XtwFirmwareConfirmClosed` | `app::pick_firmware`; `Overlay::FirmwareConfirm`; `firmware_confirm_accept` / `firmware_confirm_cancel` |
| `XtwReadBoostRiskClosed` | `Overlay::ReadBoostRisk`; `read_boost_risk_accept` / `read_boost_risk_cancel` |
| `ToggleXtwCopyDirection`, `RunXtwCopy` | `toggle_copy_direction`, `request_production_copy` |
| `ChipQueryChanged`, `ToggleSourceDetails`, `FamilyChanged`, `SearchChips` | `set_search_query`, `toggle_source_details`, `set_family_index` + `send_search`, `find_candidates` |
| `ChipPicked`, `CandidatePicked` | `select_candidate_chip`, `select_detection_candidate` |
| `DetectChip`, `DetectNor`, `DetectNand`, `ProbeI2c` | `detect_chip`, `detect_family`, `probe_i2c` |
| `OffsetChanged`, `LengthChanged`, `StartChanged`, `EndChanged`, `ToggleRangeMode` | `set_offset_text`, `set_length_text` (Start/End uses the same pair in `RangeMode::StartEnd`), `toggle_range_mode` |
| `SetFullRange`, `JumpHexView` | `fill_all_range`, `jump_to_offset` |
| `Read`, `BlankCheck`, `Verify` | `begin_operation(OpKind::Read/Blank/Verify)` |
| `PreviewPlan`, `RequestWrite`, `RequestErase`, `ConfirmClosed` | `preview_plan`, `request_confirm`, `confirm_accept` / `confirm_cancel` (engine `Prepare` / `Execute`) |
| `OpenPatternCheck`, `PatternDwordChanged`, `PatternValueChanged`, `PatternDialogClosed` | `open_pattern_dialog`, `pattern_dialog_set_dword`, `pattern_dialog_set_value`, `pattern_dialog_apply` / `pattern_dialog_cancel` |
| `PickLoadFile`, `LoadFilePicked` | `app::open_file` → `request_load_file_at` |
| `PickSaveFile`, `SaveFilePicked` | `app::save_selection` → `request_save_selection` |
| `PickBackupDir`, `BackupDirPicked` | `app::save_backup_dir` → `request_save_backup_dir` |
| `CopyReadToWrite`, `SelectBufferView` | `copy_read_to_write`, `select_buffer_view` |
| `VerifyChanged`, `DifferentialChanged`, `SkipBlankChanged` | `app.rs` `OptionChanged` writes `state.options.verify_after_write` / `differential_write` / `skip_blank` |
| `SelectHexTab` | `select_tab` / `select_security_register` |
| `RefreshSecurity`, `WriteSecurityRegister`, `EraseSecurityRegister` | `request_security_read`, `request_security_write`, `request_security_erase` |
| `HexSelectByte`, `HexDragTick` | `app.rs` hex mouse-down/`hex.begin_click_with`, `Tick` → `extend_hex_drag`; `hex.rs` `drag_to` / `end_drag` |
| `WindowHandleReady` | `platform.rs` cursor position / focus helpers (per-platform) |
| `HexRightClick`, `HexKey`, `HexChar`, `HexContextAction` | `app.rs` `handle_right_click`, `on_key_down`, `on_key_char`, painted `Overlay::HexMenu` fill/insert-paste/select-all |
| `FillOffsetChanged`, `FillLengthChanged`, `FillStartChanged`, `FillEndChanged`, `FillValueChanged`, `ToggleFillRangeMode`, `FillDialogClosed` | `fill_dialog_set_field`, `fill_dialog_toggle_mode`, `fill_dialog_apply` / `fill_dialog_cancel` |
| `CancelOperation` | `request_stop` (engine `Cancel`; firmware cancellation refused) |
| `ToggleAutoPanel`, `AutoIdChanged`, `AutoEraseChanged`, `AutoBlankChanged`, `AutoWriteChanged`, `AutoVerifyChanged`, `RunAuto` | `toggle_auto_panel`, `toggle_auto_step`, `start_auto` / `dispatch_auto_stage` / `finish_auto_flow` |
| `ReadSfdp`, `ScanBadBlocks`, `Benchmark` | `sfdp_info`, `scan_bad_blocks`, `benchmark` |
| `DismissInfo`, `ToggleAlwaysOnTop`, `ToggleLanguage` | `dismiss_notice`, `toggle_always_on_top`, `toggle_lang` |
| `LogScroll`, `DetailScroll`, `ScrollLogsToBottom`, `ScrollDetailsToBottom` | painted pane wheel/scrollbar clamping (`app.rs`) + `scroll_log_lines`, `scroll_detail_lines`, `jump_log_latest`, `jump_detail_latest` |
| `HexScroll`, `HexScrollTick` | `app.rs` wheel + painted scrollbar drag (`hex.rs` `scroll_by` / `scroll_to` / `clamp_scroll`) |
| `ColorSchemeChanged`, `WindowSizeChanged` | `WindowEvent::ThemeChanged` → `platform::refresh_theme`; `WindowEvent::Resize` → min-size enforcement + `layout::compute` |

## Verification notes

- `cargo test --workspace --locked` covers the workspace crates across core,
  transport, engine, platform, testkit, CLI and workbench; workbench model tests
  drive the real engine through explicit mock profiles and scripted providers.
- Synced with `main` 0.2.0: new chip families, BIN/HEX/S-record/CAP/EEP image
  loading, byte/word/random fill in the workbench dialog and engine, DWORD
  pattern checks, new transports (Windows-only backends gated), and all 0.2.0
  CLI commands are present on this branch.
- Existing core, transport, CLI and testkit tests are unchanged by the UI port
  and continue to cover all operation, planning, protocol, range, database and
  CLI behavior from `main`.
- A follow-up audit against the archived legacy sources also closed five edge
  cases: unsupported-chips Mock connect stays attached and recovers on chip
  selection; operation starts/confirmations preserve legacy HEX tab focus
  rules; log/results panes keep the reviewed lines anchored while scrolled
  back; manual Connect with an empty device list still attempts the backend and
  reports the real error; and resizing across HEX layout breakpoints resets
  scroll to the top. Regression tests cover each case.
- Linux packaging (`.deb` + portable tar.gz), release-content checks, Xvfb GUI
  smoke startup and Chinese/English rendering were exercised on this branch.
  macOS packaging and the AppKit backend still require validation on a real
  macOS host. Windows packaging is owned by `main` rather than this branch; the
  cross-platform branch's Windows-only transport modules are `cfg(windows)`
  gated and unsupported on Linux/macOS hosts.
