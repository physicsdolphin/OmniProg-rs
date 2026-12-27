// SPDX-License-Identifier: GPL-3.0-or-later
//! Engine worker: owns the programmer session, chip selection, buffers,
//! operation state and the mutation token table.

mod buffer_ops;
mod mutations;
mod ops;
mod session;

use crate::buffer::{BufferSide, ReadBufferSource, WriteBufferSource};
use crate::command::Command;
use crate::error::EngineError;
use crate::event::{
    DeviceInfo, Event, OperationId, OperationProgress, OperationResult, TokenInvalidationReason,
};
use crate::message::{LogEntry, LogLevel, MessageId, Params};
use crate::policy::{CapabilityFlags, DeviceIdentity, DevicePolicy};
use crate::provider::{EngineConfig, ProgrammerProvider};
use crate::token::{OperationToken, TokenBinding};
use crate::types::{
    BufferStateInfo, ChannelBinding, ChipRow, ChipSelectionSource, DetectionSummary,
    DeviceSessionInfo, EngineState, IndeterminateState, MockProfile, MutationKind, MutationRequest,
    OperationSettings,
};
use omniprog_core::buffer::DualBuffer;
use omniprog_core::bus::SpiChannelSetting;
use omniprog_core::control::{CancelToken, Progress};
use omniprog_core::database::ChipDatabase;
use omniprog_core::error::ErrorCode;
use omniprog_core::model::{ChipGeometry, ChipSpec};
use omniprog_core::operation::{Backup, ProgrammerSession};
use omniprog_transport::DriverBackend;
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) struct SessionState {
    pub(crate) id: u64,
    pub(crate) programmer: ProgrammerSession,
    pub(crate) identity: DeviceIdentity,
    pub(crate) policy: DevicePolicy,
    pub(crate) capabilities: CapabilityFlags,
    pub(crate) simulator: bool,
    pub(crate) backend: Option<DriverBackend>,
    pub(crate) profile_id: String,
}

#[derive(Default)]
pub(crate) struct ChannelSlot {
    pub(crate) chip: Option<ChipSpec>,
    pub(crate) buffers: Option<DualBuffer>,
    pub(crate) read_source: ReadBufferSource,
    pub(crate) write_source: WriteBufferSource,
    pub(crate) revision: u64,
    pub(crate) last_backup: Option<Backup>,
    pub(crate) selection_source: ChipSelectionSource,
    pub(crate) last_detection: Option<DetectionSummary>,
}

pub(crate) struct PendingToken {
    pub(crate) request: MutationRequest,
    pub(crate) binding: TokenBinding,
}

pub(crate) struct Worker {
    pub(crate) events: Sender<Event>,
    pub(crate) provider: Box<dyn ProgrammerProvider>,
    pub(crate) config: EngineConfig,
    pub(crate) db: Option<ChipDatabase>,
    pub(crate) started: Instant,
    pub(crate) log_seq: u64,
    pub(crate) session: Option<SessionState>,
    pub(crate) next_session_id: u64,
    pub(crate) last_backend: Option<DriverBackend>,
    pub(crate) mock_seed_pattern: bool,
    pub(crate) mock_profile: MockProfile,
    /// A mock connection is attached in the UI but the selected chip could
    /// not create a simulator session (legacy keeps the connection usable so
    /// another chip can be selected without reconnecting).
    pub(crate) mock_attached: bool,
    pub(crate) settings: OperationSettings,
    pub(crate) chip: Option<ChipSpec>,
    pub(crate) selection_source: ChipSelectionSource,
    pub(crate) last_detection: Option<DetectionSummary>,
    pub(crate) buffers: Option<DualBuffer>,
    pub(crate) read_source: ReadBufferSource,
    pub(crate) write_source: WriteBufferSource,
    pub(crate) buffer_revision: u64,
    pub(crate) last_backup: Option<Backup>,
    pub(crate) channel_slots: [ChannelSlot; 2],
    pub(crate) active_channel: u8,
    pub(crate) pending_tokens: HashMap<u64, PendingToken>,
    pub(crate) invalidated_reasons: HashMap<u64, TokenInvalidationReason>,
    pub(crate) invalidated_order: VecDeque<u64>,
    pub(crate) next_token_id: u64,
    pub(crate) indeterminate: Option<IndeterminateState>,
    pub(crate) cancel_slot: Arc<Mutex<Option<CancelToken>>>,
}

impl Worker {
    pub(crate) fn new(
        events: Sender<Event>,
        provider: Box<dyn ProgrammerProvider>,
        config: EngineConfig,
        cancel_slot: Arc<Mutex<Option<CancelToken>>>,
    ) -> Self {
        let mut worker = Self {
            events,
            provider,
            config,
            db: None,
            started: Instant::now(),
            log_seq: 0,
            session: None,
            next_session_id: 0,
            last_backend: None,
            mock_seed_pattern: true,
            mock_profile: MockProfile::Generic,
            mock_attached: false,
            settings: OperationSettings::default(),
            chip: None,
            selection_source: ChipSelectionSource::None,
            last_detection: None,
            buffers: None,
            read_source: ReadBufferSource::Blank,
            write_source: WriteBufferSource::Blank,
            buffer_revision: 0,
            last_backup: None,
            channel_slots: [ChannelSlot::default(), ChannelSlot::default()],
            active_channel: 0,
            pending_tokens: HashMap::new(),
            invalidated_reasons: HashMap::new(),
            invalidated_order: VecDeque::new(),
            next_token_id: 1,
            indeterminate: None,
            cancel_slot,
        };
        match &worker.config.database_path {
            Some(path) => match ChipDatabase::load_file(path) {
                Ok(db) => {
                    let count = db.len() as u64;
                    let detail = format!("{} ({})", path.display(), db.source());
                    worker.db = Some(db);
                    worker.emit_log_with_detail(
                        LogLevel::Info,
                        MessageId::DatabaseLoaded,
                        Params::new()
                            .with_bool("bundled", false)
                            .with_u64("chip_count", count),
                        Some(detail),
                    );
                }
                Err(err) => {
                    let error = EngineError::from_core(
                        MessageId::DatabaseLoadFailed,
                        Params::new().with_bool("bundled", false),
                        &err,
                    );
                    worker.emit_error(error);
                }
            },
            None => match ChipDatabase::bundled() {
                Ok(db) => {
                    let count = db.len() as u64;
                    let detail = db.source().to_string();
                    worker.db = Some(db);
                    worker.emit_log_with_detail(
                        LogLevel::Info,
                        MessageId::DatabaseLoaded,
                        Params::new()
                            .with_bool("bundled", true)
                            .with_u64("chip_count", count),
                        Some(detail),
                    );
                }
                Err(err) => {
                    let error = EngineError::from_core(
                        MessageId::DatabaseLoadFailed,
                        Params::new().with_bool("bundled", true),
                        &err,
                    );
                    worker.emit_error(error);
                }
            },
        }
        worker
    }

    pub(crate) fn run(mut self, rx: Receiver<Command>) {
        while let Ok(command) = rx.recv() {
            self.handle(command);
        }
        if let Some(session) = self.session.as_mut() {
            let _ = session.programmer.close();
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::ListDevices { backend } => self.cmd_list_devices(backend),
            Command::ConnectReal {
                backend,
                profile_id,
                device,
            } => self.cmd_connect_real(backend, profile_id, device),
            Command::ConnectMock { seed_pattern } => self.cmd_connect_mock(seed_pattern),
            Command::ConnectMockProfile {
                profile,
                profile_id,
                seed_pattern,
            } => self.cmd_connect_mock_profile(profile, profile_id.as_deref(), seed_pattern),
            Command::Disconnect => self.cmd_disconnect(),
            Command::UsbDevicesChanged => self.cmd_usb_devices_changed(),
            Command::GetState => self.cmd_get_state(),
            Command::SetSpiSpeed { speed } => self.cmd_set_spi_speed(speed),
            Command::SetSpiChannel { setting } => self.cmd_set_spi_channel(setting),
            Command::SetSpiVcc { vcc } => self.cmd_set_spi_vcc(vcc),
            Command::SetWriteBoost { enabled } => self.cmd_set_write_boost(enabled),
            Command::SetReadBoost { enabled } => self.cmd_set_read_boost(enabled),
            Command::TrainSpi => self.cmd_train_spi(),
            Command::SearchChips {
                query,
                family,
                limit,
            } => self.cmd_search_chips(&query, family, limit),
            Command::SelectChip { id } => self.cmd_select_chip(id),
            Command::DetectChip => self.cmd_detect_chip(),
            Command::DetectFamily { family } => self.cmd_detect_family(family),
            Command::ProbeI2c => self.cmd_probe_i2c(),
            Command::Read { range } => self.cmd_read(range),
            Command::Verify { range, fast_verify } => self.cmd_verify(range, fast_verify),
            Command::VerifyChipId => self.cmd_verify_chip_id(),
            Command::BlankCheck { range } => self.cmd_blank_check(range),
            Command::PatternCheck(request) => self.cmd_pattern_check(request),
            Command::ReadSecurityRegister { index } => self.cmd_read_security_register(index),
            Command::ReadSfdp => self.cmd_read_sfdp(),
            Command::ScanBadBlocks => self.cmd_scan_bad_blocks(),
            Command::Benchmark => self.cmd_benchmark(),
            Command::RequestBufferSnapshot => self.cmd_request_buffer_snapshot(),
            Command::CopyReadToWrite => self.cmd_copy_read_to_write(),
            Command::SwapBuffers => self.cmd_swap_buffers(),
            Command::LoadFile { path, offset } => self.cmd_load_file(&path, offset),
            Command::SaveFile {
                path,
                range,
                source,
            } => self.cmd_save_file(&path, range, source),
            Command::EditBuffer {
                plane,
                offset,
                data,
            } => self.cmd_edit_buffer(plane, offset, &data),
            Command::PasteBuffer {
                plane,
                offset,
                data,
                insert,
            } => self.cmd_paste_buffer(plane, offset, &data, insert),
            Command::FillBuffer {
                plane,
                range,
                pattern,
                seed,
            } => self.cmd_fill_buffer(plane, range, pattern, seed),
            Command::ClearBuffer { side } => self.cmd_clear_buffer(side),
            Command::Prepare { request } => self.cmd_prepare(request),
            Command::PreviewPlan { request } => self.cmd_preview_plan(request),
            Command::Execute { token } => self.cmd_execute(token),
            Command::FlashFirmware { path } => self.cmd_flash_firmware(&path),
            Command::FlashFirmwareBoot { path, profile_id } => {
                self.cmd_flash_firmware_boot(&path, &profile_id)
            }
            Command::Cancel => self.handle_cancel(),
            Command::SaveBackup { dir } => self.cmd_save_backup(&dir),
        }
    }

    pub(crate) fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    pub(crate) fn timestamp_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub(crate) fn emit_log(&mut self, level: LogLevel, message_id: MessageId, params: Params) {
        self.emit_log_with_detail(level, message_id, params, None);
    }

    pub(crate) fn emit_log_with_detail(
        &mut self,
        level: LogLevel,
        message_id: MessageId,
        params: Params,
        technical_detail: Option<String>,
    ) {
        self.log_seq += 1;
        let entry = LogEntry {
            seq: self.log_seq,
            timestamp_ms: self.timestamp_ms(),
            level,
            message_id,
            params,
            technical_detail,
        };
        self.emit(Event::Log(entry));
    }

    pub(crate) fn emit_error(&mut self, error: EngineError) {
        self.log_seq += 1;
        let entry = LogEntry {
            seq: self.log_seq,
            timestamp_ms: self.timestamp_ms(),
            level: LogLevel::Error,
            message_id: error.message_id,
            params: error.params.clone(),
            technical_detail: error.detail.clone(),
        };
        self.emit(Event::Log(entry));
        self.emit(Event::Error(error));
    }

    pub(crate) fn is_simulator(&self) -> bool {
        self.mock_attached
            || self
                .session
                .as_ref()
                .is_some_and(|session| session.simulator)
    }

    pub(crate) fn session_channel_capable(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.programmer.supports_spi_channel_selection())
    }

    pub(crate) fn event_channel(&self) -> u8 {
        if self.session_channel_capable() {
            self.active_channel.min(1)
        } else {
            0
        }
    }

    pub(crate) fn channel_binding(&self) -> ChannelBinding {
        let Some(session) = self.session.as_ref() else {
            return ChannelBinding::single_channel();
        };
        if !session.programmer.supports_spi_channel_selection() {
            return ChannelBinding::single_channel();
        }
        match session.programmer.spi_channel_state() {
            Some(state) => ChannelBinding {
                capable: true,
                setting: state.setting,
                resolved: state.active,
                active: Some(state.active),
                available: state.available,
                boost_capable: state.boost_capable,
            },
            None => ChannelBinding {
                capable: true,
                setting: SpiChannelSetting::Auto,
                resolved: self.active_channel.min(1),
                active: None,
                available: [false; 2],
                boost_capable: true,
            },
        }
    }

    pub(crate) fn session_info(&self) -> Option<DeviceSessionInfo> {
        let session = self.session.as_ref()?;
        Some(DeviceSessionInfo {
            identity: session.identity.clone(),
            policy: session.policy.clone(),
            capabilities: session.capabilities,
            channel: self.channel_binding(),
            settings: self.settings,
        })
    }

    pub(crate) fn state_snapshot(&self) -> EngineState {
        EngineState {
            session: self.session_info(),
            chip: self.chip.as_ref().map(ChipRow::from_chip),
            selection_source: self.selection_source.clone(),
            last_detection: self.last_detection.clone(),
            buffer: self.buffers.as_ref().map(|buffers| BufferStateInfo {
                revision: self.buffer_revision,
                layout: buffers.layout().into(),
            }),
            indeterminate: self.indeterminate.clone(),
            pending_tokens: self.pending_tokens.len(),
            busy: false,
        }
    }

    pub(crate) fn cmd_get_state(&mut self) {
        let state = self.state_snapshot();
        self.emit(Event::State(Box::new(state)));
    }

    pub(crate) fn handle_cancel(&mut self) {
        if let Ok(guard) = self.cancel_slot.lock()
            && let Some(token) = guard.as_ref()
        {
            token.cancel();
        }
    }

    pub(crate) fn begin_operation(
        &mut self,
        operation: OperationId,
    ) -> Result<CancelToken, EngineError> {
        let Some(session) = self.session.as_mut() else {
            return Err(missing_session_error(MessageId::NotConnected));
        };
        session.programmer.reset_cancel();
        let token = session.programmer.cancel_token();
        if let Ok(mut slot) = self.cancel_slot.lock() {
            *slot = Some(token.clone());
        }
        self.emit(Event::OperationStarted {
            operation,
            channel: self.event_channel(),
        });
        Ok(token)
    }

    pub(crate) fn clear_cancel(&self) {
        if let Ok(mut slot) = self.cancel_slot.lock() {
            *slot = None;
        }
    }

    /// Invalidate all pending prepared-operation tokens and record why, so a
    /// later `Execute` reports a meaningful invalidation reason.
    pub(crate) fn revoke_tokens(&mut self, reason: TokenInvalidationReason) {
        if self.pending_tokens.is_empty() {
            return;
        }
        let tokens: Vec<OperationToken> = self
            .pending_tokens
            .keys()
            .map(|id| OperationToken::new(*id))
            .collect();
        for token in &tokens {
            self.record_invalidated(token.id(), reason);
        }
        self.pending_tokens.clear();
        self.emit(Event::TokensInvalidated {
            tokens: tokens.clone(),
            reason,
        });
        self.emit_log(
            LogLevel::Info,
            MessageId::TokenInvalidated,
            Params::new()
                .with_u64("count", tokens.len() as u64)
                .with_text("reason", reason.as_str()),
        );
    }

    fn record_invalidated(&mut self, token_id: u64, reason: TokenInvalidationReason) {
        const MAX_RECORDS: usize = 64;
        if self.invalidated_reasons.insert(token_id, reason).is_none() {
            self.invalidated_order.push_back(token_id);
        }
        while self.invalidated_order.len() > MAX_RECORDS {
            if let Some(oldest) = self.invalidated_order.pop_front() {
                self.invalidated_reasons.remove(&oldest);
            }
        }
    }

    pub(crate) fn take_invalidation_reason(
        &mut self,
        token_id: u64,
    ) -> Option<TokenInvalidationReason> {
        self.invalidated_reasons.remove(&token_id)
    }
}

/// Build a progress callback that emits structured progress events. Core
/// `Progress::message` strings are deliberately not forwarded.
pub(crate) fn progress_callback(
    events: Sender<Event>,
    operation: OperationId,
    chip: &ChipSpec,
) -> impl FnMut(Progress) {
    let unit_scale = match &chip.geometry {
        ChipGeometry::Microwire { org_bits, .. } => f64::from(*org_bits) / 8.0,
        _ => 1.0,
    };
    let chip_size = chip.size_bytes;
    let started = Instant::now();
    let mut phase_started = started;
    let mut last_phase: Option<omniprog_core::control::Phase> = None;
    let mut last_pct: Option<u64> = None;
    let mut last_at = started;
    let mut last_done = 0u64;
    move |p: Progress| {
        let now = Instant::now();
        let pct = (p.done.min(p.total) * 100)
            .checked_div(p.total)
            .unwrap_or(0);
        let finished = p.total > 0 && p.done >= p.total;
        let phase_changed = last_phase != Some(p.phase);
        let periodic = now.duration_since(last_at) >= Duration::from_millis(250);
        let due = finished
            || phase_changed
            || last_pct.is_none()
            || (last_pct != Some(pct) && now.duration_since(last_at) >= Duration::from_millis(50))
            || periodic;
        if !due {
            return;
        }
        if phase_changed {
            phase_started = now;
            last_done = 0;
            last_at = now;
        }
        let elapsed_ms = now.duration_since(started).as_millis() as u64;
        let phase_elapsed = now.duration_since(phase_started).as_secs_f64();
        let sample_dt = now.duration_since(last_at).as_secs_f64();
        let rate_bytes_per_sec = if p.total > 1 {
            let delta_bytes = p.done.saturating_sub(last_done) as f64 * unit_scale;
            if delta_bytes > 0.0 && sample_dt >= 0.001 {
                Some(delta_bytes / sample_dt)
            } else if p.done > 0 && phase_elapsed >= 0.001 {
                Some(p.done as f64 * unit_scale / phase_elapsed)
            } else {
                None
            }
        } else {
            None
        };
        let eta_ms = rate_bytes_per_sec.and_then(|rate| {
            if rate > 0.0 && p.total > p.done {
                let remaining_bytes = (p.total - p.done) as f64 * unit_scale;
                Some((remaining_bytes / rate * 1000.0).round() as u64)
            } else {
                None
            }
        });
        last_phase = Some(p.phase);
        last_pct = Some(pct);
        last_at = now;
        last_done = p.done;
        let _ = events.send(Event::Progress(OperationProgress {
            operation,
            phase: p.phase,
            done: p.done,
            total: p.total,
            message: p.message,
            elapsed_ms,
            eta_ms,
            rate_bytes_per_sec,
            offset: p.offset,
            segment: p.segment,
            chip_size,
        }));
    }
}

pub(crate) fn missing_session_error(reason: MessageId) -> EngineError {
    EngineError::new(ErrorCode::DeviceNotFound, reason)
        .with_params(Params::new().with_message_id("reason", MessageId::NotConnected))
        .with_detail("no programmer session is open")
}

pub(crate) fn missing_chip_error(failure: MessageId) -> EngineError {
    EngineError::new(ErrorCode::NotFound, failure)
        .with_params(Params::new().with_message_id("reason", MessageId::MutationBlockedNoChip))
        .with_detail("no chip model is selected")
}

pub(crate) fn side_param(side: BufferSide) -> &'static str {
    match side {
        BufferSide::Read => "read",
        BufferSide::Write => "write",
    }
}

pub(crate) fn mutation_params(kind: MutationKind, simulator: bool) -> Params {
    Params::new()
        .with_text("mutation", kind.as_str())
        .with_bool("simulator", simulator)
}
