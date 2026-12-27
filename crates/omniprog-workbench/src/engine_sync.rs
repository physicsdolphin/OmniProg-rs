// SPDX-License-Identifier: GPL-3.0-or-later
//! Engine boundary for the workbench: command dispatch, non-blocking event
//! pumping, device/session/chip/buffer synchronisation and operation flow.
//!
//! The engine worker owns the programmer session and safety gates. This module
//! translates its structured events into [`WorkbenchState`] updates and typed
//! UI log/result entries, localizing any prose later through the i18n catalog.

use std::path::PathBuf;

use omniprog_core::bus::{MemoryPattern, SpiChannelSetting, SpiSpeed, SpiVcc};
use omniprog_core::range::ByteRange;
use omniprog_engine::{
    BufferPatch, BufferPlane, BufferResetReason, BufferSide, BufferSnapshot, BufferUpdate, ChipRow,
    ChipSelectionSource, Command, DetectionOutcome, DetectionSummary, DeviceSessionInfo,
    DisconnectReason, EngineError, EraseRequest, Event, LogLevel, MessageId, MockProfile,
    MutationRequest, OperationId, OperationProgress, OperationResult, OperationSummary, Params,
    PlanPreviewEvent, PreparedOperation, ReadBufferSource, SecurityRegisterView, WriteBufferSource,
    WriteRequest,
};
use omniprog_platform::{
    Diagnostic, DiagnosticParamKey, DiagnosticSeverity, HOTPLUG_POLL_INTERVAL, HotplugDevice,
    HotplugEvent,
};
use omniprog_transport::DriverBackend;

use crate::hex::{HexBuffer, HexSide, HexWorkspace, Nibble};
use crate::i18n::{
    ChipIdOutcome, CopyLocalUiError, DetectionOutcomeKind, Key, LogMsg, ResultMsg,
    SecurityActionKind, Severity, TrainingAttemptView, UiError,
};
use crate::model::*;

fn p_text<'a>(params: &'a Params, key: &str) -> Option<&'a str> {
    params.get(key).and_then(|v| v.as_text())
}

fn p_bytes_display(params: &Params, key: &str) -> Option<String> {
    match params.get(key)? {
        omniprog_engine::ParamValue::Bytes(bytes) => Some(
            bytes
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    }
}

fn p_u64(params: &Params, key: &str) -> Option<u64> {
    params.get(key).and_then(|v| v.as_u64())
}

fn channel_selector_index(setting: SpiChannelSetting) -> usize {
    match setting {
        SpiChannelSetting::Auto => 0,
        SpiChannelSetting::Fixed(0) => 1,
        SpiChannelSetting::Fixed(_) => 2,
    }
}

fn parse_hex_in_detail(detail: Option<&str>) -> Option<u64> {
    let detail = detail?;
    let start = detail.find("0x").or_else(|| detail.find("0X"))?;
    let rest = &detail[start + 2..];
    let end = rest
        .find(|c: char| !c.is_ascii_hexdigit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    u64::from_str_radix(&rest[..end], 16).ok()
}

fn hex_side(side: BufferSide) -> HexSide {
    match side {
        BufferSide::Read => HexSide::Read,
        BufferSide::Write => HexSide::Write,
    }
}

fn footer_failure_for_operation(operation: OperationId) -> FooterFailure {
    match operation {
        OperationId::Read => FooterFailure::Read,
        OperationId::Verify => FooterFailure::Verify,
        OperationId::VerifyChipId => FooterFailure::ChipId,
        OperationId::BlankCheck => FooterFailure::Blank,
        OperationId::PatternCheck => FooterFailure::Pattern,
        OperationId::Write => FooterFailure::Write,
        OperationId::Erase => FooterFailure::Erase,
        OperationId::SecurityRegisterRead => FooterFailure::SecurityRead,
        OperationId::SecurityRegisterWrite => FooterFailure::SecurityWrite,
        OperationId::SecurityRegisterErase => FooterFailure::SecurityErase,
        OperationId::CopyToSecondChip => FooterFailure::Copy,
        OperationId::Sfdp => FooterFailure::Sfdp,
        OperationId::ScanBadBlocks => FooterFailure::BadBlocks,
        OperationId::Benchmark => FooterFailure::Benchmark,
        OperationId::SpiTrain => FooterFailure::Train,
        OperationId::FirmwareUpdate => FooterFailure::Firmware,
    }
}

fn op_kind_for_operation(operation: OperationId) -> Option<OpKind> {
    match operation {
        OperationId::Read => Some(OpKind::Read),
        OperationId::BlankCheck => Some(OpKind::Blank),
        OperationId::Verify => Some(OpKind::Verify),
        OperationId::Write => Some(OpKind::Program),
        OperationId::Erase => Some(OpKind::Erase),
        OperationId::PatternCheck => Some(OpKind::PatternCheck),
        OperationId::VerifyChipId => Some(OpKind::ChipId),
        OperationId::SecurityRegisterRead => Some(OpKind::SecurityRead),
        OperationId::SecurityRegisterWrite => Some(OpKind::SecurityWrite),
        OperationId::SecurityRegisterErase => Some(OpKind::SecurityErase),
        OperationId::CopyToSecondChip => Some(OpKind::Copy),
        OperationId::SpiTrain => Some(OpKind::Train),
        OperationId::Benchmark => Some(OpKind::Benchmark),
        OperationId::Sfdp => Some(OpKind::Sfdp),
        OperationId::ScanBadBlocks => Some(OpKind::BadBlock),
        OperationId::FirmwareUpdate => Some(OpKind::Firmware),
    }
}

fn is_plan_failure_error(id: MessageId) -> bool {
    matches!(
        id,
        MessageId::MutationBlockedNoChip
            | MessageId::MutationBlockedRangeInvalid
            | MessageId::MutationBlockedBufferChanged
            | MessageId::MutationBlockedUnsupported
    )
}

fn is_prepare_block_error(id: MessageId) -> bool {
    matches!(
        id,
        MessageId::MutationBlockedReadOnly
            | MessageId::MutationBlockedIndeterminate
            | MessageId::MutationBlockedNoSession
            | MessageId::MutationBlockedNoChip
            | MessageId::MutationBlockedChannelAuto
            | MessageId::MutationBlockedUnsupportedChannel
            | MessageId::MutationBlockedChipMismatch
            | MessageId::MutationBlockedChipNotWritable
            | MessageId::MutationBlockedChipIdentityUnverifiable
            | MessageId::MutationBlockedTokenInvalid
            | MessageId::MutationBlockedSessionChanged
            | MessageId::MutationBlockedDeviceChanged
            | MessageId::MutationBlockedChannelChanged
            | MessageId::MutationBlockedChipChanged
            | MessageId::MutationBlockedGeometryChanged
            | MessageId::MutationBlockedSettingsChanged
            | MessageId::MutationBlockedBufferChanged
            | MessageId::MutationBlockedRangeInvalid
            | MessageId::MutationBlockedUnsupported
            | MessageId::MutationBlockedCopySource
            | MessageId::MutationBlockedCopyDestination
            | MessageId::MutationBlockedCopyGeometry
            | MessageId::MutationBlockedCopySizeMismatch
    )
}

fn backend_is_xtw5(backend: DriverBackend) -> bool {
    matches!(backend, DriverBackend::Xtw5)
}

fn real_device_choice(backend: DriverBackend) -> DeviceChoice {
    if backend == DriverBackend::Xtw5 {
        DeviceChoice::RealXtw5
    } else {
        DeviceChoice::RealCh341a
    }
}

/// Maps a USB device to the XTW-5 vs CH341A split used by legacy hotplug
/// filtering (`VID_1A86` + `PID_1001` or `PID_5512`).
fn hotplug_kind(device: &HotplugDevice) -> Option<bool> {
    if device.vendor_id != 0x1A86 {
        return None;
    }
    match device.product_id {
        0x1001 => Some(true),
        0x5512 => Some(false),
        _ => None,
    }
}

fn range_envelope(ranges: &[ByteRange]) -> Option<ByteRange> {
    let start = ranges.iter().map(|range| range.offset).min()?;
    let end = ranges
        .iter()
        .filter_map(|range| range.end())
        .max()
        .unwrap_or(start);
    (end > start).then(|| ByteRange::new(start, end - start))
}

// ---------------------------------------------------------------------------
// Timer tick: drain events + poll hotplug
// ---------------------------------------------------------------------------

impl WorkbenchState {
    /// Non-blocking UI pump. Returns true when visible state changed.
    pub fn tick(&mut self) -> bool {
        let mut changed = false;
        let events = self.engine.drain_events();
        if !events.is_empty() {
            changed = true;
            for event in events {
                self.handle_event(event);
            }
        }
        if self.flush_pending_search() {
            changed = true;
        }
        if self.poll_hotplug() {
            changed = true;
        }
        changed
    }

    fn poll_hotplug(&mut self) -> bool {
        let now = omniprog_platform::monotonic_now();
        let mut changed = false;
        if let Some((backend, due)) = self.pending_hotplug_refresh
            && now >= due
        {
            self.pending_hotplug_refresh = None;
            self.send(Command::ListDevices { backend });
            changed = true;
        }
        if now.duration_since(self.last_hotplug_poll) < HOTPLUG_POLL_INTERVAL {
            return changed;
        }
        self.last_hotplug_poll = now;
        let events = match self.hotplug.as_mut() {
            Some(watcher) => watcher.poll_events(),
            None => return changed,
        };
        for event in events {
            if self.handle_hotplug_event(event, now) {
                changed = true;
            }
        }
        changed
    }

    fn handle_hotplug_event(&mut self, event: HotplugEvent, now: std::time::Instant) -> bool {
        // Legacy registers CM_Notify for VID_1A86 PID_1001 (XTW-5) and
        // PID_5512 (CH341A). Ignore unrelated USB traffic.
        let selected = TransportChoice::from_index(self.interface_index).backend();
        let connected_kind = self
            .session
            .as_ref()
            .filter(|session| !session.simulated)
            .and_then(|session| session.backend.as_deref())
            .map(|backend| backend.eq_ignore_ascii_case("xtw5"));
        match event {
            HotplugEvent::Connected(device) => {
                let Some(kind_xtw5) = hotplug_kind(&device) else {
                    return false;
                };
                let Some(backend) = selected else {
                    return false;
                };
                if backend_is_xtw5(backend) != kind_xtw5 {
                    return false;
                }
                // Let the driver finish publishing the new interface before
                // enumerating; defer instead of sleeping on the UI thread.
                let due = now + std::time::Duration::from_millis(250);
                self.pending_hotplug_refresh = Some((backend, due));
                true
            }
            HotplugEvent::Disconnected(device) => {
                let kind_xtw5 = match device.as_ref() {
                    Some(device) => match hotplug_kind(device) {
                        Some(kind) => kind,
                        None => return false,
                    },
                    None => match connected_kind {
                        Some(kind) => kind,
                        None => return false,
                    },
                };
                match connected_kind {
                    Some(connected_xtw5) if connected_xtw5 == kind_xtw5 => {
                        self.send(Command::UsbDevicesChanged);
                        true
                    }
                    _ => false,
                }
            }
            HotplugEvent::Rescan => {
                if let Some(backend) = selected {
                    self.send(Command::ListDevices { backend });
                } else {
                    self.send(Command::ListDevices {
                        backend: DriverBackend::Xtw5,
                    });
                    self.send(Command::ListDevices {
                        backend: DriverBackend::WinUsb,
                    });
                }
                true
            }
        }
    }

    // -- event dispatch ----------------------------------------------------

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::Log(entry) => self.handle_log(entry),
            Event::Error(error) => self.handle_error(error),
            Event::State(_) => {}
            Event::DevicesListed { backend, devices } => {
                self.handle_devices_listed(backend, devices);
            }
            Event::Connected { session, chip, .. } => {
                self.handle_connected(*session, chip);
            }
            Event::Disconnected { reason } => self.handle_disconnected(reason),
            Event::SpiSpeedApplied { speed, ok } => self.handle_speed_applied(speed, ok),
            Event::SpiChannelApplied { binding, ok } => {
                self.handle_channel_applied(binding, ok);
            }
            Event::SpiVccApplied { vcc, ok } => self.handle_vcc_applied(vcc, ok),
            Event::SpiWriteBoostApplied { enabled, ok } => {
                self.handle_write_boost_applied(enabled, ok);
            }
            Event::SpiReadBoostApplied { enabled, ok } => {
                self.handle_read_boost_applied(enabled, ok);
            }
            Event::SpiTrainingFinished {
                speed,
                read_boost,
                reference_offset,
                reference_len,
                reference_crc32,
                attempts,
            } => self.handle_training_finished(
                speed,
                read_boost,
                reference_offset,
                reference_len,
                reference_crc32,
                attempts,
            ),
            Event::I2cProbe { addresses } => {
                self.error_notice = None;
                self.push_result(Severity::Info, ResultMsg::I2cProbe { addresses });
            }
            Event::SecurityRegisterRead { data } => {
                self.handle_security_event(SecurityActionKind::Read, data);
            }
            Event::SecurityRegisterWritten { data } => {
                self.handle_security_event(SecurityActionKind::Write, data);
            }
            Event::SecurityRegisterErased { data } => {
                self.handle_security_event(SecurityActionKind::Erase, data);
            }
            Event::TokenConsumed { .. } | Event::TokensInvalidated { .. } => {}
            Event::ChipSearchResults {
                query,
                family,
                total,
                items,
            } => {
                let expected_family = FamilyFilter::ALL
                    .get(self.family_index)
                    .copied()
                    .unwrap_or(FamilyFilter::All)
                    .to_core();
                if query == self.search_query && family == expected_family {
                    self.apply_search_results(&items, total);
                }
            }
            Event::ChipSelected {
                channel,
                chip,
                source,
            } => {
                self.ensure_ui_channel(channel);
                self.handle_chip_selected(&chip, source);
            }
            Event::ChipSelectionCleared { channel } => {
                self.ensure_ui_channel(channel);
                self.clear_chip_selection_context();
            }
            Event::Detection {
                channel, summary, ..
            } => {
                self.ensure_ui_channel(channel);
                self.handle_detection(summary);
            }
            Event::PlanPreview(preview) => self.handle_plan_preview(preview),
            Event::FirmwareUpdated {
                ok,
                firmware,
                path,
                error,
                elapsed_ms,
                reconnected,
            } => self.handle_firmware_updated(ok, firmware, path, error, elapsed_ms, reconnected),
            Event::OperationStarted { operation, .. } => {
                self.handle_operation_started(operation);
            }
            Event::Progress(progress) => self.handle_progress(progress),
            Event::OperationFinished(result) => self.handle_operation_finished(result),
            Event::BufferReset {
                channel,
                reason,
                snapshot,
            } => {
                self.ensure_ui_channel(channel);
                self.apply_snapshot(snapshot, Some(reason));
            }
            Event::BufferUpdated { update } => {
                let channel = update.channel;
                self.ensure_ui_channel(channel);
                self.apply_update(update);
            }
            Event::BufferSnapshot { snapshot } => self.apply_snapshot(snapshot, None),
            Event::SfdpRead {
                sfdp,
                applied,
                apply_error,
                ..
            } => {
                self.error_notice = None;
                self.push_result(
                    Severity::Info,
                    ResultMsg::SfdpInfo {
                        sfdp: Box::new(sfdp),
                        applied,
                        apply_error,
                    },
                );
                if self.op.kind == Some(OpKind::Sfdp) {
                    self.op = OperationState::idle();
                }
            }
            Event::BadBlocks { blocks } => {
                self.pending_bad_blocks = blocks;
            }
            Event::Prepared(prepared) => self.handle_prepared(*prepared),
            Event::IndeterminateChanged { state } => match state {
                Some(state) => {
                    self.uncertain = true;
                    self.indeterminate = Some(state);
                }
                None => {
                    self.uncertain = false;
                    self.indeterminate = None;
                }
            },
        }
    }

    fn handle_log(&mut self, entry: omniprog_engine::LogEntry) {
        let id = entry.message_id;
        let params = entry.params;
        let detail = entry.technical_detail;
        let raw_level = entry.level;
        let mut level = match raw_level {
            LogLevel::Info => Severity::Info,
            LogLevel::Warning => Severity::Warn,
            LogLevel::Error => Severity::Error,
        };
        if raw_level == LogLevel::Error
            && !matches!(
                id,
                MessageId::MutationPrepared
                    | MessageId::MutationCompleted
                    | MessageId::MutationFailed
                    | MessageId::TokenIssued
                    | MessageId::TokenConsumed
                    | MessageId::TokenInvalidated
            )
            && let Some(intent) = self.pending_preview.as_ref()
            && is_plan_failure_error(id)
        {
            let failure = crate::i18n::PlanFailure {
                build: intent.open_confirm,
                id,
                params,
                detail,
            };
            self.push_log(Severity::Error, LogMsg::PlanFailure(Box::new(failure)));
            return;
        }
        if id == MessageId::BlankCheckFailed
            && self
                .auto_flow
                .as_ref()
                .is_some_and(|flow| flow.stage == AutoStage::Blank)
        {
            level = Severity::Warn;
        }
        if level == Severity::Error
            && self.suppress_next_error == Some(id)
            && self.suppress_error_downgrade
        {
            level = Severity::Warn;
        }
        // Engine safety bookkeeping (prepare/token lifecycle) has no legacy
        // user-facing log lines; failures arrive separately as errors.
        // Successful database/search bookkeeping is also silent in legacy.
        // Auto-probe reports its own per-backend lines and never logs the
        // intermediate device counts or the silent session replacement.
        if matches!(
            id,
            MessageId::MutationPrepared
                | MessageId::MutationCompleted
                | MessageId::MutationFailed
                | MessageId::TokenIssued
                | MessageId::TokenConsumed
                | MessageId::TokenInvalidated
                | MessageId::DatabaseLoaded
                | MessageId::ChipsFound
        ) || (self.probe_active
            && matches!(
                id,
                MessageId::DevicesListed
                    | MessageId::DeviceDisconnected
                    | MessageId::ConnectionFailed
                    | MessageId::DeviceListFailed
            ))
        {
            return;
        }
        if id == MessageId::HardwareConnected
            && self.probe_active
            && let Some(DeviceTarget::Real { backend, .. }) = self.probe_current.as_ref()
        {
            let backend = TransportChoice::from_backend(*backend).label_key();
            self.push_log(Severity::Info, LogMsg::AutoProbeConnected { backend });
        }
        match id {
            MessageId::FileSaved if p_text(&params, "source") == Some("write") => {
                let name = p_text(&params, "file").map(str::to_string);
                if let Some(buf) = self.hex.buffers.get_mut(HexSide::Write.index()) {
                    if let Some(name) = name {
                        buf.file_name = Some(name);
                    }
                    buf.dirty = false;
                    buf.simulated = false;
                }
            }
            _ => {}
        }
        let chip_id_result = match id {
            MessageId::ChipIdPassed => Some(ResultMsg::ChipIdResult {
                family: p_text(&params, "family").unwrap_or("").to_string(),
                outcome: ChipIdOutcome::Passed {
                    expected: p_bytes_display(&params, "expected").unwrap_or_else(|| "-".into()),
                    actual: p_bytes_display(&params, "actual").unwrap_or_else(|| "-".into()),
                },
            }),
            MessageId::ChipIdSkipped => Some(ResultMsg::ChipIdResult {
                family: p_text(&params, "family").unwrap_or("").to_string(),
                outcome: ChipIdOutcome::Skipped {
                    note: p_text(&params, "note")
                        .unwrap_or("该芯片不提供标准 ID")
                        .to_string(),
                },
            }),
            _ => None,
        };
        self.push_log(level, LogMsg::Engine { id, params, detail });
        if let Some(msg) = chip_id_result {
            self.push_result(Severity::Ok, msg);
        }
    }

    fn handle_error(&mut self, error: EngineError) {
        self.dismissed_notice = None;
        let probe_failure = error.message_id == MessageId::ConnectionFailed
            && self.probe_active
            && matches!(self.probe_current, Some(DeviceTarget::Real { .. }));
        let probe_list_failure =
            error.message_id == MessageId::DeviceListFailed && self.probe_active;
        let suppressed = self.suppress_next_error.take() == Some(error.message_id);
        self.suppress_error_downgrade = false;
        let plan_failure = match self.pending_preview.take() {
            Some(intent) if !suppressed && is_plan_failure_error(error.message_id) => {
                Some(crate::i18n::PlanFailure {
                    build: intent.open_confirm,
                    id: error.message_id,
                    params: error.params.clone(),
                    detail: error.detail.clone(),
                })
            }
            _ => None,
        };
        if let Some(failure) = plan_failure {
            let failure = Box::new(failure);
            self.error_notice = Some(ErrorNotice::PlanFailure(failure.clone()));
            let result = ResultMsg::PlanFailure(failure);
            self.footer_text = FooterText::Result(Box::new(result.clone()));
            self.push_result(Severity::Error, result);
            return;
        }
        if !suppressed
            && error.message_id != MessageId::ConnectionFailed
            && error.message_id != MessageId::DeviceListFailed
        {
            self.error_notice = Some(ErrorNotice::Engine(error.clone()));
        }

        let mut pending_prepare_failed = false;
        let mut prepare_failure_kind = None;
        if self.pending_prepare && !suppressed && is_prepare_block_error(error.message_id) {
            prepare_failure_kind = self.pending_prepare_kind;
            self.pending_prepare = false;
            self.pending_prepare_kind = None;
            pending_prepare_failed = true;
        }
        match error.message_id {
            MessageId::ConnectionFailed => {
                if !probe_failure {
                    self.connecting = false;
                    self.connection_error = Some(ConnectionFailure {
                        message_id: error.message_id,
                        params: error.params.clone(),
                        detail: error.detail.clone(),
                    });
                }
                if self.probe_active
                    && let Some(DeviceTarget::Real { backend, .. }) = self.probe_current.clone()
                {
                    let label = TransportChoice::from_backend(backend).label_key();
                    let reason = probe_reason_for_error(&error);
                    self.push_log(
                        Severity::Info,
                        LogMsg::AutoProbeSkip {
                            backend: label,
                            reason,
                        },
                    );
                }
                if !probe_failure {
                    let backend = p_text(&error.params, "backend").map(str::to_string);
                    self.diagnostic = diagnose_failure(backend.as_deref(), &error);
                    if let Some(diagnostic) = self.diagnostic.clone() {
                        self.push_result(Severity::Error, ResultMsg::Diagnostic { diagnostic });
                    }
                }
            }
            MessageId::DeviceListFailed => {
                let backend_param = p_text(&error.params, "backend").map(str::to_string);
                let slot = backend_param.as_deref().and_then(backend_slot);
                if let Some(slot) = slot {
                    self.listed[slot] = true;
                    self.list_failed[slot] = true;
                    self.list_failed_reason[slot] = Some(probe_reason_for_error(&error));
                }
                if probe_list_failure {
                    // Sequential legacy AutoConnect treats a failed enumeration
                    // as a per-backend skip and immediately tries the next one.
                    if let Some(slot) = slot
                        && self.probe_waiting_list == Some(slot)
                    {
                        let reason =
                            self.list_failed_reason[slot].unwrap_or(Key::ProbeReasonSkipped);
                        self.push_log(
                            Severity::Info,
                            LogMsg::AutoProbeSkip {
                                backend: TransportChoice::from_index(slot).label_key(),
                                reason,
                            },
                        );
                        self.probe_waiting_list = None;
                        self.probe_step();
                    }
                } else {
                    self.maybe_start_pending_connect();
                }
            }
            MessageId::FirmwareUpdateFailed if self.op.kind == Some(OpKind::Firmware) => {
                self.op = OperationState::idle();
            }
            MessageId::SpiTrainingFailed => {
                if self.speed_auto_train {
                    self.speed_auto_train = false;
                    self.read_boost_enabled = false;
                    self.read_boost_applied = false;
                    self.write_boost_enabled = false;
                    self.write_boost_applied = false;
                    if matches!(self.overlay, Overlay::ReadBoostRisk(_)) {
                        self.overlay = Overlay::None;
                    }
                    self.push_log(
                        Severity::Warn,
                        LogMsg::Ui {
                            key: Key::UiAutoTrainFailed,
                        },
                    );
                }
                if let Some(session) = self.session.as_ref() {
                    let base = SpeedOption::from_engine(session.settings.spi_speed);
                    self.speed_index = session
                        .speeds
                        .iter()
                        .position(|s| *s == base)
                        .unwrap_or(self.speed_index);
                }
                self.speed_dirty = false;
                if self.op.kind == Some(OpKind::Train) {
                    self.op = OperationState::idle();
                }
            }
            MessageId::SecurityRegisterReadFailed
            | MessageId::SecurityRegisterWriteFailed
            | MessageId::SecurityRegisterEraseFailed => {
                for reg in &mut self.security_regs {
                    reg.loading = false;
                }
                if matches!(
                    self.op.kind,
                    Some(OpKind::SecurityRead | OpKind::SecurityWrite | OpKind::SecurityErase)
                ) {
                    self.op = OperationState::idle();
                }
            }
            MessageId::PatternCheckFailed if self.op.kind == Some(OpKind::PatternCheck) => {
                self.op = OperationState::idle();
            }
            _ => {}
        }

        let mut abort_auto = pending_prepare_failed;
        if !suppressed {
            let pending_prepare_was = self.pending_prepare;
            if pending_prepare_was || pending_prepare_failed || self.op.busy() {
                if self.auto_flow.is_some() {
                    self.auto_flow = None;
                    abort_auto = true;
                }
                self.pending_prepare = false;
                self.pending_prepare_kind = None;
                self.pending_confirm = None;
                self.pending_copy = None;
                if self.op.busy() {
                    self.op = OperationState::idle();
                }
            }
        }
        if abort_auto {
            self.push_log(
                Severity::Warn,
                LogMsg::Ui {
                    key: Key::UiAutoAborted,
                },
            );
        }

        if !suppressed && !probe_failure && !probe_list_failure {
            let security_error = matches!(
                error.message_id,
                MessageId::SecurityRegisterReadFailed
                    | MessageId::SecurityRegisterWriteFailed
                    | MessageId::SecurityRegisterEraseFailed
                    | MessageId::MutationBlockedNoSession
                    | MessageId::MutationBlockedNoChip
                    | MessageId::MutationBlockedUnsupported
                    | MessageId::MutationBlockedRangeInvalid
            );
            let failure_source = FailureDetail::Engine(Box::new(error.clone()));
            let result = ResultMsg::EngineError {
                id: error.message_id,
                params: error.params,
                detail: error.detail,
            };
            if matches!(prepare_failure_kind, Some(OpKind::Copy)) {
                self.footer_text = FooterText::Failure {
                    title: FooterFailure::Copy,
                    detail: Some(failure_source),
                };
            } else if security_error {
                self.footer_text = FooterText::EngineError(Box::new(result.clone()));
            } else if let FooterText::Failure { detail, .. } = &mut self.footer_text {
                if detail.as_ref().is_none_or(FailureDetail::is_empty) {
                    *detail = Some(failure_source);
                }
            } else {
                self.footer_text = FooterText::EngineError(Box::new(result.clone()));
            }
            self.push_result(Severity::Error, result);
        }
    }

    fn handle_connected(&mut self, info: DeviceSessionInfo, chip: Option<ChipRow>) {
        let mut view = session_view_from(&info);
        let sim = view.simulated;
        let connected_backend = info.identity.backend;
        let connected_profile = info.identity.profile_id.clone();
        let probe_target = self.probe_current.take();
        self.error_notice = None;
        let xtw = self.is_xtw5_interface() || connected_backend == Some(DriverBackend::Xtw5);
        let was_firmware_updating = self.op.kind == Some(OpKind::Firmware);
        let speed_dirty = self.speed_dirty;
        let auto_train = self.speed_auto_train;
        let channel_supported = view.channel_capable && xtw;
        self.probe_active = false;
        self.probe_slots.clear();
        self.probe_waiting_list = None;
        self.probe_fallback_mock = false;
        self.dismissed_notice = None;
        self.read_only = view.read_only.clone();
        let active_channel = view
            .channel_binding
            .active
            .unwrap_or(view.channel_binding.resolved);
        self.ensure_ui_channel(active_channel);
        if auto_train {
            // Auto train starts with manual boost flags off; training re-applies
            // read boost only when the 36 MHz phase passes.
            self.read_boost_enabled = false;
            self.read_boost_applied = false;
            self.write_boost_enabled = false;
            self.write_boost_applied = false;
        }
        if channel_supported && self.channel_index >= 3 {
            self.channel_index = 0;
        }
        // Legacy preserves the user's speed selection across connection.
        let speed_len = if xtw {
            self.base_speeds().len()
        } else {
            view.speeds.len()
        };
        self.speed_index = self.speed_index.min(speed_len.saturating_sub(1));
        view.channel_capable = channel_supported;
        self.session = Some(view.clone());
        self.connected = true;
        self.connecting = false;
        self.buffers_ready = false;
        self.connection_error = None;
        self.op = OperationState::idle();
        self.footer_text = FooterText::Default;
        self.diagnostic = None;
        self.dismissed_notice = None;
        self.pending_preview = None;
        // Legacy clears cached security-register contents on every connect.
        for reg in &mut self.security_regs {
            reg.data = None;
            reg.modified = false;
            reg.loading = false;
            reg.elapsed_ms = 0;
        }
        self.sync_security_hex();
        if let Some(DeviceTarget::Real { backend, .. }) = &probe_target {
            let choice = TransportChoice::from_backend(*backend);
            self.interface_index = choice.index();
            // Legacy TransportSelected resets the profile combo to its first
            // entry and the device combo to `自动选择` on a successful probe.
            self.profile_index = 0;
            self.device_auto_select = true;
            self.devices = self.rebuild_device_list();
            if let Some(pos) = self
                .devices
                .iter()
                .position(|d| d.target == probe_target.clone().unwrap())
            {
                self.selected_device = pos;
            }
        } else if let Some(backend) = connected_backend {
            let choice = TransportChoice::from_backend(backend);
            if self.interface_index == TransportChoice::Mock.index() {
                self.interface_index = choice.index();
                self.profile_index = choice
                    .profiles()
                    .iter()
                    .position(|p| p.id == connected_profile)
                    .unwrap_or(0);
                self.devices = self.rebuild_device_list();
                if self.devices.is_empty() {
                    self.devices = vec![DeviceInfo {
                        target: DeviceTarget::Real {
                            backend,
                            index: 0,
                            id: String::new(),
                        },
                        id: String::new(),
                        model: view.model.clone(),
                        firmware: view.firmware.clone(),
                        simulated: false,
                        detail: view.detail.clone(),
                        channels: view.channels.clone(),
                        speeds: view.speeds.clone(),
                        default_speed: view.default_speed,
                    }];
                }
                self.selected_device = 0;
            }
        }
        if let Some(dev) = self.devices.get_mut(self.selected_device) {
            dev.model = view.model.clone();
            dev.firmware = view.firmware.clone();
            dev.detail = view.detail.clone();
            dev.simulated = sim;
            dev.channels = view.channels.clone();
            dev.speeds = view.speeds.clone();
            dev.default_speed = view.default_speed;
        }
        self.device_rev = self.device_rev.wrapping_add(1);

        // Re-apply pre-connect channel/speed selections.
        let actual_index = channel_selector_index(view.channel_setting);
        if channel_supported && self.channel_index != actual_index {
            let setting = match self.channel_index {
                0 => SpiChannelSetting::Auto,
                1 => SpiChannelSetting::Fixed(0),
                _ => SpiChannelSetting::Fixed(1),
            };
            self.send(Command::SetSpiChannel { setting });
        }
        if xtw
            && !auto_train
            && speed_dirty
            && let Some(speed) = self.base_speeds().get(self.speed_index).copied()
        {
            self.send(Command::SetSpiSpeed {
                speed: speed.to_engine(),
            });
        }

        // Sync the RAM-only boost flags after every connection.
        let pending_channel_one = channel_supported
            && if self.channel_index != actual_index {
                self.channel_index == 2
            } else {
                active_channel == 1
            };
        let channel_boost_ok = !channel_supported || !pending_channel_one;
        let read_supported =
            xtw && view.is_xtw5() && view.capabilities.read_boost && channel_boost_ok;
        let write_supported =
            xtw && view.is_xtw5() && view.capabilities.write_boost && channel_boost_ok;
        if !read_supported {
            self.read_boost_enabled = false;
            self.read_boost_applied = false;
        } else {
            let enabled = self.read_boost_enabled;
            self.send(Command::SetReadBoost { enabled });
            self.read_boost_applied = false;
        }
        if !write_supported {
            self.write_boost_enabled = false;
            self.write_boost_applied = false;
        } else {
            let enabled = self.write_boost_enabled;
            self.send(Command::SetWriteBoost { enabled });
            self.write_boost_applied = false;
        }
        self.vcc_applied_index = 0;
        if xtw && view.vcc_override_supported() && self.vcc_index != 0 {
            self.send(Command::SetSpiVcc {
                vcc: self.vcc_setting(),
            });
        }

        if let Some(chip) = chip {
            let idx = self.upsert_chip(&chip);
            if self.selected_chip != Some(idx) {
                self.selected_chip = Some(idx);
                self.set_range_for_chip(chip.size_bytes);
                self.init_security_registers();
            }
            self.chip_source = Some(ChipSource::Manual);
        }
        if self.pending_demo {
            self.pending_demo = false;
            if let Some(path) = self.demo_file.clone() {
                self.send(Command::DetectChip);
                self.send(Command::LoadFile { path, offset: 0 });
                let size = self
                    .selected_chip_info()
                    .map(|chip| chip.size_bytes)
                    .unwrap_or(DEMO_READ_RANGE);
                let len = DEMO_READ_RANGE.min(size).max(1);
                self.pending_demo_note = true;
                self.send(Command::Read {
                    range: ByteRange::new(0, len),
                });
            }
        }
        let chip_size = self.selected_chip_info().map(|chip| chip.size_bytes);
        self.op.reset_overall(chip_size);
        if !was_firmware_updating {
            self.maybe_start_auto_train();
        }
    }

    fn set_range_for_chip(&mut self, size: u64) {
        self.set_range_values(0, size);
        self.range_rev = self.range_rev.wrapping_add(1);
    }

    fn handle_disconnected(&mut self, reason: DisconnectReason) {
        if self.probe_active {
            // Legacy AutoConnect closes any previous session silently and
            // never emits a Disconnected transition into the UI. Keep the
            // busy state and visible chip/buffers intact while walking the
            // remaining backends.
            self.session = None;
            self.read_only = None;
            match reason {
                DisconnectReason::Requested | DisconnectReason::ConnectionFailed => {
                    self.probe_current = None;
                    self.probe_waiting_list = None;
                    self.probe_step();
                }
                _ => {
                    if self.probe_waiting_list.is_none() && self.probe_current.is_none() {
                        self.probe_step();
                    }
                }
            }
            return;
        }
        let target = self.device().target.clone();
        let was_connecting = self.connecting;
        self.connected = false;
        self.connecting = false;
        self.session = None;
        self.read_only = None;
        self.dismissed_notice = None;
        self.auto_flow = None;
        self.pending_prepare = false;
        self.pending_prepare_kind = None;
        self.pending_demo = false;
        self.pending_demo_note = false;
        self.op = OperationState::idle();
        self.footer_text = FooterText::Default;
        // Legacy keeps the selected chip, detection summary and both buffers;
        // only cached security-register contents and live session state clear.
        for reg in &mut self.security_regs {
            reg.data = None;
            reg.modified = false;
            reg.loading = false;
            reg.elapsed_ms = 0;
        }
        self.sync_security_hex();
        self.read_boost_applied = false;
        self.write_boost_applied = false;
        self.vcc_applied_index = 0;
        if !matches!(reason, DisconnectReason::ConnectionFailed) {
            self.connection_error = None;
            self.diagnostic = None;
        }
        if matches!(self.overlay, Overlay::ReadBoostRisk(_)) {
            self.overlay = Overlay::None;
        }
        if let Some(dev) = self.devices.get_mut(self.selected_device) {
            match target {
                DeviceTarget::Real { .. } => {
                    dev.firmware.clear();
                }
                DeviceTarget::Mock(profile) => {
                    *dev = mock_device_info(profile);
                }
            }
        }
        if was_connecting && matches!(reason, DisconnectReason::ConnectionFailed) {
            // Keep the failure notice/diagnostic set by the preceding error.
        }
        self.device_rev = self.device_rev.wrapping_add(1);
    }

    fn handle_devices_listed(
        &mut self,
        backend: DriverBackend,
        devices: Vec<omniprog_engine::DeviceInfo>,
    ) {
        let infos: Vec<DeviceInfo> = devices
            .into_iter()
            .map(|entry| {
                let channels = if backend == DriverBackend::Xtw5 {
                    vec![ChannelOption::Auto, ChannelOption::Ch0, ChannelOption::Ch1]
                } else {
                    vec![ChannelOption::Spi1]
                };
                let speeds = speed_options_for_backend(backend);
                DeviceInfo {
                    target: DeviceTarget::Real {
                        backend,
                        index: entry.index,
                        id: entry.id.clone(),
                    },
                    id: entry.id,
                    model: entry.name,
                    firmware: String::new(),
                    simulated: false,
                    detail: entry.detail,
                    channels,
                    speeds,
                    default_speed: 0,
                }
            })
            .collect();
        let slot = TransportChoice::from_backend(backend).index();
        self.real_devices[slot] = infos;
        self.listed[slot] = true;
        self.list_failed[slot] = false;
        self.list_failed_reason[slot] = None;
        if self.probe_active {
            if self.probe_waiting_list == Some(slot) {
                self.probe_waiting_list = None;
                let target = self.real_devices[slot]
                    .iter()
                    .find(|device| matches!(device.target, DeviceTarget::Real { .. }))
                    .map(|device| device.target.clone());
                if let Some(target) = target {
                    self.probe_current = Some(target);
                    self.connection_error = None;
                    self.diagnostic = None;
                    let profile_id = if self.probe_profile_id.is_empty() {
                        default_profile_for_backend(backend).to_string()
                    } else {
                        self.probe_profile_id.clone()
                    };
                    if self.send(Command::ConnectReal {
                        backend,
                        profile_id,
                        device: None,
                    }) {
                        return;
                    }
                    self.probe_current = None;
                    self.push_log(
                        Severity::Info,
                        LogMsg::AutoProbeSkip {
                            backend: TransportChoice::from_backend(backend).label_key(),
                            reason: Key::ProbeReasonSkipped,
                        },
                    );
                } else {
                    self.push_log(
                        Severity::Info,
                        LogMsg::AutoProbeNoDevice {
                            backend: TransportChoice::from_backend(backend).label_key(),
                        },
                    );
                }
                self.probe_step();
            }
            return;
        }
        {
            let current_interface = TransportChoice::from_index(self.interface_index);
            if current_interface.backend() == Some(backend) {
                let selected_target = self
                    .devices
                    .get(self.selected_device)
                    .map(|d| d.target.clone());
                self.devices = self.rebuild_device_list();
                let _ = selected_target;
                self.selected_device = 0;
                if self.interface_index != TransportChoice::Mock.index() {
                    self.device_auto_select = true;
                }
                self.sync_mock_selection();
            }
            self.device_rev = self.device_rev.wrapping_add(1);
            self.maybe_start_pending_connect();
        }
    }

    fn handle_detection(&mut self, summary: DetectionSummary) {
        let family = ChipFamily::from_core(summary.family);
        let id_bytes = summary.id.clone().unwrap_or_default();
        let id_text = id_bytes
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut candidate_indices = Vec::new();
        for row in &summary.candidates {
            candidate_indices.push(self.upsert_chip(row));
        }
        let simulated = self.session.as_ref().is_some_and(|s| s.simulated);
        match summary.outcome {
            DetectionOutcome::UniqueMatch => {
                if let Some(idx) = candidate_indices.first().copied() {
                    self.detected_chip = Some(idx);
                }
            }
            _ => {
                self.detected_chip = None;
            }
        }
        let outcome = detection_kind(summary.outcome);
        self.detection = Some(DetectionView {
            outcome,
            family,
            family_label: summary.family.label().to_string(),
            id: id_bytes,
            candidate_indices,
            notes: summary.notes.clone(),
            simulated,
        });
        let level = if outcome == DetectionOutcomeKind::Unique {
            Severity::Ok
        } else {
            Severity::Warn
        };
        self.push_result(
            level,
            ResultMsg::Detection {
                outcome,
                family,
                id: id_text,
                candidates: summary
                    .candidates
                    .iter()
                    .map(|row| row.display_name())
                    .collect(),
                simulated,
            },
        );
    }

    fn handle_chip_selected(&mut self, row: &ChipRow, source: ChipSelectionSource) {
        let same_chip = self
            .selected_chip
            .and_then(|index| self.chips.get(index))
            .is_some_and(|chip| chip.engine_id == row.id);
        let idx = self.upsert_chip(row);
        self.selected_chip = Some(idx);
        self.dismissed_notice = None;
        match source {
            ChipSelectionSource::Manual => {
                self.chip_source = Some(ChipSource::Manual);
            }
            ChipSelectionSource::Detected { .. } => {
                self.chip_source = Some(ChipSource::Detected);
                self.detected_chip = Some(idx);
            }
            ChipSelectionSource::None => {
                self.chip_source = Some(ChipSource::Database);
            }
        }
        if !same_chip {
            self.set_range_for_chip(row.size_bytes);
            for ws in [&mut self.hex, &mut self.spare_hex, &mut self.security_hex] {
                ws.selection = [None, None];
                ws.cursor = [None, None];
                ws.scroll_rows = [0, 0];
                ws.clear_all_pending();
                ws.end_drag();
                ws.active = HexSide::Write;
            }
            self.tab = RegionTab::Main;
            self.has_backup = false;
            self.jump_target = None;
            self.init_security_registers();
            let chip_size = self.selected_chip_info().map(|chip| chip.size_bytes);
            self.op.reset_overall(chip_size);
            if self.is_xtw5_interface()
                && self.connected
                && !self.op.busy()
                && self
                    .session
                    .as_ref()
                    .is_some_and(|s| s.vcc_override_supported())
                && self.vcc_index != 0
            {
                self.send(Command::SetSpiVcc {
                    vcc: self.vcc_setting(),
                });
            }
            self.maybe_start_auto_train();
        }
    }

    fn handle_speed_applied(&mut self, speed: SpiSpeed, ok: bool) {
        let option = SpeedOption::from_engine(speed);
        if ok {
            if let Some(session) = self.session.as_mut() {
                let base = session
                    .speeds
                    .iter()
                    .position(|s| *s == option)
                    .unwrap_or(0);
                session.default_speed = base;
                session.settings.spi_speed = speed;
                if !self.speed_auto_train {
                    self.speed_index = base;
                    self.speed_dirty = false;
                }
            }
        } else if let Some(session) = self.session.as_ref()
            && !self.speed_auto_train
        {
            let applied = SpeedOption::from_engine(session.settings.spi_speed);
            self.speed_index = session
                .speeds
                .iter()
                .position(|s| *s == applied)
                .unwrap_or(session.default_speed);
            self.speed_dirty = false;
        }
        self.device_rev = self.device_rev.wrapping_add(1);
    }

    fn handle_channel_applied(&mut self, binding: omniprog_engine::ChannelBinding, ok: bool) {
        let previous_setting = self
            .session
            .as_ref()
            .map(|s| s.channel_setting)
            .unwrap_or(SpiChannelSetting::Auto);
        if ok {
            let active = binding.active.unwrap_or(binding.resolved);
            if let Some(session) = self.session.as_mut() {
                session.channel_capable = binding.capable;
                session.channel_setting = binding.setting;
                session.channel_binding = binding.clone();
                session.channels = if binding.capable {
                    vec![ChannelOption::Auto, ChannelOption::Ch0, ChannelOption::Ch1]
                } else {
                    vec![ChannelOption::Spi1]
                };
                if !binding.boost_capable {
                    session.settings.read_boost = false;
                    session.settings.write_boost = false;
                }
            }
            let index = if binding.capable {
                channel_selector_index(binding.setting)
            } else {
                0
            };
            self.channel_index = index;
            self.ensure_ui_channel(active);
            if let Some(dev) = self.devices.get_mut(self.selected_device)
                && let Some(session) = self.session.as_ref()
            {
                dev.channels = session.channels.clone();
            }
            let read_ok = self
                .session
                .as_ref()
                .is_some_and(|s| s.read_boost_supported(self.channel_index));
            let write_ok = self
                .session
                .as_ref()
                .is_some_and(|s| s.write_boost_supported(self.channel_index));
            if !read_ok {
                self.read_boost_enabled = false;
                self.read_boost_applied = false;
            }
            if !write_ok {
                self.write_boost_enabled = false;
                self.write_boost_applied = false;
            }
            if !binding.boost_capable && matches!(self.overlay, Overlay::ReadBoostRisk(_)) {
                self.overlay = Overlay::None;
            }
        } else if let Some(session) = self.session.as_ref() {
            self.channel_index = if session.channel_capable {
                channel_selector_index(previous_setting)
            } else {
                0
            }
            .min(session.channels.len().saturating_sub(1));
        }
        self.device_rev = self.device_rev.wrapping_add(1);
    }

    fn handle_vcc_applied(&mut self, vcc: Option<SpiVcc>, ok: bool) {
        let index = Self::vcc_index_of(vcc);
        if ok {
            self.vcc_applied_index = index;
            if let Some(session) = self.session.as_mut() {
                session.settings.vcc_override = vcc;
            }
        } else {
            if self.vcc_index == index {
                self.vcc_index = self.vcc_applied_index;
            }
        }
        self.device_rev = self.device_rev.wrapping_add(1);
    }

    fn handle_write_boost_applied(&mut self, enabled: bool, ok: bool) {
        if ok {
            self.write_boost_applied = enabled;
            self.write_boost_enabled = enabled;
            if let Some(session) = self.session.as_mut() {
                session.settings.write_boost = enabled;
            }
        } else if self.write_boost_enabled == enabled {
            self.write_boost_enabled = self.write_boost_applied;
        }
        self.device_rev = self.device_rev.wrapping_add(1);
    }

    fn handle_read_boost_applied(&mut self, enabled: bool, ok: bool) {
        if ok {
            self.read_boost_applied = enabled;
            self.read_boost_enabled = enabled;
            if let Some(session) = self.session.as_mut() {
                session.settings.read_boost = enabled;
            }
        } else if self.read_boost_enabled == enabled {
            self.read_boost_enabled = self.read_boost_applied;
        }
        self.device_rev = self.device_rev.wrapping_add(1);
    }

    fn handle_training_finished(
        &mut self,
        speed: SpiSpeed,
        read_boost: bool,
        reference_offset: u64,
        reference_len: u64,
        reference_crc32: u32,
        attempts: Vec<omniprog_engine::SpiTrainingAttemptSummary>,
    ) {
        let option = SpeedOption::from_engine(speed);
        let base = if self.is_xtw5_interface() {
            self.base_speeds()
                .iter()
                .position(|s| *s == option)
                .unwrap_or(0)
        } else {
            self.device()
                .speeds
                .iter()
                .position(|s| *s == option)
                .unwrap_or(0)
        };
        if let Some(session) = self.session.as_mut() {
            session.default_speed = base;
            session.settings.spi_speed = speed;
        }
        self.speed_index = base;
        self.speed_dirty = false;
        let read_boost = read_boost && self.xtw_channel_allows_boost();
        self.read_boost_enabled = read_boost;
        self.read_boost_applied = read_boost;
        if let Some(session) = self.session.as_mut() {
            session.settings.read_boost = read_boost;
        }
        let boost_blocked_channel = self.session.as_ref().and_then(|session| {
            let active = session
                .channel_binding
                .active
                .unwrap_or(session.channel_binding.resolved);
            (session.channel_binding.capable && !session.channel_binding.boost_capable)
                .then_some(active)
        });
        let attempt_views: Vec<TrainingAttemptView> = attempts
            .into_iter()
            .map(|attempt| TrainingAttemptView {
                speed: SpeedOption::from_engine(attempt.speed),
                read_boost: attempt.read_boost,
                passed: attempt.passed,
                matched_reads: attempt.matched_reads,
                total_reads: attempt.total_reads,
                error: attempt.technical_error,
            })
            .collect();
        self.push_result(
            Severity::Ok,
            ResultMsg::TrainingResult {
                ok: true,
                reference_offset,
                reference_len,
                reference_crc32,
                best_speed: Some(option),
                best_read_boost: read_boost,
                attempts: attempt_views,
                boost_blocked_channel,
                error: None,
            },
        );
        if self.op.kind == Some(OpKind::Train) {
            self.op = OperationState::idle();
        }
        self.device_rev = self.device_rev.wrapping_add(1);
    }

    fn handle_plan_preview(&mut self, preview: PlanPreviewEvent) {
        let Some(mut intent) = self.pending_preview.take() else {
            return;
        };
        intent.view.plan = preview.plan;
        intent.view.diff = preview.buffer_diff;
        intent.view.preserve_outside = preview.preserve_outside;
        intent.view.verify = preview.verify;
        intent.view.differential = preview.differential;
        intent.view.skip_blank = preview.skip_blank;
        if intent.open_confirm {
            self.overlay_scroll = 0;
            self.confirm_details = false;
            self.overlay = Overlay::Confirm(intent.view);
        } else {
            let line_count = intent.view.lines(self.lang).len();
            for index in 0..line_count {
                self.push_log(
                    Severity::Info,
                    LogMsg::PlanLine {
                        view: Box::new(intent.view.clone()),
                        index,
                    },
                );
            }
            self.push_result(Severity::Info, ResultMsg::PlanPreview { view: intent.view });
        }
    }

    fn handle_firmware_updated(
        &mut self,
        ok: bool,
        firmware: Option<String>,
        path: PathBuf,
        error: Option<EngineError>,
        elapsed_ms: u64,
        reconnected: bool,
    ) {
        if self.op.kind == Some(OpKind::Firmware) {
            self.op = OperationState::idle();
        }
        if ok {
            if reconnected {
                self.push_log(
                    Severity::Info,
                    LogMsg::Ui {
                        key: Key::UiFirmwareReconnected,
                    },
                );
            }
            if self.is_xtw5_interface() {
                if self.speed_auto_train {
                    self.speed_dirty = false;
                    self.speed_index = self
                        .speed_index
                        .min(self.base_speeds().len().saturating_sub(1));
                    self.maybe_start_auto_train();
                } else {
                    self.speed_dirty = true;
                    if self.connected {
                        let speed = self
                            .base_speeds()
                            .get(self.speed_index)
                            .copied()
                            .unwrap_or(SpeedOption::Mhz18);
                        self.send(Command::SetSpiSpeed {
                            speed: speed.to_engine(),
                        });
                    }
                }
            }
        }
        if ok {
            self.error_notice = None;
        } else if let Some(err) = error.as_ref() {
            self.error_notice = Some(ErrorNotice::Engine(err.clone()));
            self.dismissed_notice = None;
        }
        let error = error.map(Box::new);
        let (reconnect_error, failure_error) = if ok {
            ((!reconnected).then_some(error).flatten(), None)
        } else {
            (None, error)
        };
        let footer_detail = failure_error
            .as_deref()
            .map(|err| FailureDetail::Engine(Box::new(err.clone())));
        self.push_result(
            if ok { Severity::Ok } else { Severity::Error },
            ResultMsg::FirmwareResult {
                ok,
                firmware,
                path: path.display().to_string(),
                elapsed_ms,
                reconnect_error,
                error: failure_error,
            },
        );
        if !ok {
            self.footer_text = FooterText::Failure {
                title: FooterFailure::Firmware,
                detail: footer_detail,
            };
        }
        // Legacy refreshed only the XTW-5 device list after every firmware attempt.
        self.send(Command::ListDevices {
            backend: DriverBackend::Xtw5,
        });
    }

    fn handle_security_event(&mut self, action: SecurityActionKind, data: SecurityRegisterView) {
        let number = data.number;
        let address = data.address;
        let size = data.data.len() as u64;
        let elapsed_ms = data.elapsed_ms;
        self.apply_security_event(data);
        self.error_notice = None;
        self.footer_text = FooterText::SecurityDone { action, number };
        self.push_result(
            Severity::Ok,
            ResultMsg::Security {
                action,
                number,
                address,
                size,
                elapsed_ms,
            },
        );
    }

    fn maybe_start_auto_train(&mut self) {
        if !self.speed_auto_train {
            return;
        }
        if self.op.busy()
            || self.connecting
            || self.op.kind == Some(OpKind::Firmware)
            || !self.is_xtw5_interface()
            || !self.connected
        {
            return;
        }
        let Some(chip) = self.selected_chip_info() else {
            return;
        };
        if chip.family != ChipFamily::SpiNor {
            self.speed_auto_train = false;
            self.push_log(
                Severity::Info,
                LogMsg::Ui {
                    key: Key::UiAutoTrainExitedNor,
                },
            );
            return;
        }
        let mut op = OperationState::idle();
        op.kind = Some(OpKind::Train);
        op.phases = 1;
        self.op = op;
        self.footer_text = FooterText::Busy(FooterBusy::Train);
        self.send(Command::TrainSpi);
    }

    // -- operation events --------------------------------------------------

    fn handle_prepared(&mut self, prepared: PreparedOperation) {
        if !self.pending_prepare {
            return;
        }
        self.pending_prepare = false;
        self.pending_prepare_kind = None;
        self.pending_confirm = None;
        if let Some(flow) = self.auto_flow.as_mut() {
            flow.waiting_prepare = false;
        }
        if self.op.stopping {
            let kind = self.op.kind;
            self.auto_flow = None;
            self.pending_copy = None;
            self.op = OperationState::idle();
            if let Some(kind) = kind {
                self.push_log(
                    Severity::Warn,
                    LogMsg::Stopped {
                        op: kind,
                        uncertain: false,
                    },
                );
                self.push_result(
                    Severity::Warn,
                    ResultMsg::Stopped {
                        op: kind,
                        uncertain: false,
                    },
                );
            }
            return;
        }
        self.send(Command::Execute {
            token: prepared.token,
        });
    }

    fn handle_operation_started(&mut self, operation: OperationId) {
        if self.auto_flow.is_some() {
            return;
        }
        if self.op.kind.is_none()
            && let Some(kind) = op_kind_for_operation(operation)
        {
            let mut op = OperationState::idle();
            op.kind = Some(kind);
            op.range = self.effective_range().unwrap_or((0, 0));
            if kind == OpKind::Firmware {
                op.phases = 3;
                op.phase_total = 3;
                op.phase_current = 1;
            }
            self.op = op;
            if matches!(self.footer_text, FooterText::Default) {
                self.footer_text = FooterText::Busy(match kind {
                    OpKind::Read => FooterBusy::Read,
                    OpKind::Blank => FooterBusy::Blank,
                    OpKind::Verify => FooterBusy::Verify,
                    OpKind::Program => FooterBusy::Write {
                        differential: self.options.differential_write,
                        skip_blank: self.options.skip_blank,
                    },
                    OpKind::Erase => FooterBusy::Erase,
                    OpKind::PatternCheck => FooterBusy::Pattern,
                    OpKind::ChipId => FooterBusy::AutoStep(Key::AutoIdCheck),
                    OpKind::SecurityRead => FooterBusy::Security {
                        action: SecurityActionKind::Read,
                        number: 0,
                    },
                    OpKind::SecurityWrite => FooterBusy::Security {
                        action: SecurityActionKind::Write,
                        number: 0,
                    },
                    OpKind::SecurityErase => FooterBusy::Security {
                        action: SecurityActionKind::Erase,
                        number: 0,
                    },
                    OpKind::Copy => FooterBusy::Copy,
                    OpKind::Firmware => FooterBusy::Firmware,
                    OpKind::Train => FooterBusy::Train,
                    OpKind::Benchmark => FooterBusy::Benchmark,
                    OpKind::Sfdp => FooterBusy::Sfdp,
                    OpKind::BadBlock => FooterBusy::BadBlocks,
                    OpKind::Auto => FooterBusy::AutoStep(Key::AutoIdCheck),
                });
            }
        } else if operation == OperationId::FirmwareUpdate && self.op.kind == Some(OpKind::Firmware)
        {
            self.op.phases = 3;
            self.op.phase_total = 3;
            self.op.phase_current = 1;
        }
    }

    fn handle_progress(&mut self, progress: OperationProgress) {
        self.footer_text = FooterText::Progress {
            phase: progress.phase,
            message: progress.message.clone(),
            firmware: self.op.kind == Some(OpKind::Firmware)
                || progress.operation == OperationId::FirmwareUpdate,
            done: progress.done,
            total: progress.total,
        };
        if self.op.busy() {
            self.op.offset = progress.offset;
            self.op.segment = progress.segment;
            if progress.chip_size > 0 {
                self.op.chip_size = Some(progress.chip_size);
            }
        }
        if self.op.kind == Some(OpKind::Firmware) {
            let (phase_current, overall) = match progress.phase {
                omniprog_core::control::Phase::Programming => (1u32, 0.0f32),
                omniprog_core::control::Phase::Verifying => (2u32, 1.0f32 / 3.0),
                omniprog_core::control::Phase::Polling => (3u32, 2.0f32 / 3.0),
                _ => (self.op.phase_current.max(1), 0.0),
            };
            let sub = if progress.total > 0 {
                (progress.done.min(progress.total) as f32 / progress.total as f32).clamp(0.0, 1.0)
            } else if phase_current >= 3 {
                1.0
            } else {
                0.0
            };
            let total_fraction = (overall + sub / 3.0).clamp(0.0, 1.0);
            self.op.set_progress(
                progress.done,
                progress.total,
                progress.elapsed_ms,
                progress.eta_ms,
                progress.rate_bytes_per_sec,
                phase_current,
                3,
                total_fraction,
            );
            return;
        }
        let sub = if progress.total > 0 {
            (progress.done.min(progress.total) as f32 / progress.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if self.auto_flow.is_some() {
            let Some(flow) = self.auto_flow.as_ref() else {
                return;
            };
            let stage_matches = matches!(
                (flow.stage, progress.operation),
                (AutoStage::IdCheck, OperationId::VerifyChipId)
                    | (AutoStage::Blank, OperationId::BlankCheck)
                    | (AutoStage::Erase, OperationId::Erase)
                    | (AutoStage::Write, OperationId::Write)
                    | (AutoStage::Verify, OperationId::Verify)
            );
            if !stage_matches {
                return;
            }
            if self.op.kind == Some(OpKind::Auto) {
                // Legacy auto stages each start from a clean progress state
                // ("自动：{step}…", 0%, elapsed/ETA/rate cleared).
                self.op.set_progress(
                    progress.done,
                    progress.total,
                    progress.elapsed_ms,
                    progress.eta_ms,
                    progress.rate_bytes_per_sec,
                    1,
                    1,
                    sub,
                );
            }
            return;
        }
        if self.op.kind.is_none()
            && let Some(kind) = op_kind_for_operation(progress.operation)
        {
            let mut op = OperationState::idle();
            op.kind = Some(kind);
            op.range = self.effective_range().unwrap_or((0, 0));
            self.op = op;
        }
        if !self.op.busy() {
            return;
        }
        self.op.set_progress(
            progress.done,
            progress.total,
            progress.elapsed_ms,
            progress.eta_ms,
            progress.rate_bytes_per_sec,
            1,
            1,
            sub,
        );
    }

    fn push_operation_report(
        &mut self,
        summary: &Option<OperationSummary>,
        error: Option<&EngineError>,
        ok: bool,
    ) {
        if let Some(summary) = summary {
            self.push_result(
                if ok { Severity::Ok } else { Severity::Error },
                ResultMsg::OperationReport {
                    summary: Box::new(summary.clone()),
                    error: error.cloned().map(Box::new),
                },
            );
        }
    }

    fn handle_operation_finished(&mut self, res: OperationResult) {
        let op_id = res.operation;
        let sim = res.simulator;
        let elapsed = res.elapsed_ms;
        let summary = res.summary.clone();
        let err_id = res.error.as_ref().map(|e| e.message_id);
        let err_offset = res.error.as_ref().and_then(|e| p_u64(&e.params, "offset"));
        let err_detail = res.error.as_ref().and_then(|e| {
            e.detail
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|detail| crate::messages::localize_error_detail(self.lang, detail))
        });
        let err_family = res
            .error
            .as_ref()
            .and_then(|e| p_text(&e.params, "family").map(str::to_string))
            .unwrap_or_default();
        if res.has_backup {
            self.has_backup = true;
        }
        if res.ok {
            self.error_notice = None;
        } else if let Some(error) = res.error.as_ref() {
            self.error_notice = Some(ErrorNotice::Engine(error.clone()));
            self.dismissed_notice = None;
        }
        self.op.segment = None;

        if let Some(stage) = self.auto_flow.as_ref().map(|flow| flow.stage) {
            let stage_matches = matches!(
                (stage, op_id),
                (AutoStage::IdCheck, OperationId::VerifyChipId)
                    | (AutoStage::Blank, OperationId::BlankCheck)
                    | (AutoStage::Erase, OperationId::Erase)
                    | (AutoStage::Write, OperationId::Write)
                    | (AutoStage::Verify, OperationId::Verify)
            );
            if stage_matches {
                if res.ok {
                    self.push_operation_report(&summary, res.error.as_ref(), true);
                    let next = self
                        .auto_flow
                        .as_ref()
                        .and_then(|flow| next_auto_stage(&flow.steps, Some(stage)));
                    match next {
                        Some(next) => {
                            if let Some(flow) = self.auto_flow.as_mut() {
                                flow.stage = next;
                            }
                            self.dispatch_auto_stage();
                            return;
                        }
                        None => {
                            let bytes = summary
                                .as_ref()
                                .map(|s| match op_id {
                                    OperationId::Verify => s.bytes_read,
                                    OperationId::Write => s.bytes_written,
                                    OperationId::Erase => s.bytes_erased,
                                    _ => s.bytes_read,
                                })
                                .filter(|b| *b > 0)
                                .or_else(|| self.auto_flow.as_ref().map(|flow| flow.range.len))
                                .unwrap_or(0);
                            let msg = match stage {
                                AutoStage::IdCheck => self
                                    .results
                                    .iter()
                                    .rev()
                                    .find_map(|entry| match &entry.msg {
                                        msg @ ResultMsg::ChipIdResult { .. } => Some(msg.clone()),
                                        _ => None,
                                    })
                                    .unwrap_or(ResultMsg::ChipIdResult {
                                        family: String::new(),
                                        outcome: ChipIdOutcome::Passed {
                                            expected: String::new(),
                                            actual: String::new(),
                                        },
                                    }),
                                AutoStage::Blank => ResultMsg::BlankClean,
                                AutoStage::Erase => ResultMsg::EraseDone {
                                    bytes: summary.as_ref().map(|s| s.bytes_erased).unwrap_or(0),
                                    simulated: sim,
                                },
                                AutoStage::Write => ResultMsg::WriteDone {
                                    bytes_written: summary
                                        .as_ref()
                                        .map(|s| s.bytes_written)
                                        .unwrap_or(0),
                                    bytes_erased: summary
                                        .as_ref()
                                        .map(|s| s.bytes_erased)
                                        .unwrap_or(0),
                                    skipped_blank_bytes: summary
                                        .as_ref()
                                        .map(|s| s.skipped_blank_bytes)
                                        .unwrap_or(0),
                                    differential: summary
                                        .as_ref()
                                        .and_then(|s| s.differential_mode)
                                        .is_some()
                                        || self.options.differential_write,
                                    verified: summary.as_ref().map(|s| s.verified).unwrap_or(false),
                                    elapsed_ms: elapsed,
                                    simulated: sim,
                                },
                                AutoStage::Verify => ResultMsg::VerifyPass {
                                    bytes: summary.as_ref().map(|s| s.bytes_read).unwrap_or(0),
                                    simulated: sim,
                                },
                            };
                            self.footer_text = FooterText::Result(Box::new(msg));
                            self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                            self.pending_prepare = false;
                            self.pending_prepare_kind = None;
                            self.finish_auto_flow(bytes, sim);
                            return;
                        }
                    }
                } else {
                    self.auto_flow = None;
                    self.pending_prepare = false;
                    self.pending_prepare_kind = None;
                    self.push_log(
                        Severity::Warn,
                        LogMsg::Ui {
                            key: Key::UiAutoAborted,
                        },
                    );
                    // Legacy auto failures surface only the step's failure
                    // output plus the auto-aborted log; never the generic
                    // stopped log/result path.
                    self.op.stopping = false;
                    self.op = OperationState::idle();
                    // Fall through so Verify/Blank failures still surface
                    // their structured results and the operation failure is
                    // reported like any other step.
                }
            }
        }

        if self.op.stopping && !res.ok {
            let op_kind = self
                .op
                .kind
                .or_else(|| op_kind_for_operation(op_id))
                .unwrap_or(OpKind::Read);
            let uncertain = self.uncertain || (op_kind.is_write() && op_kind != OpKind::Auto);
            self.auto_flow = None;
            self.pending_prepare = false;
            self.pending_prepare_kind = None;
            self.pending_copy = None;
            self.op.finish(false, elapsed, res.rate_bytes_per_sec);
            self.footer_text = FooterText::Failure {
                title: footer_failure_for_operation(op_id),
                detail: res
                    .error
                    .as_ref()
                    .map(|error| FailureDetail::Engine(Box::new(error.clone()))),
            };
            if let Some(id) = err_id {
                self.suppress_next_error = Some(id);
                self.suppress_error_downgrade = true;
            }
            let level = if uncertain {
                Severity::Error
            } else {
                Severity::Warn
            };
            self.push_log(
                level,
                LogMsg::Stopped {
                    op: op_kind,
                    uncertain,
                },
            );
            self.push_result(
                level,
                ResultMsg::Stopped {
                    op: op_kind,
                    uncertain,
                },
            );
            self.push_operation_report(&summary, res.error.as_ref(), false);
            return;
        }

        if res.ok {
            match op_id {
                OperationId::Read => {
                    let bytes = summary.as_ref().map(|s| s.bytes_read).unwrap_or(0);
                    let time = self.next_time();
                    if let Some(buf) = self.hex.buffers.get_mut(HexSide::Read.index()) {
                        buf.read_time = Some(time);
                        buf.simulated = sim;
                    }
                    self.jump_target = None;
                    self.push_result(
                        Severity::Ok,
                        ResultMsg::ReadDone {
                            bytes,
                            ms: elapsed,
                            simulated: sim,
                        },
                    );
                    if self.pending_demo_note {
                        self.pending_demo_note = false;
                        self.push_result(
                            Severity::Info,
                            ResultMsg::DemoNote {
                                bytes: DEMO_LEN as u64,
                            },
                        );
                    }
                    if self.op.kind == Some(OpKind::Read) {
                        self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                    }
                }
                OperationId::BlankCheck => {
                    self.push_result(Severity::Ok, ResultMsg::BlankClean);
                    if self.op.kind == Some(OpKind::Blank) {
                        self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                    }
                }
                OperationId::Verify => {
                    let bytes = summary.as_ref().map(|s| s.bytes_read).unwrap_or(0);
                    self.jump_target = None;
                    self.push_result(
                        Severity::Ok,
                        ResultMsg::VerifyPass {
                            bytes,
                            simulated: sim,
                        },
                    );
                    if self.op.kind == Some(OpKind::Verify) {
                        self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                    }
                }
                OperationId::Write => {
                    let s = summary.as_ref();
                    let bytes_written = s.map(|x| x.bytes_written).unwrap_or(0);
                    let bytes_erased = s.map(|x| x.bytes_erased).unwrap_or(0);
                    let skipped_blank_bytes = s.map(|x| x.skipped_blank_bytes).unwrap_or(0);
                    let differential = s.and_then(|x| x.differential_mode).is_some()
                        || self.options.differential_write;
                    let verified = s.map(|x| x.verified).unwrap_or(false);
                    self.push_result(
                        Severity::Ok,
                        ResultMsg::WriteDone {
                            bytes_written,
                            bytes_erased,
                            skipped_blank_bytes,
                            differential,
                            verified,
                            elapsed_ms: elapsed,
                            simulated: sim,
                        },
                    );
                    self.jump_target = None;
                    if self.op.kind == Some(OpKind::Program) {
                        self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                    }
                }
                OperationId::Erase => {
                    let bytes = summary.as_ref().map(|x| x.bytes_erased).unwrap_or(0);
                    self.push_result(
                        Severity::Ok,
                        ResultMsg::EraseDone {
                            bytes,
                            simulated: sim,
                        },
                    );
                    self.jump_target = None;
                    if self.op.kind == Some(OpKind::Erase) {
                        self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                    }
                }
                OperationId::PatternCheck => {
                    let (range, pattern) = self
                        .active_pattern
                        .take()
                        .unwrap_or((ByteRange::new(0, 0), MemoryPattern::Byte(0xFF)));
                    let range_text = format!("0x{:X} + 0x{:X}", range.offset, range.len);
                    self.push_result(
                        Severity::Ok,
                        ResultMsg::PatternDone {
                            range: range_text,
                            pattern: pattern.label().to_string(),
                            passed: true,
                            mismatches: 0,
                            first: None,
                            elapsed_ms: elapsed,
                            simulated: sim,
                        },
                    );
                    if self.op.kind == Some(OpKind::PatternCheck) {
                        self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                    }
                }
                OperationId::VerifyChipId if self.op.kind == Some(OpKind::ChipId) => {
                    self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                }
                OperationId::SecurityRegisterRead
                | OperationId::SecurityRegisterWrite
                | OperationId::SecurityRegisterErase => {
                    if matches!(
                        self.op.kind,
                        Some(OpKind::SecurityRead | OpKind::SecurityWrite | OpKind::SecurityErase)
                    ) {
                        self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                    }
                }
                OperationId::CopyToSecondChip => {
                    let info = self.pending_copy.take().unwrap_or(PendingCopyUi {
                        source_channel: 0,
                        destination_channel: 1,
                        source_chip: "?".into(),
                        destination_chip: "?".into(),
                    });
                    let s = summary.as_ref();
                    self.push_result(
                        Severity::Ok,
                        ResultMsg::CopyDone {
                            source_channel: info.source_channel,
                            destination_channel: info.destination_channel,
                            source_chip: info.source_chip,
                            destination_chip: info.destination_chip,
                            bytes_written: s.map(|x| x.bytes_written).unwrap_or(0),
                            verified: s.map(|x| x.verified).unwrap_or(false),
                            elapsed_ms: elapsed,
                            simulated: sim,
                        },
                    );
                    if self.op.kind == Some(OpKind::Copy) {
                        self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                    }
                }
                OperationId::Benchmark => {
                    let s = summary.as_ref();
                    let bytes = s.map(|x| x.bytes_read).unwrap_or(0);
                    let ms = s.map(|x| x.elapsed_ms).unwrap_or(elapsed).max(1);
                    let rate = bytes as f64 * 1000.0 / ms as f64;
                    let device = self
                        .selected_chip_info()
                        .map(|chip| chip.display_name())
                        .unwrap_or_else(|| "—".into());
                    let speed = self
                        .session
                        .as_ref()
                        .map(|sess| sess.settings.spi_speed.label().to_string())
                        .unwrap_or_else(|| "—".into());
                    self.push_result(
                        Severity::Ok,
                        ResultMsg::Benchmark {
                            device,
                            speed,
                            read_bytes_per_sec: rate,
                            elapsed_ms: elapsed,
                            simulated: sim,
                        },
                    );
                    if self.op.kind == Some(OpKind::Benchmark) {
                        self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                    }
                }
                OperationId::SpiTrain if self.op.kind == Some(OpKind::Train) => {
                    self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                }
                OperationId::FirmwareUpdate => {
                    if self.op.kind == Some(OpKind::Firmware) {
                        self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                    }
                    self.footer_text = FooterText::Result(Box::new(ResultMsg::FirmwareResult {
                        ok: true,
                        firmware: None,
                        path: String::new(),
                        elapsed_ms: elapsed,
                        reconnect_error: None,
                        error: None,
                    }));
                }
                OperationId::ScanBadBlocks => {
                    let blocks = std::mem::take(&mut self.pending_bad_blocks);
                    self.footer_text = FooterText::BadBlocks(blocks.clone());
                    self.op.finish(true, elapsed, res.rate_bytes_per_sec);
                    self.push_result(
                        Severity::Info,
                        ResultMsg::BadBlocks {
                            blocks,
                            elapsed_ms: elapsed,
                        },
                    );
                }
                _ => {}
            }
            self.push_operation_report(&summary, res.error.as_ref(), true);
            return;
        }

        // Failure paths that are not auto-flow or a user stop.
        match op_id {
            OperationId::Verify => {
                let count = summary
                    .as_ref()
                    .and_then(|s| s.verify_result)
                    .map(|v| v.write_buffer.mismatch_bytes())
                    .unwrap_or(0);
                let first = summary
                    .as_ref()
                    .and_then(|s| s.verify_result)
                    .and_then(|v| v.write_buffer.first_mismatch())
                    .map(|m| m.offset)
                    .or(err_offset)
                    .or_else(|| parse_hex_in_detail(err_detail.as_deref()))
                    .unwrap_or(0);
                self.jump_target = Some(first as usize);
                self.push_result(
                    Severity::Warn,
                    ResultMsg::VerifyFail {
                        count,
                        first,
                        simulated: sim,
                    },
                );
                if let Some(id) = err_id {
                    self.suppress_next_error = Some(id);
                    self.suppress_error_downgrade = true;
                }
            }
            OperationId::BlankCheck => {
                self.push_result(
                    Severity::Warn,
                    ResultMsg::BlankFailed {
                        first: err_offset.or_else(|| parse_hex_in_detail(err_detail.as_deref())),
                        simulated: sim,
                    },
                );
                if let Some(id) = err_id {
                    self.suppress_next_error = Some(id);
                    self.suppress_error_downgrade = true;
                }
            }
            OperationId::VerifyChipId => {
                let error = res
                    .error
                    .as_ref()
                    .and_then(|e| e.detail.clone())
                    .unwrap_or_default();
                self.push_result(
                    Severity::Error,
                    ResultMsg::ChipIdResult {
                        family: err_family.clone(),
                        outcome: ChipIdOutcome::Failed { error },
                    },
                );
                if let Some(id) = err_id {
                    self.suppress_next_error = Some(id);
                    self.suppress_error_downgrade = true;
                }
            }
            OperationId::PatternCheck => {
                let (range, pattern) = self
                    .active_pattern
                    .take()
                    .unwrap_or((ByteRange::new(0, 0), MemoryPattern::Byte(0xFF)));
                let range_text = format!("0x{:X} + 0x{:X}", range.offset, range.len);
                let first = err_offset.or_else(|| parse_hex_in_detail(err_detail.as_deref()));
                self.push_result(
                    Severity::Warn,
                    ResultMsg::PatternDone {
                        range: range_text,
                        pattern: pattern.label().to_string(),
                        passed: false,
                        mismatches: 0,
                        first,
                        elapsed_ms: elapsed,
                        simulated: sim,
                    },
                );
            }
            OperationId::ScanBadBlocks => {
                self.pending_bad_blocks.clear();
            }
            OperationId::SpiTrain => {
                self.push_result(
                    Severity::Error,
                    ResultMsg::TrainingResult {
                        ok: false,
                        reference_offset: 0,
                        reference_len: 0,
                        reference_crc32: 0,
                        best_speed: None,
                        best_read_boost: false,
                        attempts: Vec::new(),
                        boost_blocked_channel: None,
                        error: res.error.as_ref().and_then(|e| e.detail.clone()),
                    },
                );
                if let Some(id) = err_id {
                    self.suppress_next_error = Some(id);
                    self.suppress_error_downgrade = false;
                }
            }
            _ => {}
        }
        if self.suppress_next_error.is_none()
            && summary.is_some()
            && let Some(id) = err_id
        {
            self.suppress_next_error = Some(id);
            self.suppress_error_downgrade = false;
        }
        self.push_operation_report(&summary, res.error.as_ref(), false);
        self.auto_flow = None;
        self.pending_prepare = false;
        self.pending_prepare_kind = None;
        self.pending_confirm = None;
        self.pending_copy = None;
        self.op.finish(false, elapsed, res.rate_bytes_per_sec);
        self.footer_text = FooterText::Failure {
            title: footer_failure_for_operation(op_id),
            detail: res
                .error
                .as_ref()
                .map(|error| FailureDetail::Engine(Box::new(error.clone()))),
        };
    }

    pub(crate) fn dispatch_auto_stage(&mut self) {
        let Some(flow) = self.auto_flow.as_ref() else {
            return;
        };
        let stage = flow.stage;
        let range = flow.range;
        let skip_blank = flow.skip_blank;
        let differential = flow.differential;
        if let Some(flow) = self.auto_flow.as_mut() {
            flow.waiting_prepare = false;
        }
        // Match legacy `start_auto_step` -> `start_busy`: every stage resets
        // overall offset/progress, elapsed/ETA/rate and phase counters.
        let chip_size = self.selected_chip_info().map(|chip| chip.size_bytes);
        let mut op = OperationState {
            kind: Some(OpKind::Auto),
            range: (range.offset, range.len),
            phases: 1,
            ..OperationState::idle()
        };
        op.chip_size = chip_size;
        op.offset = Some(0);
        self.op = op;
        self.footer_text = FooterText::Busy(FooterBusy::AutoStep(auto_stage_key(stage)));
        match stage {
            AutoStage::IdCheck => {
                self.send(Command::VerifyChipId);
            }
            AutoStage::Blank => {
                self.send(Command::BlankCheck { range });
            }
            AutoStage::Erase => {
                if let Some(flow) = self.auto_flow.as_mut() {
                    flow.waiting_prepare = true;
                }
                self.pending_prepare = true;
                self.send(Command::Prepare {
                    request: MutationRequest::Erase(EraseRequest {
                        range,
                        verify: false,
                        preserve_outside: true,
                    }),
                });
            }
            AutoStage::Write => {
                if let Some(flow) = self.auto_flow.as_mut() {
                    flow.waiting_prepare = true;
                }
                self.pending_prepare = true;
                self.send(Command::Prepare {
                    request: MutationRequest::Write(WriteRequest {
                        range,
                        verify: false,
                        differential,
                        skip_blank,
                        fast_verify: false,
                    }),
                });
            }
            AutoStage::Verify => {
                let fast_verify = self.fast_verify_enabled();
                self.send(Command::Verify { range, fast_verify });
            }
        }
    }

    // -- device session commands ------------------------------------------

    pub(crate) fn start_connect(
        &mut self,
        choice: DeviceChoice,
        demo: bool,
        no_hardware_notice: bool,
    ) {
        self.start_connect_with_profile(choice, demo, no_hardware_notice, None);
    }

    fn start_connect_with_profile(
        &mut self,
        choice: DeviceChoice,
        demo: bool,
        no_hardware_notice: bool,
        profile_id_override: Option<String>,
    ) {
        self.probe_active = false;
        self.probe_slots.clear();
        self.probe_waiting_list = None;
        self.probe_fallback_mock = false;
        self.probe_current = None;
        self.probe_profile_id.clear();
        match choice.mock_profile() {
            Some(profile) => {
                if self.interface_index != TransportChoice::Mock.index() {
                    self.interface_index = TransportChoice::Mock.index();
                    self.devices = self.rebuild_device_list();
                    self.selected_device = 0;
                    self.profile_index = 0;
                    self.device_rev = self.device_rev.wrapping_add(1);
                }
                if profile_id_override.is_some() {
                    // Legacy TransportSelected resets the board combo even
                    // when the captured probe profile id is passed to Mock.
                    self.profile_index = 0;
                }
                self.select_mock_target(profile);
                self.connected = false;
                self.connecting = true;
                self.connection_error = None;
                self.diagnostic = None;
                let mut demo_ready = false;
                if demo {
                    match write_demo_file() {
                        Ok(path) => {
                            self.demo_file = Some(path);
                            demo_ready = true;
                        }
                        Err(err) => self.record_file_error(err),
                    }
                }
                self.pending_demo = demo_ready;
                if no_hardware_notice {
                    self.push_log(Severity::Info, LogMsg::NoHardwareSimulator);
                }
                let profile_id = match profile {
                    MockProfile::Generic => Some(
                        profile_id_override
                            .unwrap_or_else(|| self.profile_id_current().to_string()),
                    ),
                    _ => None,
                };
                if !self.send(Command::ConnectMockProfile {
                    profile,
                    profile_id,
                    seed_pattern: true,
                }) {
                    self.connecting = false;
                    self.pending_demo = false;
                }
                self.device_rev = self.device_rev.wrapping_add(1);
            }
            None => {
                let (backend, device) =
                    match self.devices.get(self.selected_device).map(|d| &d.target) {
                        Some(DeviceTarget::Real { backend, index, .. }) => {
                            let device = if self.device_auto_select {
                                None
                            } else {
                                Some(*index)
                            };
                            (*backend, device)
                        }
                        _ => {
                            let choice = TransportChoice::from_index(self.interface_index);
                            let Some(backend) = choice.backend() else {
                                self.push_log(Severity::Warn, LogMsg::NoPhysicalDevice);
                                return;
                            };
                            (backend, None)
                        }
                    };
                let profile_id =
                    if self.interface_index == TransportChoice::from_backend(backend).index() {
                        self.profile_id_current()
                    } else {
                        default_profile_for_backend(backend)
                    };
                self.connected = false;
                self.connecting = true;
                self.connection_error = None;
                self.diagnostic = None;
                self.pending_demo = false;
                if !self.send(Command::ConnectReal {
                    backend,
                    profile_id: profile_id.into(),
                    device,
                }) {
                    self.connecting = false;
                }
                self.device_rev = self.device_rev.wrapping_add(1);
            }
        }
    }

    pub fn connect(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if self.connected {
            return false;
        }
        // Legacy always sends Connect even when enumeration is empty or still
        // in flight; the backend open then reports the real error (or connects
        // by auto-selecting a device), instead of a local "no device" warning.
        let choice = match self.devices.get(self.selected_device).map(|d| &d.target) {
            Some(DeviceTarget::Mock(profile)) => DeviceChoice::Mock(*profile),
            Some(DeviceTarget::Real { backend, .. }) => real_device_choice(*backend),
            None => match TransportChoice::from_index(self.interface_index).backend() {
                Some(backend) => real_device_choice(backend),
                None => DeviceChoice::Mock(MockProfile::Generic),
            },
        };
        self.footer_text = FooterText::Busy(FooterBusy::Connect);
        self.start_connect(choice, false, false);
        true
    }

    pub fn disconnect(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if !self.connected {
            return false;
        }
        self.probe_active = false;
        self.probe_slots.clear();
        self.probe_waiting_list = None;
        self.probe_current = None;
        self.send(Command::Disconnect);
        true
    }

    /// Legacy green button: probe every real backend in order, connecting to
    /// the first device found, then fall back explicitly to the simulator
    /// (with demo data) when no programmer answers.
    pub fn auto_probe(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        let was_connected = self.connected;
        let choices: Vec<TransportChoice> = TransportChoice::available()
            .iter()
            .copied()
            .filter(|choice| choice.backend().is_some())
            .collect();
        self.probe_slots = choices.iter().map(|choice| choice.index()).collect();
        self.probe_waiting_list = None;
        self.probe_active = true;
        self.probe_fallback_mock = true;
        self.probe_profile_id = self.profile_id_current().to_string();
        self.probe_current = None;
        self.connection_error = None;
        self.diagnostic = None;
        self.push_log(
            Severity::Info,
            LogMsg::AutoProbeStarted {
                backends: choices.iter().map(|choice| choice.label_key()).collect(),
            },
        );
        self.footer_text = FooterText::Busy(FooterBusy::AutoProbe);
        // Legacy `start_busy("自动探测")` keeps the workbench busy until the
        // probe either connects or falls back to Mock.
        self.connecting = true;
        for slot in 1..5 {
            self.listed[slot] = false;
            self.list_failed[slot] = false;
            self.list_failed_reason[slot] = None;
            self.real_devices[slot].clear();
        }
        if was_connected {
            // Close the old session first without emitting a visible
            // Disconnected transition; the engine event advances the probe.
            if !self.send(Command::Disconnect) {
                self.session = None;
                self.read_only = None;
                self.probe_step();
            }
        } else {
            self.probe_step();
        }
        true
    }

    #[allow(dead_code)]
    pub fn auto_connect(&mut self) -> bool {
        self.auto_probe()
    }

    /// Probe one backend at a time, matching legacy `cmd_auto_connect`:
    /// enumerate, then immediately try to open the first device; stop on the
    /// first success and only move on after empty lists or failures.
    pub(crate) fn probe_step(&mut self) {
        if !self.probe_active {
            return;
        }
        let Some(slot) = self.probe_slots.first().copied() else {
            self.finish_probe_without_device();
            return;
        };
        self.probe_slots.remove(0);
        let Some(_backend) = TransportChoice::from_index(slot).backend() else {
            self.probe_step();
            return;
        };
        self.probe_waiting_list = Some(slot);
        self.probe_current = None;
        self.listed[slot] = false;
        self.list_failed[slot] = false;
        self.list_failed_reason[slot] = None;
        self.real_devices[slot].clear();
        let backend = TransportChoice::from_index(slot)
            .backend()
            .expect("real slot");
        if !self.send(Command::ListDevices { backend }) {
            self.probe_waiting_list = None;
            self.push_log(
                Severity::Info,
                LogMsg::AutoProbeSkip {
                    backend: TransportChoice::from_index(slot).label_key(),
                    reason: Key::ProbeReasonSkipped,
                },
            );
            self.probe_step();
        }
    }

    fn finish_probe_without_device(&mut self) {
        self.probe_active = false;
        self.probe_slots.clear();
        self.probe_waiting_list = None;
        self.probe_current = None;
        if self.probe_fallback_mock {
            self.probe_fallback_mock = false;
            self.push_log(Severity::Info, LogMsg::AutoProbeFallbackMock);
            let profile_id = self.probe_profile_id.clone();
            self.start_connect_with_profile(
                DeviceChoice::Mock(MockProfile::Generic),
                false,
                false,
                Some(profile_id),
            );
        } else {
            self.connecting = false;
        }
    }

    pub fn select_device(&mut self, index: usize) -> bool {
        if index >= self.devices.len() || index == self.selected_device {
            return false;
        }
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if self.interface_index == TransportChoice::Mock.index() {
            // Explicit mock profiles keep the isolated simulated selection path.
            if self.connected || self.connecting {
                self.push_log(Severity::Warn, LogMsg::DisconnectFirst);
                return true;
            }
            self.selected_device = index;
            let dev = self.device().clone();
            self.channel_index = 0;
            self.speed_index = dev.default_speed.min(dev.speeds.len().saturating_sub(1));
            self.detected_chip = None;
            self.selected_chip = None;
            self.chip_source = None;
            self.connection_error = None;
            self.diagnostic = None;
            self.device_rev = self.device_rev.wrapping_add(1);
            self.push_log(
                Severity::Info,
                LogMsg::DeviceSwitched {
                    model: dev.model,
                    firmware: dev.firmware,
                    simulated: dev.simulated,
                },
            );
            return true;
        }
        // Real transports: legacy DeviceChanged only updates the selected entry.
        self.selected_device = index;
        self.device_rev = self.device_rev.wrapping_add(1);
        true
    }

    /// Device combo picks index 0 = `自动选择` for real transports, followed
    /// by one entry per enumerated device (legacy `DeviceChanged` indexing).
    pub fn select_device_combo(&mut self, combo_index: usize) -> bool {
        if self.interface_index == TransportChoice::Mock.index() {
            return self.select_device(combo_index);
        }
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if combo_index == 0 {
            if self.device_auto_select {
                return false;
            }
            self.device_auto_select = true;
            self.device_rev = self.device_rev.wrapping_add(1);
            return true;
        }
        let index = combo_index - 1;
        if index >= self.devices.len() {
            return false;
        }
        self.device_auto_select = false;
        if index == self.selected_device {
            self.device_rev = self.device_rev.wrapping_add(1);
            return true;
        }
        self.select_device(index)
    }

    pub fn refresh_devices(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        let choice = TransportChoice::from_index(self.interface_index);
        let Some(backend) = choice.backend() else {
            return false;
        };
        // Legacy RefreshDevices keeps the current list/selection until the
        // worker returns a successful enumeration; failures preserve it.
        self.send(Command::ListDevices { backend });
        true
    }

    pub fn set_interface_index(&mut self, index: usize) -> bool {
        if index >= TransportChoice::ALL.len()
            || !TransportChoice::from_index(index).is_available()
            || index == self.interface_index
        {
            return false;
        }
        if !self.can_edit_interface() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return false;
        }
        self.interface_index = index;
        let choice = TransportChoice::from_index(index);
        self.profile_index = 0;
        if matches!(self.overlay, Overlay::ReadBoostRisk(_)) {
            self.overlay = Overlay::None;
        }
        if index == TransportChoice::Mock.index() {
            self.devices = self.rebuild_device_list();
            self.sync_mock_selection();
        } else {
            // Legacy TransportChanged clears the list and refreshes it.
            self.real_devices[index].clear();
            self.listed[index] = false;
            self.list_failed[index] = false;
            self.list_failed_reason[index] = None;
            self.devices.clear();
        }
        self.selected_device = 0;
        self.device_auto_select = true;
        if let Some(backend) = choice.backend() {
            self.listed[index] = false;
            self.list_failed[index] = false;
            self.list_failed_reason[index] = None;
            self.send(Command::ListDevices { backend });
        }
        self.device_rev = self.device_rev.wrapping_add(1);
        true
    }

    pub fn set_profile_index(&mut self, index: usize) -> bool {
        let choice = TransportChoice::from_index(self.interface_index);
        if index >= choice.profiles().len() || index == self.profile_index {
            return false;
        }
        if !self.can_edit_profile() {
            return false;
        }
        self.profile_index = index;
        self.device_rev = self.device_rev.wrapping_add(1);
        true
    }

    pub fn device_details(&mut self) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        let dev = self.device().clone();
        let session = self.session.clone();
        let simulated = session
            .as_ref()
            .map(|s| s.simulated)
            .unwrap_or(dev.simulated);
        let model = session
            .as_ref()
            .map(|s| s.model.clone())
            .unwrap_or(dev.model.clone());
        let firmware = session
            .as_ref()
            .map(|s| s.firmware.clone())
            .unwrap_or(dev.firmware.clone());
        let serial = session.as_ref().and_then(|s| s.serial.clone());
        let backend = session
            .as_ref()
            .and_then(|s| s.backend.clone())
            .or_else(|| dev.target.backend_id().map(str::to_string));
        let detail = session
            .as_ref()
            .map(|s| s.detail.clone())
            .unwrap_or(dev.detail.clone());
        let read_only = self
            .read_only
            .clone()
            .or_else(|| session.as_ref().and_then(|s| s.read_only.clone()));
        let channels = dev.channels.clone();
        self.push_result(
            Severity::Info,
            ResultMsg::DeviceDetails {
                model,
                firmware,
                simulated,
                channels,
                write_deny: self.write_base_deny(),
                serial,
                backend,
                detail,
                read_only,
            },
        );
        true
    }

    pub fn detect_chip(&mut self) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if !self.connected {
            self.push_log(Severity::Warn, LogMsg::NeedConnection);
            return true;
        }
        self.send(Command::DetectChip);
        true
    }

    pub fn detect_family(&mut self, family: omniprog_core::model::ChipFamily) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if !self.connected {
            self.push_log(Severity::Warn, LogMsg::NeedConnection);
            return true;
        }
        self.send(Command::DetectFamily { family });
        true
    }

    pub fn probe_i2c(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if !self.connected {
            self.push_log(Severity::Warn, LogMsg::NeedConnection);
            return true;
        }
        self.send(Command::ProbeI2c);
        true
    }

    pub fn benchmark(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if !self.connected {
            self.push_log(Severity::Warn, LogMsg::NeedConnection);
            return true;
        }
        let Some(chip) = self.selected_chip_info() else {
            self.push_log(Severity::Warn, LogMsg::NeedChip);
            return true;
        };
        let size = chip.size_bytes;
        let mut op = OperationState::idle();
        op.kind = Some(OpKind::Benchmark);
        op.range = (0, size);
        self.op = op;
        self.footer_text = FooterText::Busy(FooterBusy::Benchmark);
        self.send(Command::Benchmark);
        true
    }

    pub fn select_candidate_chip(&mut self, chip_index: usize) -> bool {
        let Some(chip) = self.chips.get(chip_index) else {
            return false;
        };
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        let id = chip.engine_id;
        self.send(Command::SelectChip { id });
        true
    }

    pub fn set_channel_index(&mut self, index: usize) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        if !self.is_xtw5_interface() || index >= 3 || index == self.channel_index {
            return false;
        }
        if self.connected && !self.session.as_ref().is_some_and(|s| s.channel_capable) {
            let applied = self
                .session
                .as_ref()
                .map(|s| channel_selector_index(s.channel_setting))
                .unwrap_or(0);
            self.channel_index = applied;
            self.push_log(
                Severity::Info,
                LogMsg::Ui {
                    key: Key::UiChannelUnsupported,
                },
            );
            self.device_rev = self.device_rev.wrapping_add(1);
            return true;
        }
        let setting = match index {
            0 => SpiChannelSetting::Auto,
            1 => SpiChannelSetting::Fixed(0),
            _ => SpiChannelSetting::Fixed(1),
        };
        self.channel_index = index;
        if self.connected {
            self.push_log(
                Severity::Info,
                LogMsg::ChannelSelect {
                    channel: index as u8,
                    online: true,
                },
            );
            self.send(Command::SetSpiChannel { setting });
        } else {
            self.push_log(
                Severity::Info,
                LogMsg::ChannelSelect {
                    channel: index as u8,
                    online: false,
                },
            );
        }
        self.device_rev = self.device_rev.wrapping_add(1);
        true
    }

    /// Select a base speed by its index in `base_speeds` (without the
    /// synthetic Auto-train entry).
    #[allow(dead_code)]
    pub fn set_speed_index(&mut self, index: usize) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        if self.base_speeds().get(index).copied().is_none() {
            return false;
        }
        self.apply_speed_index(index)
    }

    /// Legacy speed combo index: 0 = Auto train, 1.. = base speed entries.
    pub fn set_speed_selector_index(&mut self, selector: usize) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        if !self.is_xtw5_interface() {
            return false;
        }
        if selector == 0 {
            return self.select_auto_train();
        }
        let Some(index) = selector.checked_sub(1) else {
            return false;
        };
        let Some(option) = self.base_speeds().get(index).copied() else {
            return false;
        };
        self.speed_auto_train = false;
        if index != self.speed_index && self.is_xtw_36mhz_read_combo(index, self.read_boost_enabled)
        {
            self.overlay_scroll = 0;
            self.overlay = Overlay::ReadBoostRisk(ReadBoostRiskAction::SelectSpeed(option));
            return true;
        }
        self.apply_speed_index(index)
    }

    #[allow(dead_code)]
    pub fn apply_speed_selection(&mut self, option: SpeedOption) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        let Some(index) = self.base_speeds().iter().position(|speed| *speed == option) else {
            return false;
        };
        self.apply_speed_index(index)
    }

    pub(crate) fn apply_speed_index(&mut self, index: usize) -> bool {
        let Some(option) = self.base_speeds().get(index).copied() else {
            return false;
        };
        self.speed_auto_train = false;
        self.speed_index = index;
        self.speed_dirty = true;
        if self.connected {
            if !self.op.busy() {
                self.send(Command::SetSpiSpeed {
                    speed: option.to_engine(),
                });
            }
        } else {
            self.push_log(Severity::Info, LogMsg::SpeedSelect { speed: option });
        }
        self.device_rev = self.device_rev.wrapping_add(1);
        true
    }

    pub fn select_auto_train(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        if !self.is_xtw5_interface() {
            return false;
        }
        if self.connected {
            let Some(chip) = self.selected_chip_info() else {
                self.push_log(
                    Severity::Info,
                    LogMsg::Ui {
                        key: Key::UiAutoTrainNeedsChip,
                    },
                );
                return true;
            };
            if chip.family != ChipFamily::SpiNor {
                self.push_log(
                    Severity::Info,
                    LogMsg::Ui {
                        key: Key::UiAutoTrainNotNor,
                    },
                );
                return true;
            }
        } else if self
            .selected_chip_info()
            .is_some_and(|chip| chip.family != ChipFamily::SpiNor)
        {
            self.push_log(
                Severity::Info,
                LogMsg::Ui {
                    key: Key::UiAutoTrainNotNor,
                },
            );
            return true;
        }
        self.speed_auto_train = true;
        self.read_boost_enabled = false;
        self.read_boost_applied = false;
        self.write_boost_enabled = false;
        self.write_boost_applied = false;
        if self.connected {
            let (read_ok, write_ok) = self
                .session
                .as_ref()
                .map(|s| {
                    (
                        s.read_boost_supported(self.channel_index),
                        s.write_boost_supported(self.channel_index),
                    )
                })
                .unwrap_or((false, false));
            if read_ok {
                self.send(Command::SetReadBoost { enabled: false });
            }
            if write_ok {
                self.send(Command::SetWriteBoost { enabled: false });
            }
            self.maybe_start_auto_train();
        } else {
            self.push_log(
                Severity::Info,
                LogMsg::Ui {
                    key: Key::UiAutoTrainPending,
                },
            );
        }
        self.device_rev = self.device_rev.wrapping_add(1);
        true
    }

    pub fn train_spi(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        if !self.is_xtw5_interface() {
            return false;
        }
        self.select_auto_train()
    }

    pub fn apply_read_boost_selection(&mut self, enabled: bool) -> bool {
        if !self.is_xtw5_interface() || self.op.busy() || self.connecting || self.speed_auto_train {
            return false;
        }
        if !self.xtw_channel_allows_boost() {
            self.read_boost_enabled = false;
            self.read_boost_applied = false;
            self.push_log(
                Severity::Info,
                LogMsg::Ui {
                    key: Key::UiReadBoostChannelOne,
                },
            );
            self.device_rev = self.device_rev.wrapping_add(1);
            return true;
        }
        if self.connected
            && !self
                .session
                .as_ref()
                .is_some_and(|s| s.read_boost_supported(self.channel_index))
        {
            self.read_boost_enabled = false;
            self.push_log(
                Severity::Info,
                LogMsg::Ui {
                    key: Key::UiReadBoostUnsupportedFw,
                },
            );
            self.device_rev = self.device_rev.wrapping_add(1);
            return true;
        }
        if enabled
            && !self.read_boost_enabled
            && self.is_xtw_36mhz_read_combo(self.speed_index, true)
        {
            self.overlay_scroll = 0;
            self.overlay = Overlay::ReadBoostRisk(ReadBoostRiskAction::EnableReadBoost);
            return true;
        }
        self.apply_read_boost_now(enabled)
    }

    pub fn apply_read_boost_now(&mut self, enabled: bool) -> bool {
        if !self.is_xtw5_interface() || self.op.busy() || self.connecting || self.speed_auto_train {
            return false;
        }
        if enabled && !self.xtw_channel_allows_boost() {
            self.read_boost_enabled = false;
            self.read_boost_applied = false;
            self.push_log(
                Severity::Info,
                LogMsg::Ui {
                    key: Key::UiReadBoostChannelOne,
                },
            );
            self.device_rev = self.device_rev.wrapping_add(1);
            return true;
        }
        self.read_boost_enabled = enabled;
        if self.connected {
            self.send(Command::SetReadBoost { enabled });
        } else {
            self.read_boost_applied = false;
            self.push_log(Severity::Info, LogMsg::ReadBoostSelect { enabled });
        }
        self.device_rev = self.device_rev.wrapping_add(1);
        true
    }

    #[allow(dead_code)]
    pub fn set_read_boost(&mut self, enabled: bool) -> bool {
        self.apply_read_boost_selection(enabled)
    }

    pub fn apply_write_boost_selection(&mut self, enabled: bool) -> bool {
        if !self.is_xtw5_interface() || self.op.busy() || self.connecting || self.speed_auto_train {
            return false;
        }
        if !self.xtw_channel_allows_boost() {
            self.write_boost_enabled = false;
            self.write_boost_applied = false;
            self.push_log(
                Severity::Info,
                LogMsg::Ui {
                    key: Key::UiWriteBoostChannelOne,
                },
            );
            self.device_rev = self.device_rev.wrapping_add(1);
            return true;
        }
        if self.connected
            && !self
                .session
                .as_ref()
                .is_some_and(|s| s.write_boost_supported(self.channel_index))
        {
            self.write_boost_enabled = false;
            self.push_log(
                Severity::Info,
                LogMsg::Ui {
                    key: Key::UiWriteBoostUnsupportedFw,
                },
            );
            self.device_rev = self.device_rev.wrapping_add(1);
            return true;
        }
        self.write_boost_enabled = enabled;
        if self.connected {
            self.send(Command::SetWriteBoost { enabled });
        } else {
            self.write_boost_applied = false;
            self.push_log(Severity::Info, LogMsg::WriteBoostSelect { enabled });
        }
        self.device_rev = self.device_rev.wrapping_add(1);
        true
    }

    #[allow(dead_code)]
    pub fn set_write_boost(&mut self, enabled: bool) -> bool {
        self.apply_write_boost_selection(enabled)
    }

    pub fn set_vcc_index(&mut self, index: usize) -> bool {
        if self.op.busy() || self.connecting {
            return false;
        }
        if !self.is_xtw5_interface() {
            return false;
        }
        if self.connected
            && !self
                .session
                .as_ref()
                .is_some_and(|s| s.vcc_override_supported())
        {
            self.vcc_index = self.vcc_applied_index;
            self.push_log(
                Severity::Info,
                LogMsg::Ui {
                    key: Key::UiVccUnsupported,
                },
            );
            self.device_rev = self.device_rev.wrapping_add(1);
            return true;
        }
        let index = index.min(SpiVcc::ALL.len());
        if index == self.vcc_index {
            return false;
        }
        self.vcc_index = index;
        let label = SpiVcc::ALL
            .get(index.wrapping_sub(1))
            .filter(|_| index > 0)
            .map(|v| v.label().to_string());
        let online = self.connected;
        self.push_log(Severity::Info, LogMsg::VccSelect { label, online });
        if self.connected {
            let vcc = self.vcc_setting();
            self.send(Command::SetSpiVcc { vcc });
        }
        self.device_rev = self.device_rev.wrapping_add(1);
        true
    }

    pub fn toggle_copy_direction(&mut self) -> bool {
        if self.op.busy() || self.connecting || !self.is_xtw5_interface() {
            return false;
        }
        self.xtw_copy_direction = 1 - self.xtw_copy_direction.min(1);
        let (source, destination) = self.copy_channels();
        self.push_log(
            Severity::Info,
            LogMsg::CopyDirection {
                source,
                destination,
            },
        );
        true
    }

    fn copy_channels(&self) -> (u8, u8) {
        let source = (self.xtw_copy_direction.min(1)) as u8;
        (source, 1 - source)
    }

    fn chip_index_on_channel(&self, channel: u8) -> Option<usize> {
        let idx = usize::from(channel.min(1));
        if idx == self.ui_channel {
            self.selected_chip
        } else {
            self.channel_ui[idx].selected_chip
        }
    }

    pub fn request_production_copy(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            return true;
        }
        // Legacy UI prechecks: silent unless connected XTW-5 with channel support.
        if !self.connected || !self.is_xtw5_interface() {
            return true;
        }
        let channel_supported = self
            .session
            .as_ref()
            .is_some_and(|s| s.channel_capable && s.is_xtw5());
        if !channel_supported {
            return true;
        }
        let Some(chip) = self.selected_chip_info() else {
            self.ui_local_error(UiError::copy_local(CopyLocalUiError::NoChip));
            return true;
        };
        if !chip.writable || !chip.supported {
            self.ui_local_error(UiError::copy_local(CopyLocalUiError::NotWritable));
            return true;
        }
        if chip.family != ChipFamily::SpiNor {
            self.ui_local_error(UiError::copy_local(CopyLocalUiError::NotSpiNor));
            return true;
        }
        let selected_chip = chip.clone();
        let (source_channel, destination_channel) = self.copy_channels();
        let source_name = self
            .chip_index_on_channel(source_channel)
            .and_then(|idx| self.chips.get(idx))
            .map(|c| c.model.clone())
            .unwrap_or_else(|| selected_chip.model.clone());
        let destination_name = self
            .chip_index_on_channel(destination_channel)
            .and_then(|idx| self.chips.get(idx))
            .map(|c| c.model.clone())
            .unwrap_or_else(|| selected_chip.model.clone());
        self.push_log(
            Severity::Info,
            LogMsg::CopyUiStarted {
                source: source_channel,
                destination: destination_channel,
                size_bytes: selected_chip.size_bytes,
            },
        );
        let mut op = OperationState::idle();
        op.kind = Some(OpKind::Copy);
        op.range = (0, selected_chip.size_bytes);
        op.phases = 1;
        self.op = op;
        self.footer_text = FooterText::Busy(FooterBusy::Copy);
        self.pending_prepare = true;
        self.pending_prepare_kind = Some(OpKind::Copy);
        self.pending_copy = Some(PendingCopyUi {
            source_channel,
            destination_channel,
            source_chip: source_name,
            destination_chip: destination_name,
        });
        let sent = self.send(Command::Prepare {
            request: MutationRequest::CopyToSecondChip {
                source_channel,
                destination_channel,
                verify: true,
            },
        });
        if !sent {
            self.op = OperationState::idle();
            self.pending_prepare = false;
            self.pending_prepare_kind = None;
            self.pending_copy = None;
        }
        true
    }

    pub fn request_save_backup_dir(&mut self, dir: PathBuf) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if !self.has_backup {
            return false;
        }
        self.send(Command::SaveBackup { dir });
        true
    }

    pub(crate) fn maybe_start_pending_connect(&mut self) {
        if !self.lists_ready() {
            return;
        }
        let Some(pending) = self.pending_connect.take() else {
            return;
        };
        let choice = pending.choice;
        if pending.offline {
            match choice {
                DeviceChoice::Mock(profile) => {
                    self.interface_index = TransportChoice::Mock.index();
                    self.profile_index = 0;
                    self.devices = self.rebuild_device_list();
                    self.selected_device = 0;
                    self.select_mock_target(profile);
                    self.device_rev = self.device_rev.wrapping_add(1);
                }
                DeviceChoice::RealXtw5 => {
                    self.interface_index = TransportChoice::Xtw5.index();
                    self.devices = self.rebuild_device_list();
                    if let Some(index) = self.devices.iter().position(|d| {
                        matches!(
                            d.target,
                            DeviceTarget::Real {
                                backend: DriverBackend::Xtw5,
                                ..
                            }
                        )
                    }) {
                        self.selected_device = index;
                    }
                    self.device_rev = self.device_rev.wrapping_add(1);
                }
                DeviceChoice::RealCh341a | DeviceChoice::RealAny => {
                    let slot = TransportChoice::real_slots()
                        .find(|slot| !self.real_devices[*slot].is_empty())
                        .unwrap_or(TransportChoice::Xtw5.index());
                    self.interface_index = slot;
                    self.devices = self.rebuild_device_list();
                    self.selected_device = 0;
                    self.device_rev = self.device_rev.wrapping_add(1);
                }
            }
            return;
        }
        match choice {
            DeviceChoice::Mock(profile) => {
                self.start_connect(DeviceChoice::Mock(profile), pending.auto_default, false);
            }
            DeviceChoice::RealAny if pending.auto_default => {
                if TransportChoice::real_slots().any(|slot| !self.real_devices[slot].is_empty()) {
                    self.auto_probe();
                } else {
                    self.push_log(Severity::Warn, LogMsg::NoPhysicalDevice);
                    self.start_connect(DeviceChoice::Mock(MockProfile::Xtw5f), true, true);
                }
            }
            other => {
                let target_index = match other {
                    DeviceChoice::RealXtw5 => self
                        .devices
                        .iter()
                        .position(|d| {
                            matches!(
                                d.target,
                                DeviceTarget::Real {
                                    backend: DriverBackend::Xtw5,
                                    ..
                                }
                            )
                        })
                        .or_else(|| {
                            self.devices
                                .iter()
                                .position(|d| matches!(d.target, DeviceTarget::Real { .. }))
                        }),
                    DeviceChoice::RealCh341a => self
                        .devices
                        .iter()
                        .position(|d| {
                            matches!(
                                d.target,
                                DeviceTarget::Real {
                                    backend: DriverBackend::WinUsb,
                                    ..
                                }
                            )
                        })
                        .or_else(|| {
                            self.devices
                                .iter()
                                .position(|d| matches!(d.target, DeviceTarget::Real { .. }))
                        }),
                    DeviceChoice::RealAny => self
                        .devices
                        .iter()
                        .position(|d| matches!(d.target, DeviceTarget::Real { .. })),
                    DeviceChoice::Mock(_) => None,
                };
                match target_index {
                    Some(index) => {
                        self.selected_device = index;
                        let dev = self.device().clone();
                        self.channel_index = 0;
                        self.speed_index =
                            dev.default_speed.min(dev.speeds.len().saturating_sub(1));
                        self.device_rev = self.device_rev.wrapping_add(1);
                        self.start_connect(other, false, false);
                    }
                    None => {
                        self.push_log(Severity::Warn, LogMsg::NoPhysicalDevice);
                    }
                }
            }
        }
    }

    // -- buffer commands ---------------------------------------------------

    pub fn copy_read_to_write(&mut self) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if self.connecting || self.buffer.layout.is_none() {
            return false;
        }
        self.send(Command::CopyReadToWrite);
        true
    }

    pub fn swap_buffers(&mut self) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if self.connecting || self.buffer.layout.is_none() {
            return false;
        }
        self.send(Command::SwapBuffers);
        true
    }

    pub fn close_write_buffer(&mut self) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if !self.hex_has_data(HexSide::Write) {
            return false;
        }
        self.send(Command::ClearBuffer {
            side: Some(BufferSide::Write),
        });
        true
    }

    pub fn clear_read_buffer(&mut self) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if !self.hex_has_data(HexSide::Read) {
            return false;
        }
        self.send(Command::ClearBuffer {
            side: Some(BufferSide::Read),
        });
        true
    }

    pub fn clear_all_buffers(&mut self) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if !self.hex_has_data(HexSide::Write) && !self.hex_has_data(HexSide::Read) {
            return false;
        }
        self.send(Command::ClearBuffer { side: None });
        true
    }

    // -- file commands -----------------------------------------------------

    pub fn load_demo_data(&mut self) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if self.buffer.layout.is_none() {
            self.log_deny(WriteDeny::NoBuffer);
            return true;
        }
        match write_demo_file() {
            Ok(path) => {
                self.send(Command::LoadFile { path, offset: 0 });
                self.jump_target = None;
                self.push_log(
                    Severity::Info,
                    LogMsg::DemoLoaded {
                        bytes: DEMO_LEN as u64,
                    },
                );
                self.push_result(
                    Severity::Info,
                    ResultMsg::DemoNote {
                        bytes: DEMO_LEN as u64,
                    },
                );
            }
            Err(err) => self.record_file_error(err),
        }
        true
    }

    #[allow(dead_code)]
    pub fn request_load_file(&mut self, path: PathBuf) -> bool {
        self.request_load_file_at(path, 0)
    }

    pub fn request_load_file_at(&mut self, path: PathBuf, offset: u64) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if self.buffer.layout.is_none() {
            self.log_deny(WriteDeny::NoBuffer);
            return true;
        }
        self.jump_target = None;
        self.send(Command::LoadFile { path, offset });
        true
    }

    pub fn request_save_buffer(&mut self, path: PathBuf) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        let Some(range) = self.write_save_range() else {
            return false;
        };
        self.send(Command::SaveFile {
            path,
            range,
            source: BufferSide::Write,
        });
        true
    }

    pub fn request_save_selection(&mut self, path: PathBuf) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        let Some(range) = self.legacy_range_or_local_error() else {
            return true;
        };
        let side = self.active_hex().active;
        let source = match side {
            HexSide::Write => BufferSide::Write,
            HexSide::Read => BufferSide::Read,
        };
        self.send(Command::SaveFile {
            path,
            range,
            source,
        });
        true
    }

    pub fn request_export_backup(&mut self, path: PathBuf) -> bool {
        if self.op.busy() {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        let Some(range) = self.read_save_range() else {
            self.push_log(Severity::Warn, LogMsg::BufferEmpty { write: false });
            return true;
        };
        self.send(Command::SaveFile {
            path,
            range,
            source: BufferSide::Read,
        });
        true
    }

    pub fn write_save_range(&self) -> Option<ByteRange> {
        if let Some(range) = range_envelope(&self.buffer.written_ranges) {
            return Some(range);
        }
        if matches!(self.buffer.write_source, WriteBufferSource::CopiedFromRead)
            && let Some(range) = range_envelope(&self.buffer.read_segments)
        {
            return Some(range);
        }
        let size = self.buffer.main_size() as u64;
        (size > 0).then(|| ByteRange::full(size))
    }

    pub fn read_save_range(&self) -> Option<ByteRange> {
        if let ReadBufferSource::ChipRead { range } = self.buffer.read_source
            && range.len > 0
        {
            return Some(range);
        }
        range_envelope(&self.buffer.read_segments)
    }

    // -- operation commands ------------------------------------------------

    pub fn begin_operation(&mut self, kind: OpKind) -> bool {
        if kind == OpKind::Auto {
            return self.start_auto();
        }
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return false;
        }
        let deny = match kind {
            OpKind::Read => self.read_deny(),
            OpKind::Blank => self.blank_deny(),
            OpKind::Verify => self.verify_deny(),
            OpKind::Program => self.program_deny(),
            OpKind::Erase => self.erase_deny(),
            _ => None,
        };
        if let Some(deny) = deny {
            self.log_deny(deny);
            return false;
        }
        let Some(range) = self.legacy_range_or_local_error() else {
            return false;
        };
        self.jump_target = None;
        let tuple = (range.offset, range.len);
        self.footer_text = FooterText::Busy(match kind {
            OpKind::Read => FooterBusy::Read,
            OpKind::Blank => FooterBusy::Blank,
            OpKind::Verify => FooterBusy::Verify,
            OpKind::Program => FooterBusy::Write {
                differential: self.options.differential_write,
                skip_blank: self.options.skip_blank,
            },
            OpKind::Erase => FooterBusy::Erase,
            _ => FooterBusy::Read,
        });
        match kind {
            OpKind::Read => {
                self.focus_read_view();
                self.op = OperationState {
                    kind: Some(OpKind::Read),
                    range: tuple,
                    phases: 1,
                    ..OperationState::idle()
                };
                self.send(Command::Read { range });
            }
            OpKind::Blank => {
                self.op = OperationState {
                    kind: Some(OpKind::Blank),
                    range: tuple,
                    phases: 1,
                    ..OperationState::idle()
                };
                self.send(Command::BlankCheck { range });
            }
            OpKind::Verify => {
                self.op = OperationState {
                    kind: Some(OpKind::Verify),
                    range: tuple,
                    phases: 1,
                    ..OperationState::idle()
                };
                let fast_verify = self.fast_verify_enabled();
                self.send(Command::Verify { range, fast_verify });
            }
            OpKind::Program => {
                self.focus_write_view();
                self.op = OperationState {
                    kind: Some(OpKind::Program),
                    range: tuple,
                    phases: 1,
                    ..OperationState::idle()
                };
                self.pending_prepare = true;
                self.send(Command::Prepare {
                    request: MutationRequest::Write(WriteRequest {
                        range,
                        verify: self.options.verify_after_write,
                        differential: self.options.differential_write,
                        skip_blank: self.options.skip_blank,
                        fast_verify: self.options.verify_after_write && self.fast_verify_enabled(),
                    }),
                });
            }
            OpKind::Erase => {
                self.op = OperationState {
                    kind: Some(OpKind::Erase),
                    range: tuple,
                    phases: 1,
                    ..OperationState::idle()
                };
                self.pending_prepare = true;
                self.send(Command::Prepare {
                    request: MutationRequest::Erase(EraseRequest {
                        range,
                        verify: false,
                        preserve_outside: false,
                    }),
                });
            }
            _ => return false,
        }
        true
    }

    pub fn request_stop(&mut self) -> bool {
        if self.op.busy() && self.op.kind == Some(OpKind::Firmware) {
            self.push_log(
                Severity::Warn,
                LogMsg::Ui {
                    key: Key::FwCancelForbidden,
                },
            );
            return true;
        }
        if self.op.busy() && !self.op.stopping {
            self.op.stopping = true;
            self.op.eta_value_ms = None;
            self.op.rate_bps = None;
            self.footer_text = FooterText::Cancelling;
            self.engine.cancel();
            return true;
        }
        false
    }

    pub fn sfdp_info(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if let Some(deny) = self.sfdp_deny() {
            self.log_deny(deny);
            return true;
        }
        let mut op = OperationState::idle();
        op.kind = Some(OpKind::Sfdp);
        self.op = op;
        self.footer_text = FooterText::Busy(FooterBusy::Sfdp);
        self.send(Command::ReadSfdp);
        true
    }

    pub fn scan_bad_blocks(&mut self) -> bool {
        if self.op.busy() || self.connecting {
            self.push_log(Severity::Warn, LogMsg::BusyRefused);
            return true;
        }
        if let Some(deny) = self.badblock_deny() {
            self.log_deny(deny);
            return true;
        }
        self.pending_bad_blocks.clear();
        let mut op = OperationState::idle();
        op.kind = Some(OpKind::BadBlock);
        self.op = op;
        self.footer_text = FooterText::Busy(FooterBusy::BadBlocks);
        self.send(Command::ScanBadBlocks);
        true
    }

    // -- buffer synchronisation -------------------------------------------

    fn apply_snapshot(&mut self, snapshot: BufferSnapshot, reason: Option<BufferResetReason>) {
        let simulated = self.session.as_ref().is_some_and(|s| s.simulated);
        let layout = snapshot.layout;
        let main_size = layout.main_size.min(usize::MAX as u64) as usize;
        let spare_size = layout.spare_size.min(usize::MAX as u64) as usize;
        let layer_changed = self.buffer.layout.is_none_or(|old| {
            old.main_size != layout.main_size || old.spare_size != layout.spare_size
        });
        let prev_write = self.hex.buffers[0].clone();
        let prev_read = self.hex.buffers[1].clone();
        let prev_spare_write = self.spare_hex.buffers[0].clone();
        let prev_spare_read = self.spare_hex.buffers[1].clone();
        let read_cleared = matches!(snapshot.read.source, ReadBufferSource::Blank);
        let fresh = reason == Some(BufferResetReason::ChipSelected);

        let mut write = HexBuffer {
            file_name: None,
            bytes: snapshot.write.data.to_vec(),
            dirty: false,
            read_only: false,
            simulated,
            read_time: None,
        };
        match &snapshot.write.source {
            WriteBufferSource::Blank => {}
            WriteBufferSource::File { name, .. } => {
                write.file_name = Some(name.clone());
            }
            WriteBufferSource::CopiedFromRead => {
                write.file_name = Some("chip-readout.bin".into());
                write.dirty = true;
            }
            WriteBufferSource::ManualEdit
            | WriteBufferSource::Paste { .. }
            | WriteBufferSource::Fill { .. } => {
                write.file_name = prev_write.file_name.clone();
                write.dirty = prev_write.dirty;
            }
        }
        let mut read = HexBuffer {
            file_name: None,
            bytes: snapshot.read.data.to_vec(),
            dirty: false,
            read_only: true,
            simulated,
            read_time: None,
        };
        let keep_read_time = !read_cleared
            && !fresh
            && reason != Some(BufferResetReason::Swapped)
            && (!snapshot.read.segments.is_empty()
                || matches!(
                    reason,
                    None | Some(BufferResetReason::Cleared)
                        | Some(BufferResetReason::CopiedReadToWrite)
                ));
        if keep_read_time {
            read.read_time = prev_read.read_time.clone();
        }
        if main_size > write.bytes.len() {
            write.bytes.resize(main_size, 0xFF);
        }
        if main_size > read.bytes.len() {
            read.bytes.resize(main_size, 0xFF);
        }
        let wlen = write.bytes.len();
        let rlen = read.bytes.len();
        let mut spare_write = HexBuffer {
            file_name: None,
            bytes: snapshot.write.spare.to_vec(),
            dirty: snapshot.write.spare_edited,
            read_only: false,
            simulated,
            read_time: None,
        };
        let mut spare_read = HexBuffer {
            file_name: None,
            bytes: snapshot.read.spare.to_vec(),
            dirty: false,
            read_only: true,
            simulated,
            read_time: prev_spare_read.read_time.clone(),
        };
        if spare_size > spare_write.bytes.len() {
            spare_write.bytes.resize(spare_size, 0xFF);
        }
        if spare_size > spare_read.bytes.len() {
            spare_read.bytes.resize(spare_size, 0xFF);
        }
        if spare_size == 0 {
            spare_write.bytes.clear();
            spare_read.bytes.clear();
            spare_read.read_time = None;
        } else if read_cleared || fresh {
            spare_read.read_time = None;
        }
        if !fresh && !read_cleared && spare_read.read_time.is_none() {
            spare_read.read_time = prev_spare_read.read_time.clone();
        }
        if spare_write.dirty
            && prev_spare_write.file_name.is_some()
            && spare_write.file_name.is_none()
        {
            spare_write.file_name = prev_spare_write.file_name.clone();
        }
        let swlen = spare_write.bytes.len();
        let srlen = spare_read.bytes.len();

        if fresh {
            for ws in [&mut self.hex, &mut self.spare_hex, &mut self.security_hex] {
                ws.selection = [None, None];
                ws.cursor = [None, None];
                ws.scroll_rows = [0, 0];
                ws.clear_all_pending();
                ws.end_drag();
                ws.active = HexSide::Write;
            }
            self.tab = RegionTab::Main;
            self.jump_target = None;
        } else {
            if matches!(reason, Some(BufferResetReason::AfterMutation)) {
                self.jump_target = None;
            }
            if layer_changed {
                for ws in [&mut self.hex, &mut self.spare_hex, &mut self.security_hex] {
                    ws.selection = [None, None];
                    ws.cursor = [None, None];
                    ws.scroll_rows = [0, 0];
                    ws.clear_all_pending();
                    ws.end_drag();
                }
                self.jump_target = None;
            }
        }
        self.hex.buffers[0] = write;
        self.hex.buffers[1] = read;
        self.spare_hex.buffers[0] = spare_write;
        self.spare_hex.buffers[1] = spare_read;
        self.clamp_hex_state(wlen, rlen);
        self.clamp_workspace_state(swlen, srlen, 2);
        self.buffer = BufferView {
            layout: Some(layout),
            revision: snapshot.revision,
            read_segments: snapshot.read.segments.clone(),
            write_segments: snapshot.write.segments.clone(),
            written_ranges: snapshot.write.written_ranges.clone(),
            read_source: snapshot.read.source.clone(),
            write_source: snapshot.write.source.clone(),
            read_crc32: snapshot.read.crc32,
            write_crc32: snapshot.write.crc32,
            read_spare_crc32: snapshot.read.spare_crc32,
            write_spare_crc32: snapshot.write.spare_crc32,
            diff_ranges: snapshot.diff_ranges.clone(),
            diff_bytes: snapshot.diff_bytes,
            spare_edited: snapshot.write.spare_edited,
        };
        if self.tab == RegionTab::Spare && !self.spare_available() {
            self.tab = RegionTab::Main;
        }
        self.buffers_ready = true;
    }

    fn apply_update(&mut self, update: BufferUpdate) {
        let simulated = self.session.as_ref().is_some_and(|s| s.simulated);
        let main_size = update.layout.main_size.min(usize::MAX as u64) as usize;
        let spare_size = update.layout.spare_size.min(usize::MAX as u64) as usize;
        for idx in 0..2 {
            let buf = &mut self.hex.buffers[idx];
            if buf.bytes.len() != main_size && main_size > 0 {
                buf.bytes.resize(main_size, 0xFF);
            }
            let spare = &mut self.spare_hex.buffers[idx];
            if spare.bytes.len() != spare_size && spare_size > 0 {
                spare.bytes.resize(spare_size, 0xFF);
            } else if spare_size == 0 {
                spare.bytes.clear();
            }
        }
        for patch in &update.patches {
            match patch {
                BufferPatch::Data {
                    side,
                    plane,
                    offset,
                    data,
                } => {
                    let buf = match plane {
                        BufferPlane::Main => &mut self.hex.buffers[hex_side(*side).index()],
                        BufferPlane::Spare => &mut self.spare_hex.buffers[hex_side(*side).index()],
                    };
                    let start = (*offset).min(usize::MAX as u64) as usize;
                    if start <= buf.bytes.len() {
                        let end = start.saturating_add(data.len()).min(buf.bytes.len());
                        if end > start {
                            buf.bytes[start..end].copy_from_slice(&data[..end - start]);
                        }
                    }
                }
                BufferPatch::Fill {
                    side,
                    plane,
                    offset,
                    len,
                    value,
                } => {
                    let buf = match plane {
                        BufferPlane::Main => &mut self.hex.buffers[hex_side(*side).index()],
                        BufferPlane::Spare => &mut self.spare_hex.buffers[hex_side(*side).index()],
                    };
                    let start = (*offset).min(usize::MAX as u64) as usize;
                    if start <= buf.bytes.len() {
                        let end = start
                            .saturating_add((*len).min(usize::MAX as u64) as usize)
                            .min(buf.bytes.len());
                        if end > start {
                            buf.bytes[start..end].fill(*value);
                        }
                    }
                }
                BufferPatch::InvalidateRead { .. } => {}
            }
        }
        match &update.write_source {
            WriteBufferSource::Blank => {
                if update.written_ranges.is_empty() {
                    let buf = &mut self.hex.buffers[HexSide::Write.index()];
                    buf.file_name = None;
                    buf.dirty = false;
                }
            }
            WriteBufferSource::File { name, .. } => {
                let buf = &mut self.hex.buffers[HexSide::Write.index()];
                buf.file_name = Some(name.clone());
                buf.dirty = false;
            }
            WriteBufferSource::CopiedFromRead => {
                let buf = &mut self.hex.buffers[HexSide::Write.index()];
                buf.file_name = Some("chip-readout.bin".into());
                buf.dirty = true;
            }
            WriteBufferSource::ManualEdit
            | WriteBufferSource::Paste { .. }
            | WriteBufferSource::Fill { .. } => {
                self.hex.buffers[HexSide::Write.index()].dirty = true;
            }
        }
        self.hex.buffers[HexSide::Write.index()].simulated = simulated;
        self.hex.buffers[HexSide::Read.index()].simulated = simulated;
        self.spare_hex.buffers[HexSide::Write.index()].simulated = simulated;
        self.spare_hex.buffers[HexSide::Read.index()].simulated = simulated;
        if update.spare_edited {
            self.spare_hex.buffers[HexSide::Write.index()].dirty = true;
        }
        if matches!(update.read_source, ReadBufferSource::Blank) && update.read_segments.is_empty()
        {
            self.hex.buffers[HexSide::Read.index()].read_time = None;
        }
        let wlen = self.hex.buffers[HexSide::Write.index()].bytes.len();
        let rlen = self.hex.buffers[HexSide::Read.index()].bytes.len();
        let swlen = self.spare_hex.buffers[HexSide::Write.index()].bytes.len();
        let srlen = self.spare_hex.buffers[HexSide::Read.index()].bytes.len();
        self.clamp_hex_state(wlen, rlen);
        self.clamp_workspace_state(swlen, srlen, 2);
        self.buffer = BufferView {
            layout: Some(update.layout),
            revision: update.revision,
            read_segments: update.read_segments,
            write_segments: update.write_segments,
            written_ranges: update.written_ranges,
            read_source: update.read_source,
            write_source: update.write_source,
            read_crc32: update.read_crc32,
            write_crc32: update.write_crc32,
            read_spare_crc32: update.read_spare_crc32,
            write_spare_crc32: update.write_spare_crc32,
            diff_ranges: update.diff_ranges,
            diff_bytes: update.diff_bytes,
            spare_edited: update.spare_edited,
        };
        self.buffers_ready = true;
    }

    fn clamp_hex_state(&mut self, wlen: usize, rlen: usize) {
        clamp_shared_workspace(&mut self.hex, wlen, rlen);
    }

    fn clamp_workspace_state(&mut self, wlen: usize, rlen: usize, which: u8) {
        let ws = if which == 1 {
            &mut self.security_hex
        } else {
            &mut self.spare_hex
        };
        clamp_shared_workspace(ws, wlen, rlen);
    }
}

/// Keep the single shared selection/cursor/pending valid across both HEX
/// views, matching legacy's one global selection clamped to the active view.
fn clamp_shared_workspace(ws: &mut HexWorkspace, wlen: usize, rlen: usize) {
    let len = wlen.max(rlen);
    if len == 0 {
        ws.selection = [None, None];
        ws.cursor = [None, None];
        ws.pending = [None, None];
        ws.end_drag();
        ws.clamp_scroll(HexSide::Write);
        ws.clamp_scroll(HexSide::Read);
        return;
    }
    let max = len - 1;
    let selection = ws.selection[0].or(ws.selection[1]);
    if let Some(mut sel) = selection {
        sel.anchor = sel.anchor.min(max);
        sel.focus = sel.focus.min(max);
        if ws.selection[0].is_some() || ws.selection[1].is_some() {
            ws.selection = [Some(sel), Some(sel)];
        }
    }
    let cursor = ws.cursor[0].or(ws.cursor[1]);
    if let Some(mut cursor) = cursor {
        if cursor.pos > max {
            cursor.pos = max;
            cursor.nibble = Nibble::High;
        }
        if ws.cursor[0].is_some() || ws.cursor[1].is_some() {
            ws.cursor = [Some(cursor), Some(cursor)];
        }
    }
    if ws.pending.iter().flatten().any(|(off, _)| *off > max) {
        ws.pending = [None, None];
    }
    ws.clamp_scroll(HexSide::Write);
    ws.clamp_scroll(HexSide::Read);
}

fn default_profile_for_backend(backend: DriverBackend) -> &'static str {
    omniprog_transport::profiles_for_backend(backend)
        .first()
        .map(|profile| profile.id)
        .unwrap_or("ch341a_3v3")
}

fn speed_options_for_backend(backend: DriverBackend) -> Vec<SpeedOption> {
    match backend {
        DriverBackend::Xtw5 => vec![
            SpeedOption::Mhz18,
            SpeedOption::Mhz9,
            SpeedOption::Mhz4_5,
            SpeedOption::Mhz2_25,
            SpeedOption::Mhz1_125,
        ],
        DriverBackend::Xtw100 => vec![
            SpeedOption::Mhz36,
            SpeedOption::Mhz18,
            SpeedOption::Mhz9,
            SpeedOption::Mhz4_5,
            SpeedOption::Mhz2_25,
            SpeedOption::Mhz1_125,
            SpeedOption::Khz562_5,
            SpeedOption::Khz281_25,
        ],
        DriverBackend::Ch347 => vec![
            SpeedOption::Mhz60,
            SpeedOption::Mhz30,
            SpeedOption::Mhz15,
            SpeedOption::Mhz7_5,
            SpeedOption::Mhz3_75,
            SpeedOption::Mhz1_875,
            SpeedOption::Khz937_5,
            SpeedOption::Khz468_75,
        ],
        _ => vec![SpeedOption::Mhz18],
    }
}

fn probe_reason_for_error(error: &omniprog_engine::EngineError) -> Key {
    match p_text(&error.params, "cause_code") {
        Some("driver_unavailable") => Key::ProbeReasonDriver,
        Some("device_not_found") => Key::ProbeReasonNotFound,
        Some("usb_error") => Key::ProbeReasonUsb,
        _ => match error.code {
            omniprog_core::error::ErrorCode::DriverUnavailable => Key::ProbeReasonDriver,
            omniprog_core::error::ErrorCode::DeviceNotFound => Key::ProbeReasonNotFound,
            omniprog_core::error::ErrorCode::Usb => Key::ProbeReasonUsb,
            _ => Key::ProbeReasonSkipped,
        },
    }
}

fn backend_slot(id: &str) -> Option<usize> {
    match id {
        "winusb" => Some(TransportChoice::WinUsb.index()),
        "libusb" => Some(TransportChoice::Libusb.index()),
        "wch" => Some(TransportChoice::Wch.index()),
        "xtw5" | "xtw-5" => Some(TransportChoice::Xtw5.index()),
        "xtw100" | "xtw-100" | "xtw100pro" | "xtwpro" => Some(TransportChoice::Xtw100.index()),
        "minproi" | "minpro-i" | "minpro_i" | "minpro" => Some(TransportChoice::MinproI.index()),
        "ch347" | "ch347t" | "ch347f" | "ch347-wch" => Some(TransportChoice::Ch347.index()),
        "xtw3" | "xtw-3" | "ch32v_msc" => Some(TransportChoice::Xtw3.index()),
        "ezp2025" | "ezp-2025" | "ezp" => Some(TransportChoice::Ezp2025.index()),
        _ => None,
    }
}

fn classify_connect_failure(error: &EngineError) -> Option<omniprog_transport::UsbOpenProblem> {
    use omniprog_transport::UsbOpenProblem as Problem;
    let text = format!(
        "{} {}",
        error.detail.as_deref().unwrap_or(""),
        p_text(&error.params, "hint").unwrap_or("")
    )
    .to_ascii_lowercase();
    if text.contains("permission denied") || text.contains("access denied") {
        return Some(Problem::PermissionDenied);
    }
    if text.contains("busy") || text.contains("claimed") || text.contains("in use") {
        return Some(Problem::Busy);
    }
    if text.contains("only available on windows")
        || text.contains("not supported by this platform")
        || text.contains("unsupported")
    {
        return Some(Problem::UnsupportedInterface);
    }
    if text.contains("no longer connected") || text.contains("disconnected") {
        return Some(Problem::Disconnected);
    }
    if text.contains("not found") || text.contains("no device") || text.contains("not present") {
        return Some(Problem::NoDevice);
    }
    match error.code {
        omniprog_core::error::ErrorCode::DeviceNotFound => Some(Problem::NoDevice),
        omniprog_core::error::ErrorCode::Unsupported => Some(Problem::UnsupportedInterface),
        omniprog_core::error::ErrorCode::DriverUnavailable
        | omniprog_core::error::ErrorCode::Usb
        | omniprog_core::error::ErrorCode::Io => Some(Problem::Other),
        _ => None,
    }
}

fn diagnose_failure(backend: Option<&str>, error: &EngineError) -> Option<Diagnostic> {
    let blocking: Vec<Diagnostic> = omniprog_platform::diagnose_usb()
        .into_iter()
        .filter(|d| d.severity() == DiagnosticSeverity::Blocking)
        .collect();
    let want_xtw = backend == Some("xtw5");
    let want_ch341 = matches!(backend, Some("winusb") | Some("libusb") | Some("wch"));
    let live = blocking
        .iter()
        .find(|d| {
            let kind = d
                .param(DiagnosticParamKey::Kind)
                .unwrap_or_default()
                .to_ascii_lowercase();
            if want_xtw {
                kind.contains("xtw") || kind.contains("1001")
            } else if want_ch341 {
                kind.contains("ch341") || kind.contains("5512")
            } else {
                true
            }
        })
        .or_else(|| blocking.first());
    if let Some(problem) = classify_connect_failure(error) {
        // An explicit open-error classification wins over the live snapshot:
        // the device may have been fixed or hidden between failure and check.
        if let Some(diagnostic) = live
            && diagnostic.id == omniprog_platform::DiagnosticId::from_open_problem(problem)
        {
            return Some(diagnostic.clone());
        }
        return Some(omniprog_platform::diagnose_open_problem(
            problem,
            error.detail.clone(),
        ));
    }
    live.cloned()
}

fn session_view_from(info: &DeviceSessionInfo) -> SessionView {
    let identity = &info.identity;
    let model = identity
        .model
        .clone()
        .unwrap_or_else(|| identity.name.clone());
    let firmware = identity.firmware.clone().unwrap_or_default();
    let read_only = info.policy.read_only_reason().map(|reason| ReadOnlyView {
        message_id: reason.message_id,
        model: reason.model.clone(),
        firmware: reason.firmware.clone(),
        detail: reason.detail.clone(),
    });
    let channel_capable = info.capabilities.spi_channel_selection;
    let channels = if channel_capable {
        vec![ChannelOption::Auto, ChannelOption::Ch0, ChannelOption::Ch1]
    } else {
        vec![ChannelOption::Spi1]
    };
    let speeds = if info.capabilities.spi_speed {
        identity
            .backend
            .map(speed_options_for_backend)
            .unwrap_or_else(|| {
                vec![
                    SpeedOption::Mhz18,
                    SpeedOption::Mhz9,
                    SpeedOption::Mhz4_5,
                    SpeedOption::Mhz2_25,
                    SpeedOption::Mhz1_125,
                ]
            })
    } else {
        vec![SpeedOption::Mhz18]
    };
    let wanted = SpeedOption::from_engine(info.settings.spi_speed);
    let default_speed = speeds.iter().position(|s| *s == wanted).unwrap_or(0);
    SessionView {
        model,
        firmware,
        serial: identity.serial.clone(),
        programmer_id: identity.programmer_id.clone(),
        backend: identity.backend.map(|b| b.id().to_string()),
        profile_id: identity.profile_id.clone(),
        detail: identity.detail.clone(),
        simulated: identity.simulator,
        read_only,
        channels,
        speeds,
        channel_capable,
        channel_setting: info.channel.setting,
        default_speed,
        capabilities: info.capabilities,
        settings: info.settings,
        channel_binding: info.channel.clone(),
    }
}

// ---------------------------------------------------------------------------
// Deterministic demo image (written to a temp file and loaded via engine)
// ---------------------------------------------------------------------------

pub(crate) fn demo_bytes() -> Vec<u8> {
    let mut data = vec![0u8; DEMO_LEN];
    for (i, byte) in data.iter_mut().enumerate() {
        *byte = (i as u8).wrapping_mul(31) ^ 0x5A;
    }
    let header = b"OMNIPROG DEMO FIRMWARE v0.1";
    data[..header.len()].copy_from_slice(header);
    for (i, byte) in data[0x20..0x40].iter_mut().enumerate() {
        *byte = ((i + 0x20) as u8).wrapping_mul(3).wrapping_add(0x40);
    }
    for i in 0..64 {
        data[0x40 + i] = ((i * 7 + 0x11) & 0xFF) as u8;
    }
    let text = b"OmniProg-rs workbench demo / simulated image / NOT REAL FIRMWARE";
    data[0x80..0x80 + text.len()].copy_from_slice(text);
    for i in 0..64 {
        data[0x100 + i] = (i as u8) ^ 0x5A;
    }
    for base in [0x800usize, 0x1000, 0x2000] {
        for i in 0..256 {
            data[base + i] = (i as u8).wrapping_mul(13).wrapping_add(0xA5);
        }
    }
    data[0x3A] = 0x5A;
    data[0x45] = 0xAA;
    data[0x52] = 0x33;
    data[0x103] = 0x12;
    data
}

fn write_demo_file() -> Result<PathBuf, String> {
    let path = std::env::temp_dir().join(format!(
        "omniprog-workbench-demo-{}.bin",
        std::process::id()
    ));
    std::fs::write(&path, demo_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}
