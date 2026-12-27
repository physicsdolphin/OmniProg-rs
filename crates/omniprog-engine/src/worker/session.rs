// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::event::{BufferResetReason, DisconnectReason, SpiTrainingAttemptSummary};
use crate::message::{MessageId, Params};
use crate::policy::{CapabilityFlags, DeviceIdentity, DevicePolicy};
use crate::types::{ChipSelectionSource, DetectionNote, DetectionOutcome, DetectionSummary};
use omniprog_core::bus::{
    ProgrammerCapabilities, ProgrammerInfo, SpiChannelSetting, SpiSpeed, SpiVcc,
};
use omniprog_core::control::Phase;
use omniprog_core::model::{ChipFamily, ChipSpec};
use omniprog_core::operation::{AutoDetection, DetectionResult, ProgrammerSession};
use omniprog_transport::{FirmwareFlashPhase, FirmwareFlashProgress};
use std::mem;
use std::path::Path;

impl Worker {
    pub(crate) fn cmd_list_devices(&mut self, backend: DriverBackend) {
        self.last_backend = Some(backend);
        match self.provider.list_devices(backend) {
            Ok(devices) => {
                let count = devices.len();
                let infos: Vec<DeviceInfo> = devices
                    .into_iter()
                    .map(|entry| DeviceInfo {
                        backend,
                        index: entry.index,
                        id: entry.id,
                        name: entry.name,
                        detail: entry.detail,
                    })
                    .collect();
                if count == 0
                    && self.session.as_ref().is_some_and(|session| {
                        !session.simulator && session.backend == Some(backend)
                    })
                {
                    self.clear_session_for_disconnect(TokenInvalidationReason::Disconnected);
                    self.emit(Event::Disconnected {
                        reason: DisconnectReason::EnumerationEmpty,
                    });
                    self.emit_log(
                        LogLevel::Warning,
                        MessageId::ProgrammerOffline,
                        Params::new().with_text("backend", backend.id()),
                    );
                }
                self.emit(Event::DevicesListed {
                    backend,
                    devices: infos,
                });
                self.emit_log(
                    LogLevel::Info,
                    MessageId::DevicesListed,
                    Params::new()
                        .with_text("backend", backend.id())
                        .with_u64("count", count as u64),
                );
            }
            Err(error) => self.emit_error(error),
        }
    }

    pub(crate) fn cmd_connect_real(
        &mut self,
        backend: DriverBackend,
        profile_id: String,
        device: Option<usize>,
    ) {
        let profile = if profile_id.trim().is_empty() {
            self.config.default_profile_id.clone()
        } else {
            profile_id
        };
        self.last_backend = Some(backend);
        if self.session.is_some() {
            self.clear_session_for_disconnect(TokenInvalidationReason::SessionChanged);
            self.emit(Event::Disconnected {
                reason: DisconnectReason::SessionReplaced,
            });
        }
        self.mock_attached = false;
        match self.provider.open_real(backend, device, &profile) {
            Ok(programmer) => self.install_real_session(backend, profile, programmer),
            Err(error) => {
                self.emit_error(error);
                self.emit(Event::Disconnected {
                    reason: DisconnectReason::ConnectionFailed,
                });
            }
        }
    }

    /// Install a freshly opened real programmer session and run the same
    /// post-connect sequence as `ConnectReal` (capability probe, context reset,
    /// token revocation, Connected event, identity log, read-only policy log
    /// and one-shot auto probe).
    pub(crate) fn install_real_session(
        &mut self,
        backend: DriverBackend,
        profile: String,
        programmer: Box<dyn omniprog_core::bus::Programmer>,
    ) {
        let info = programmer.info().clone();
        let simulator = info.id == "mock";
        let policy = DevicePolicy::from_programmer_info(&info);
        let session_id = self.fresh_session_id();
        let identity = DeviceIdentity::new(session_id, simulator, &info, Some(backend), &profile);
        let mut session = ProgrammerSession::new(programmer);
        let capabilities = capability_flags(&mut session, &info);
        self.session = Some(SessionState {
            id: session_id,
            programmer: session,
            identity,
            policy,
            capabilities,
            simulator,
            backend: Some(backend),
            profile_id: profile,
        });
        self.settings = OperationSettings::default();
        // Match the legacy connect order: clear the slot for the hardware's
        // current channel, log and run the one-shot probe, then emit Connected
        // with the post-probe channel/available/boost state.
        let initial_channel = self
            .session
            .as_ref()
            .and_then(|session| session.programmer.spi_channel_state())
            .map(|state| state.active.min(1))
            .unwrap_or(0);
        self.clear_all_context(initial_channel);
        self.revoke_tokens(TokenInvalidationReason::SessionChanged);
        let identity = self
            .session
            .as_ref()
            .map(|session| session.identity.clone())
            .expect("session just installed");
        self.emit(Event::ChipSelectionCleared {
            channel: self.event_channel(),
        });
        self.log_connected(&identity, simulator);
        if let Some(reason) = self
            .session
            .as_ref()
            .and_then(|s| s.policy.read_only_reason())
        {
            self.emit_log(
                LogLevel::Warning,
                reason.message_id,
                reason
                    .params()
                    .with_bool("simulator", simulator)
                    .with_text("programmer_id", identity.programmer_id.clone()),
            );
        }
        self.auto_probe_after_connect();
        let session_info = self.session_info().expect("session just installed");
        self.emit(Event::Connected {
            session: Box::new(session_info),
            chip: None,
            buffer: None,
        });
    }

    pub(crate) fn cmd_connect_mock(&mut self, seed_pattern: bool) {
        self.cmd_connect_mock_profile(MockProfile::Generic, None, seed_pattern);
    }

    pub(crate) fn cmd_connect_mock_profile(
        &mut self,
        profile: MockProfile,
        profile_id: Option<&str>,
        seed_pattern: bool,
    ) {
        if self.session.is_some() {
            self.clear_session_for_disconnect(TokenInvalidationReason::SessionChanged);
            self.emit(Event::Disconnected {
                reason: DisconnectReason::SessionReplaced,
            });
        }
        self.mock_attached = false;
        self.mock_seed_pattern = seed_pattern;
        self.mock_profile = profile;
        // Legacy mock connect switches to channel 0 context and keeps the
        // existing channel chip/buffers; only a fresh chip resets the buffers.
        self.switch_channel_context(0);
        self.settings = OperationSettings::default();
        self.revoke_tokens(TokenInvalidationReason::SessionChanged);
        let existing_chip = self.chip.clone();
        let Some(chip) = existing_chip.clone().or_else(|| self.default_mock_chip()) else {
            let error = EngineError::new(ErrorCode::Database, MessageId::MockNoChip);
            self.emit_error(error);
            self.emit(Event::Disconnected {
                reason: DisconnectReason::ConnectionFailed,
            });
            return;
        };
        let new_chip = existing_chip.is_none();
        if !chip.is_supported() {
            // Legacy emits Connected before trying to create the simulator
            // session. An unsupported chip only logs a warning and leaves the
            // Mock connection up, so the user can disconnect or select a
            // supported chip and get a session without reconnecting.
            self.session = None;
            self.mock_attached = true;
            let actual_info = ProgrammerInfo {
                id: "mock".into(),
                name: format!("Mock {}", chip.name),
                detail: "in-memory simulator".into(),
                capabilities: ProgrammerCapabilities::XTW5,
            };
            let (info, profile_id) = match self.mock_profile {
                MockProfile::Generic => (
                    actual_info,
                    profile_id
                        .map(str::to_owned)
                        .unwrap_or_else(|| self.config.default_profile_id.clone()),
                ),
                other => mock_profile_info(other, &actual_info),
            };
            let policy = DevicePolicy::from_programmer_info(&info);
            let session_id = self.fresh_session_id();
            let identity = DeviceIdentity::new(session_id, true, &info, None, &profile_id);
            let capabilities = CapabilityFlags::from_capabilities(info.capabilities);
            let session_info = DeviceSessionInfo {
                identity,
                policy,
                capabilities,
                channel: self.channel_binding(),
                settings: self.settings,
            };
            self.emit(Event::Connected {
                session: Box::new(session_info),
                chip: None,
                buffer: None,
            });
            self.emit_log(
                LogLevel::Info,
                MessageId::MockConnected,
                Params::new()
                    .with_bool("simulator", true)
                    .with_text("profile", profile_id)
                    .with_text("chip", chip.name.clone())
                    .with_bool("seed_pattern", seed_pattern),
            );
            self.emit_log(
                LogLevel::Warning,
                MessageId::MockChipNotCreated,
                Params::new().with_text("chip", chip.name.clone()),
            );
            if let Some(snapshot) = self.build_snapshot() {
                self.emit(Event::BufferSnapshot { snapshot });
            }
            return;
        }
        let programmer = match self.provider.open_mock(&chip, seed_pattern) {
            Ok(programmer) => programmer,
            Err(error) => {
                self.emit_error(error);
                self.emit(Event::Disconnected {
                    reason: DisconnectReason::ConnectionFailed,
                });
                return;
            }
        };
        let actual_info = programmer.info().clone();
        let (info, profile_id) = match self.mock_profile {
            MockProfile::Generic => (
                actual_info,
                profile_id
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.config.default_profile_id.clone()),
            ),
            other => mock_profile_info(other, &actual_info),
        };
        let policy = DevicePolicy::from_programmer_info(&info);
        let session_id = self.fresh_session_id();
        let identity = DeviceIdentity::new(session_id, true, &info, None, &profile_id);
        let mut session = ProgrammerSession::new(programmer);
        let capabilities = capability_flags(&mut session, &info);
        let identity_profile = identity.profile_id.clone();
        self.session = Some(SessionState {
            id: session_id,
            programmer: session,
            identity,
            policy,
            capabilities,
            simulator: true,
            backend: None,
            profile_id,
        });
        self.chip = Some(chip.clone());
        if new_chip {
            self.selection_source = ChipSelectionSource::Manual;
            if let Err(error) = self.install_buffer_for_chip(&chip) {
                self.emit_error(error);
            }
        }
        let session_info = self.session_info().expect("mock session just installed");
        let buffer_info = self.state_snapshot().buffer;
        self.emit(Event::Connected {
            session: Box::new(session_info.clone()),
            chip: Some(ChipRow::from_chip(&chip)),
            buffer: buffer_info,
        });
        self.emit_log(
            LogLevel::Info,
            MessageId::MockConnected,
            Params::new()
                .with_bool("simulator", true)
                .with_text("profile", identity_profile)
                .with_text("chip", chip.name.clone())
                .with_bool("seed_pattern", seed_pattern),
        );
        self.emit_log(
            LogLevel::Info,
            MessageId::MockChipReady,
            Params::new().with_text("chip", chip.name.clone()),
        );
        if let Some(reason) = session_info.policy.read_only_reason() {
            self.emit_log(
                LogLevel::Warning,
                reason.message_id,
                reason
                    .params()
                    .with_bool("simulator", true)
                    .with_text("programmer_id", session_info.identity.programmer_id.clone()),
            );
        }
        if new_chip {
            self.emit(Event::ChipSelected {
                channel: self.event_channel(),
                chip: ChipRow::from_chip(&chip),
                source: ChipSelectionSource::Manual,
            });
            if self.buffers.is_some() {
                self.emit_buffer_reset(BufferResetReason::ChipSelected);
            }
            self.emit_chip_selected_log(&chip);
        } else if self.buffers.is_some()
            && let Some(snapshot) = self.build_snapshot()
        {
            self.emit(Event::BufferSnapshot { snapshot });
        }
    }

    fn emit_chip_selected_log(&mut self, chip: &ChipSpec) {
        if self.buffers.is_none() {
            return;
        }
        let buffer_bytes = self
            .buffers
            .as_ref()
            .map(|buffers| buffers.layout().main_size)
            .unwrap_or(chip.size_bytes);
        self.emit_log(
            LogLevel::Info,
            MessageId::ChipSelected,
            Params::new()
                .with_text("chip", chip.name.clone())
                .with_u64("size_bytes", chip.size_bytes)
                .with_u64("buffer_bytes", buffer_bytes)
                .with_bool("simulator", self.is_simulator()),
        );
    }

    pub(crate) fn cmd_disconnect(&mut self) {
        self.clear_session_for_disconnect(TokenInvalidationReason::Disconnected);
        self.emit(Event::Disconnected {
            reason: DisconnectReason::Requested,
        });
        self.emit_log(LogLevel::Info, MessageId::DeviceDisconnected, Params::new());
    }

    pub(crate) fn cmd_usb_devices_changed(&mut self) {
        let backend = self
            .session
            .as_ref()
            .and_then(|session| session.backend)
            .or(self.last_backend);
        let Some(backend) = backend else {
            return;
        };
        match self.provider.list_devices(backend) {
            Ok(devices) if devices.is_empty() => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| !session.simulator && session.backend == Some(backend))
                {
                    self.clear_session_for_disconnect(TokenInvalidationReason::Disconnected);
                    self.emit(Event::Disconnected {
                        reason: DisconnectReason::DeviceUnplugged,
                    });
                    self.emit_log(
                        LogLevel::Warning,
                        MessageId::DeviceUnplugged,
                        Params::new().with_text("backend", backend.id()),
                    );
                }
            }
            Ok(devices) => {
                let infos: Vec<DeviceInfo> = devices
                    .into_iter()
                    .map(|entry| DeviceInfo {
                        backend,
                        index: entry.index,
                        id: entry.id,
                        name: entry.name,
                        detail: entry.detail,
                    })
                    .collect();
                let count = infos.len();
                self.emit(Event::DevicesListed {
                    backend,
                    devices: infos,
                });
                self.emit_log(
                    LogLevel::Info,
                    MessageId::DevicesListed,
                    Params::new()
                        .with_text("backend", backend.id())
                        .with_u64("count", count as u64),
                );
            }
            Err(error) => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| !session.simulator && session.backend == Some(backend))
                {
                    self.clear_session_for_disconnect(TokenInvalidationReason::Disconnected);
                    self.emit(Event::Disconnected {
                        reason: DisconnectReason::DeviceUnplugged,
                    });
                    self.emit_log(
                        LogLevel::Warning,
                        MessageId::DeviceUnplugged,
                        Params::new().with_text("backend", backend.id()),
                    );
                } else {
                    self.emit_error(error);
                }
            }
        }
    }

    pub(crate) fn clear_session_for_disconnect(&mut self, reason: TokenInvalidationReason) {
        if let Some(mut session) = self.session.take() {
            let _ = session.programmer.close();
        }
        if let Ok(mut slot) = self.cancel_slot.lock() {
            *slot = None;
        }
        self.settings = OperationSettings::default();
        self.mock_attached = false;
        self.revoke_tokens(reason);
    }

    fn fresh_session_id(&mut self) -> u64 {
        self.next_session_id += 1;
        self.next_session_id
    }

    pub(crate) fn clear_all_context(&mut self, initial_channel: u8) {
        self.channel_slots = [ChannelSlot::default(), ChannelSlot::default()];
        self.active_channel = initial_channel.min(1);
        self.chip = None;
        self.buffers = None;
        self.read_source = ReadBufferSource::Blank;
        self.write_source = WriteBufferSource::Blank;
        self.buffer_revision = 0;
        self.last_backup = None;
        self.selection_source = ChipSelectionSource::None;
        self.last_detection = None;
    }

    pub(crate) fn switch_channel_context(&mut self, target: u8) -> bool {
        let target = target.min(1);
        if target == self.active_channel {
            return false;
        }
        let old = usize::from(self.active_channel.min(1));
        {
            let slot = &mut self.channel_slots[old];
            slot.chip = self.chip.take();
            slot.buffers = self.buffers.take();
            slot.read_source = mem::take(&mut self.read_source);
            slot.write_source = mem::take(&mut self.write_source);
            slot.revision = mem::replace(&mut self.buffer_revision, 0);
            slot.last_backup = self.last_backup.take();
            slot.selection_source = mem::take(&mut self.selection_source);
            slot.last_detection = self.last_detection.take();
        }
        self.active_channel = target;
        let slot = &mut self.channel_slots[usize::from(target)];
        self.chip = slot.chip.take();
        self.buffers = slot.buffers.take();
        self.read_source = mem::take(&mut slot.read_source);
        self.write_source = mem::take(&mut slot.write_source);
        self.buffer_revision = slot.revision;
        self.last_backup = slot.last_backup.take();
        self.selection_source = mem::take(&mut slot.selection_source);
        self.last_detection = slot.last_detection.take();
        true
    }

    fn default_mock_chip(&self) -> Option<ChipSpec> {
        let db = self.db.as_ref()?;
        db.search("W25Q64BV", Some(ChipFamily::SpiNor))
            .into_iter()
            .next()
            .cloned()
            .or_else(|| {
                db.search("", Some(ChipFamily::SpiNor))
                    .into_iter()
                    .find(|chip| chip.writable && chip.is_supported())
                    .cloned()
            })
            .or_else(|| {
                db.chips()
                    .iter()
                    .find(|chip| chip.writable && chip.is_supported())
                    .cloned()
            })
    }

    fn log_connected(&mut self, identity: &DeviceIdentity, simulator: bool) {
        let message_id = if simulator {
            MessageId::MockConnected
        } else {
            MessageId::HardwareConnected
        };
        let mut params = Params::new()
            .with_bool("simulator", simulator)
            .with_text("programmer_id", identity.programmer_id.clone())
            .with_text("name", identity.name.clone())
            .with_text("profile", identity.profile_id.clone());
        if let Some(backend) = identity.backend {
            params = params.with_text("backend", backend.id());
        }
        params = params.with_text("detail", identity.detail.clone());
        if let Some(model) = &identity.model {
            params = params.with_text("model", model.clone());
        }
        if let Some(firmware) = &identity.firmware {
            params = params.with_text("firmware", firmware.clone());
        }
        if let Some(serial) = &identity.serial {
            params = params.with_text("serial", serial.clone());
        }
        self.emit_log(LogLevel::Info, message_id, params);
    }

    fn auto_probe_after_connect(&mut self) {
        if self.db.is_none() {
            self.emit_log(
                LogLevel::Info,
                MessageId::ChipDetectionStarted,
                Params::new()
                    .with_text("mode", "auto_probe")
                    .with_bool("database_loaded", false),
            );
            return;
        }
        let memory_ops = self
            .session
            .as_ref()
            .is_some_and(|session| session.capabilities.memory_ops);
        if self.session.is_none() {
            return;
        }
        self.emit_log(
            LogLevel::Info,
            MessageId::ChipDetectionStarted,
            Params::new()
                .with_text("mode", "auto_probe")
                .with_bool("database_loaded", true)
                .with_bool("memory_ops", memory_ops),
        );
        let result = {
            let db = self.db.as_ref().expect("database checked");
            let session = self.session.as_mut().expect("session checked");
            session.programmer.detect_auto(db)
        };
        match result {
            Ok(detected) => self.handle_auto_detection(detected, "auto_probe", true),
            Err(err) => {
                let params = Params::new()
                    .with_text("mode", "auto_probe")
                    .with_error_code("cause_code", err.code());
                self.emit_log_with_detail(
                    LogLevel::Info,
                    MessageId::ChipDetectionFailed,
                    params,
                    Some(err.to_string()),
                );
            }
        }
    }

    pub(crate) fn cmd_search_chips(
        &mut self,
        query: &str,
        family: Option<ChipFamily>,
        limit: usize,
    ) {
        let Some(db) = self.db.as_ref() else {
            return;
        };
        let found = db.search(query, family);
        let total = found.len();
        let items: Vec<ChipRow> = found
            .into_iter()
            .take(limit)
            .map(ChipRow::from_chip)
            .collect();
        self.emit(Event::ChipSearchResults {
            query: query.to_string(),
            family,
            total,
            items,
        });
        self.emit_log(
            LogLevel::Info,
            MessageId::ChipsFound,
            Params::new()
                .with_text("query", query.to_string())
                .with_u64("total", total as u64),
        );
    }

    pub(crate) fn cmd_select_chip(&mut self, id: usize) {
        let Some(chip) = self.db.as_ref().and_then(|db| db.get(id)).cloned() else {
            let error = EngineError::new(ErrorCode::NotFound, MessageId::ChipSelectionFailed)
                .with_params(Params::new().with_u64("chip_id", id as u64))
                .with_detail("chip id is not present in the loaded database");
            self.emit_error(error);
            return;
        };
        self.apply_selected_chip(chip, ChipSelectionSource::Manual);
    }

    pub(crate) fn apply_selected_chip(&mut self, chip: ChipSpec, source: ChipSelectionSource) {
        self.revoke_tokens(TokenInvalidationReason::ChipChanged);
        self.chip = Some(chip.clone());
        self.selection_source = source.clone();
        if let Err(error) = self.install_buffer_for_chip(&chip) {
            self.emit_error(error);
        }
        let attached_mock = self.mock_attached
            || self
                .session
                .as_ref()
                .is_some_and(|session| session.simulator);
        if attached_mock {
            if !chip.is_supported() {
                if self.session.is_some() {
                    self.clear_session_for_disconnect(TokenInvalidationReason::SessionChanged);
                }
                self.session = None;
                self.mock_attached = true;
                self.emit_log(
                    LogLevel::Warning,
                    MessageId::MockChipNotCreated,
                    Params::new().with_text("chip", chip.name.clone()),
                );
            } else {
                match self.provider.open_mock(&chip, self.mock_seed_pattern) {
                    Ok(programmer) => {
                        let actual_info = programmer.info().clone();
                        let existing_profile = self.session.as_ref().map_or_else(
                            || self.config.default_profile_id.clone(),
                            |s| s.profile_id.clone(),
                        );
                        let (info, profile_id) = match self.mock_profile {
                            MockProfile::Generic => (actual_info, existing_profile),
                            other => mock_profile_info(other, &actual_info),
                        };
                        let policy = DevicePolicy::from_programmer_info(&info);
                        let mut session = ProgrammerSession::new(programmer);
                        let capabilities = capability_flags(&mut session, &info);
                        if let Some(existing) = self.session.as_mut() {
                            let session_id = existing.id;
                            existing.programmer = session;
                            existing.identity =
                                DeviceIdentity::new(session_id, true, &info, None, &profile_id);
                            existing.policy = policy;
                            existing.capabilities = capabilities;
                            existing.profile_id = profile_id;
                        } else {
                            let session_id = self.fresh_session_id();
                            let identity =
                                DeviceIdentity::new(session_id, true, &info, None, &profile_id);
                            self.session = Some(SessionState {
                                id: session_id,
                                programmer: session,
                                identity,
                                policy,
                                capabilities,
                                simulator: true,
                                backend: None,
                                profile_id,
                            });
                        }
                        self.mock_attached = false;
                        self.emit_log(
                            LogLevel::Info,
                            MessageId::MockChipReady,
                            Params::new().with_text("chip", chip.name.clone()),
                        );
                    }
                    Err(error) => {
                        // Legacy drops the session and reports the error but
                        // keeps the Mock connection attached.
                        self.clear_session_for_disconnect(TokenInvalidationReason::SessionChanged);
                        self.mock_attached = true;
                        self.emit_error(error);
                    }
                }
            }
        }
        let channel = self.event_channel();
        let row = ChipRow::from_chip(&chip);
        self.emit(Event::ChipSelected {
            channel,
            chip: row,
            source,
        });
        if self.buffers.is_some() {
            self.emit_buffer_reset(BufferResetReason::ChipSelected);
        }
        self.emit_chip_selected_log(&chip);
    }

    pub(crate) fn cmd_detect_chip(&mut self) {
        if self.session.is_none() {
            let error = missing_session_error(MessageId::ChipDetectionFailed).with_params(
                Params::new()
                    .with_message_id("reason", MessageId::NotConnected)
                    .with_text("mode", "detect_chip"),
            );
            self.emit_error(error);
            return;
        }
        let memory_ops = self
            .session
            .as_ref()
            .is_some_and(|session| session.capabilities.memory_ops);
        if self.db.is_none() {
            self.emit_error(
                EngineError::new(ErrorCode::Database, MessageId::ChipDetectionFailed)
                    .with_params(Params::new().with_text("mode", "detect_chip"))
                    .with_detail("chip database is not loaded"),
            );
            return;
        }
        self.emit_log(
            LogLevel::Info,
            MessageId::ChipDetectionStarted,
            Params::new()
                .with_text("mode", "detect_chip")
                .with_bool("memory_ops", memory_ops),
        );
        let result = {
            let db = self.db.as_ref().expect("database checked");
            self.session
                .as_mut()
                .expect("session checked")
                .programmer
                .detect_auto(db)
        };
        match result {
            Ok(detected) => self.handle_auto_detection(detected, "detect_chip", true),
            Err(err) => {
                let error = EngineError::from_core(
                    MessageId::ChipDetectionFailed,
                    Params::new().with_text("mode", "detect_chip"),
                    &err,
                );
                self.emit_error(error);
            }
        }
    }

    pub(crate) fn cmd_detect_family(&mut self, family: ChipFamily) {
        if self.session.is_none() {
            let error = missing_session_error(MessageId::ChipDetectionFailed).with_params(
                Params::new()
                    .with_message_id("reason", MessageId::NotConnected)
                    .with_text("mode", "detect_family")
                    .with_text("family", family.label()),
            );
            self.emit_error(error);
            return;
        }
        let result = {
            let Some(db) = self.db.as_ref() else {
                self.emit_error(
                    EngineError::new(ErrorCode::Database, MessageId::ChipDetectionFailed)
                        .with_params(
                            Params::new()
                                .with_text("mode", "detect_family")
                                .with_text("family", family.label()),
                        )
                        .with_detail("chip database is not loaded"),
                );
                return;
            };
            let session = self.session.as_mut().expect("session checked");
            match family {
                ChipFamily::SpiNand => session.programmer.detect_nand(db),
                _ => session.programmer.detect_nor(db),
            }
        };
        match result {
            Ok(detection) => {
                let summary = summary_from_detection(detection);
                self.emit_detection_candidate("detect_family", &summary);
                self.emit_detection_notes("detect_family", &summary);
                self.finish_detection(summary, true);
            }
            Err(err) => {
                let error = EngineError::from_core(
                    MessageId::ChipDetectionFailed,
                    Params::new()
                        .with_text("mode", "detect_family")
                        .with_text("family", family.label()),
                    &err,
                );
                self.emit_error(error);
            }
        }
    }

    fn emit_detection_candidate(&mut self, mode: &str, summary: &DetectionSummary) {
        let params = detection_log_params(
            summary.family,
            summary.id.as_deref(),
            summary.candidates.len(),
            None,
        )
        .with_text("mode", mode);
        self.emit_log(LogLevel::Info, MessageId::ChipDetected, params);
    }

    fn emit_detection_notes(&mut self, mode: &str, summary: &DetectionSummary) {
        for note in &summary.notes {
            self.emit_log(
                LogLevel::Info,
                MessageId::ChipDetectionNote,
                Params::new()
                    .with_text("mode", mode)
                    .with_text("note", note.code()),
            );
        }
    }

    fn handle_auto_detection(&mut self, detected: AutoDetection, mode: &str, auto_select: bool) {
        for probe in &detected.probes {
            let probe_summary = summary_from_detection(probe.clone());
            self.emit_detection_candidate(mode, &probe_summary);
        }
        let summary = summary_from_detection(detected.primary);
        self.emit_detection_notes(mode, &summary);
        let outcome_message = match summary.outcome {
            DetectionOutcome::UniqueMatch => MessageId::ChipDetectionUniqueMatch,
            DetectionOutcome::MultipleCandidates => MessageId::ChipDetectionMultipleCandidates,
            DetectionOutcome::NoMatch | DetectionOutcome::NoChip => MessageId::ChipDetectionNoMatch,
        };
        let mut params = Params::new().with_text("mode", mode);
        if summary.outcome == DetectionOutcome::UniqueMatch
            && let Some(candidate) = summary.candidates.first()
        {
            params = params
                .with_text("chip", candidate.name.clone())
                .with_text("chip_family", candidate.family.label())
                .with_text("chip_voltage", candidate.voltage.label())
                .with_u64("chip_size_bytes", candidate.size_bytes)
                .with_u64("chip_aliases", candidate.aliases.len() as u64);
            if candidate.aliases.len() == 1 {
                params = params.with_text("chip_alias", candidate.aliases[0].clone());
            }
        }
        if summary.outcome == DetectionOutcome::MultipleCandidates {
            params = params.with_u64("candidate_count", summary.candidates.len() as u64);
        }
        self.emit_log(LogLevel::Info, outcome_message, params);
        self.finish_detection(summary, auto_select);
    }

    pub(crate) fn finish_detection(&mut self, summary: DetectionSummary, auto_select: bool) {
        self.revoke_tokens(TokenInvalidationReason::ChipChanged);
        // XTW-5 detection can move Auto to another physical channel or update
        // the available-channel mask. Keep the engine slot and UI cache aligned
        // with the hardware state observed by the probe.
        if let Some(state) = self
            .session
            .as_ref()
            .and_then(|session| session.programmer.spi_channel_state())
        {
            let active = state.active.min(1);
            if active != self.active_channel {
                self.switch_channel_context(active);
            }
        }
        self.last_detection = Some(summary.clone());
        let channel = self.event_channel();
        self.emit(Event::Detection {
            channel,
            summary: summary.clone(),
        });
        if self.session_channel_capable() {
            let binding = self.channel_binding();
            self.emit(Event::SpiChannelApplied { binding, ok: true });
        }
        self.clear_indeterminate_after_redetect();
        if auto_select
            && summary.outcome == DetectionOutcome::UniqueMatch
            && let Some(candidate) = summary.candidates.first()
        {
            let chip_id = candidate.id;
            if let Some(chip) = self.db.as_ref().and_then(|db| db.get(chip_id)).cloned() {
                let source = ChipSelectionSource::Detected {
                    family: summary.family,
                    id: summary.id.clone(),
                };
                self.apply_selected_chip(chip, source);
            }
        }
    }

    pub(crate) fn clear_indeterminate_after_redetect(&mut self) {
        let Some(previous) = self.indeterminate.take() else {
            return;
        };
        self.emit(Event::IndeterminateChanged { state: None });
        let mut params = Params::new()
            .with_text("mutation", previous.operation.as_str())
            .with_u64("channel", u64::from(previous.channel));
        if let Some(range) = previous.affected_range() {
            params = params.with_range("range", range);
        }
        self.emit_log(LogLevel::Info, MessageId::IndeterminateStateCleared, params);
    }

    pub(crate) fn cmd_probe_i2c(&mut self) {
        if self.session.is_none() {
            self.emit_error(missing_session_error(MessageId::I2cProbeFailed));
            return;
        }
        let result = self
            .session
            .as_mut()
            .expect("session checked")
            .programmer
            .probe_i2c();
        match result {
            Ok(addresses) => {
                let message_id = if addresses.is_empty() {
                    MessageId::I2cNoDevicesFound
                } else {
                    MessageId::I2cDevicesFound
                };
                self.emit_log(
                    LogLevel::Info,
                    message_id,
                    Params::new().with_uint_list(
                        "addresses",
                        addresses.iter().map(|a| u64::from(*a)).collect(),
                    ),
                );
                // A fresh probe that sees the selected I2C EEPROM counts as
                // re-detection for clearing an interrupted-mutation state.
                if self
                    .chip
                    .as_ref()
                    .is_some_and(|chip| chip.family == ChipFamily::I2cEeprom)
                    && addresses.contains(&0x50)
                {
                    self.clear_indeterminate_after_redetect();
                }
                self.emit(Event::I2cProbe { addresses });
            }
            Err(err) => {
                let error = EngineError::from_core(MessageId::I2cProbeFailed, Params::new(), &err);
                self.emit_error(error);
            }
        }
    }

    pub(crate) fn cmd_set_spi_speed(&mut self, speed: SpiSpeed) {
        let params = Params::new()
            .with_text("speed", speed.label())
            .with_u64("speed_code", u64::from(speed.code()));
        let result = match self.session.as_mut() {
            None => Err(missing_session_error(MessageId::SpiSpeedChangeFailed)),
            Some(session) if !session.programmer.supports_spi_speed() => Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::SpiSpeedChangeFailed,
            )
            .with_params(params.clone())
            .with_detail("programmer does not support SPI speed control")),
            Some(session) => session.programmer.set_spi_speed(speed).map_err(|err| {
                EngineError::from_core(MessageId::SpiSpeedChangeFailed, params.clone(), &err)
            }),
        };
        match result {
            Ok(()) => {
                self.settings.spi_speed = speed;
                self.revoke_tokens(TokenInvalidationReason::SettingsChanged);
                self.emit_log(LogLevel::Info, MessageId::SpiSpeedChanged, params);
                self.emit(Event::SpiSpeedApplied { speed, ok: true });
            }
            Err(error) => {
                self.emit_error(error);
                self.emit(Event::SpiSpeedApplied { speed, ok: false });
            }
        }
    }

    pub(crate) fn cmd_set_spi_channel(&mut self, setting: SpiChannelSetting) {
        let params = Params::new().with_channel("setting", setting);
        let result = match self.session.as_mut() {
            None => Err(missing_session_error(MessageId::SpiChannelChangeFailed)),
            Some(session) if !session.programmer.supports_spi_channel_selection() => Err(
                EngineError::new(ErrorCode::Unsupported, MessageId::SpiChannelChangeFailed)
                    .with_params(params.clone())
                    .with_detail("programmer does not support SPI channel selection"),
            ),
            Some(session) => session.programmer.set_spi_channel(setting).map_err(|err| {
                EngineError::from_core(MessageId::SpiChannelChangeFailed, params.clone(), &err)
            }),
        };
        match result {
            Ok(()) => {
                let binding = self.channel_binding();
                let switched = if binding.capable {
                    self.switch_channel_context(binding.resolved)
                } else {
                    false
                };
                if binding.capable && !binding.boost_capable {
                    self.settings.write_boost = false;
                    self.settings.read_boost = false;
                }
                self.revoke_tokens(TokenInvalidationReason::DeviceConfigChanged);
                let log_params = Params::new()
                    .with_channel("setting", setting)
                    .with_u64("active_channel", u64::from(binding.resolved))
                    .with_bool("channel0_present", binding.available[0])
                    .with_bool("channel1_present", binding.available[1])
                    .with_bool("boost_capable", binding.boost_capable);
                self.emit_log(LogLevel::Info, MessageId::SpiChannelChanged, log_params);
                if switched {
                    let channel = binding.active.unwrap_or(binding.resolved);
                    match &self.chip {
                        Some(chip) => self.emit_log(
                            LogLevel::Info,
                            MessageId::SpiChannelChipLoaded,
                            Params::new()
                                .with_u64("channel", u64::from(channel))
                                .with_text("chip", chip.name.clone()),
                        ),
                        None => self.emit_log(
                            LogLevel::Info,
                            MessageId::SpiChannelNoChip,
                            Params::new().with_u64("channel", u64::from(channel)),
                        ),
                    }
                }
                if let SpiChannelSetting::Fixed(channel) = setting
                    && !binding.available[usize::from(channel.min(1))]
                {
                    self.emit_log(
                        LogLevel::Info,
                        MessageId::SpiChannelPresenceHint,
                        Params::new().with_u64("channel", u64::from(channel)),
                    );
                }
                if !binding.boost_capable {
                    self.emit_log(
                        LogLevel::Info,
                        MessageId::SpiChannelBoostDisabled,
                        Params::new().with_u64(
                            "channel",
                            u64::from(binding.active.unwrap_or(binding.resolved)),
                        ),
                    );
                }
                self.emit(Event::SpiChannelApplied {
                    binding: binding.clone(),
                    ok: true,
                });
                if switched {
                    let channel = self.event_channel();
                    match self.chip.clone() {
                        Some(chip) => self.emit(Event::ChipSelected {
                            channel,
                            chip: ChipRow::from_chip(&chip),
                            source: self.selection_source.clone(),
                        }),
                        None => self.emit(Event::ChipSelectionCleared { channel }),
                    }
                    if self.buffers.is_some() {
                        self.emit_buffer_snapshot();
                    }
                }
            }
            Err(error) => {
                self.emit_error(error);
                let binding = self.channel_binding();
                self.emit(Event::SpiChannelApplied { binding, ok: false });
            }
        }
    }

    pub(crate) fn cmd_set_spi_vcc(&mut self, vcc: Option<SpiVcc>) {
        let vcc_text = vcc.map_or("auto", SpiVcc::label);
        let chip = self.chip.clone();
        let params = Params::new()
            .with_text("vcc", vcc_text)
            .with_bool("automatic", vcc.is_none())
            .with_bool("chip_selected", chip.is_some());
        let result = match self.session.as_mut() {
            None => Err(missing_session_error(MessageId::SpiVccChangeFailed)),
            Some(session) if !session.programmer.supports_vcc_override() => Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::SpiVccChangeFailed,
            )
            .with_params(params.clone())
            .with_detail("programmer does not support SPI VCC override")),
            Some(session) => session
                .programmer
                .set_vcc_override(chip.as_ref(), vcc)
                .map_err(|err| {
                    EngineError::from_core(MessageId::SpiVccChangeFailed, params.clone(), &err)
                }),
        };
        match result {
            Ok(()) => {
                self.settings.vcc_override = vcc;
                self.revoke_tokens(TokenInvalidationReason::SettingsChanged);
                self.emit_log(LogLevel::Info, MessageId::SpiVccChanged, params);
                self.emit(Event::SpiVccApplied { vcc, ok: true });
            }
            Err(error) => {
                self.emit_error(error);
                self.emit(Event::SpiVccApplied { vcc, ok: false });
            }
        }
    }

    pub(crate) fn cmd_set_write_boost(&mut self, enabled: bool) {
        let params = Params::new().with_bool("enabled", enabled);
        let result = match self.session.as_mut() {
            None => Err(missing_session_error(MessageId::SpiWriteBoostChangeFailed)),
            Some(session) if !session.programmer.supports_write_boost() => Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::SpiWriteBoostChangeFailed,
            )
            .with_params(params.clone())
            .with_detail("programmer does not support write boost")),
            Some(session) => {
                if enabled
                    && let Some(state) = session.programmer.spi_channel_state()
                    && !state.boost_capable
                {
                    Err(EngineError::new(
                        ErrorCode::Unsupported,
                        MessageId::SpiWriteBoostChangeFailed,
                    )
                    .with_params(
                        params
                            .clone()
                            .with_u64("active_channel", u64::from(state.active)),
                    )
                    .with_detail("write boost is only available on channel 0 (SPI1)"))
                } else {
                    session.programmer.set_write_boost(enabled).map_err(|err| {
                        EngineError::from_core(
                            MessageId::SpiWriteBoostChangeFailed,
                            params.clone(),
                            &err,
                        )
                    })
                }
            }
        };
        match result {
            Ok(()) => {
                self.settings.write_boost = enabled;
                self.revoke_tokens(TokenInvalidationReason::SettingsChanged);
                self.emit_log(LogLevel::Info, MessageId::SpiWriteBoostChanged, params);
                self.emit(Event::SpiWriteBoostApplied { enabled, ok: true });
            }
            Err(error) => {
                self.emit_error(error);
                self.emit(Event::SpiWriteBoostApplied { enabled, ok: false });
            }
        }
    }

    pub(crate) fn cmd_set_read_boost(&mut self, enabled: bool) {
        let params = Params::new().with_bool("enabled", enabled);
        let result = match self.session.as_mut() {
            None => Err(missing_session_error(MessageId::SpiReadBoostChangeFailed)),
            Some(session) if !session.programmer.supports_read_boost() => Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::SpiReadBoostChangeFailed,
            )
            .with_params(params.clone())
            .with_detail("programmer does not support read boost")),
            Some(session) => {
                if enabled
                    && let Some(state) = session.programmer.spi_channel_state()
                    && !state.boost_capable
                {
                    Err(EngineError::new(
                        ErrorCode::Unsupported,
                        MessageId::SpiReadBoostChangeFailed,
                    )
                    .with_params(
                        params
                            .clone()
                            .with_u64("active_channel", u64::from(state.active)),
                    )
                    .with_detail("read boost is only available on channel 0 (SPI1)"))
                } else {
                    session.programmer.set_read_boost(enabled).map_err(|err| {
                        EngineError::from_core(
                            MessageId::SpiReadBoostChangeFailed,
                            params.clone(),
                            &err,
                        )
                    })
                }
            }
        };
        match result {
            Ok(()) => {
                self.settings.read_boost = enabled;
                self.revoke_tokens(TokenInvalidationReason::SettingsChanged);
                self.emit_log(LogLevel::Info, MessageId::SpiReadBoostChanged, params);
                self.emit(Event::SpiReadBoostApplied { enabled, ok: true });
            }
            Err(error) => {
                self.emit_error(error);
                self.emit(Event::SpiReadBoostApplied { enabled, ok: false });
            }
        }
    }

    pub(crate) fn cmd_train_spi(&mut self) {
        if self.session.is_none() {
            self.emit_error(missing_session_error(MessageId::SpiTrainingFailed));
            return;
        }
        let Some(chip) = self.chip.clone() else {
            self.emit_error(missing_chip_error(MessageId::SpiTrainingFailed));
            return;
        };
        if !self
            .session
            .as_ref()
            .is_some_and(|session| session.programmer.supports_spi_training())
        {
            let error = EngineError::new(ErrorCode::Unsupported, MessageId::SpiTrainingFailed)
                .with_detail("programmer does not support SPI speed training");
            self.emit_error(error);
            return;
        }
        if let Err(error) = self.begin_operation(OperationId::SpiTrain) {
            self.emit_error(error);
            return;
        }
        let mut progress = progress_callback(self.events.clone(), OperationId::SpiTrain, &chip);
        let mut training_logs = Vec::new();
        let started = Instant::now();
        let result = {
            let session = self.session.as_mut().expect("session checked");
            session.programmer.train_spi_speed(
                &chip,
                &mut |line| training_logs.push(line),
                &mut progress,
            )
        };
        for line in training_logs {
            self.emit_log(
                LogLevel::Info,
                MessageId::SpiTrainingLog,
                Params::new().with_text("line", line),
            );
        }
        self.clear_cancel();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(outcome) => {
                self.settings.spi_speed = outcome.best_speed;
                self.settings.read_boost = outcome.best_read_boost;
                self.revoke_tokens(TokenInvalidationReason::SettingsChanged);
                let attempts: Vec<SpiTrainingAttemptSummary> = outcome
                    .attempts
                    .iter()
                    .map(|attempt| SpiTrainingAttemptSummary {
                        speed: attempt.speed,
                        read_boost: attempt.read_boost,
                        passed: attempt.passed,
                        matched_reads: attempt.matched_reads,
                        total_reads: attempt.total_reads,
                        technical_error: attempt.error.clone(),
                    })
                    .collect();
                self.emit_log(
                    LogLevel::Info,
                    MessageId::SpiTrainingFinished,
                    Params::new()
                        .with_text("speed", outcome.best_speed.label())
                        .with_bool("read_boost", outcome.best_read_boost)
                        .with_u64("attempts", attempts.len() as u64),
                );
                self.emit(Event::SpiTrainingFinished {
                    speed: outcome.best_speed,
                    read_boost: outcome.best_read_boost,
                    reference_offset: outcome.reference_offset,
                    reference_len: outcome.reference_len,
                    reference_crc32: outcome.reference_crc32,
                    attempts,
                });
                let result = OperationResult {
                    operation: OperationId::SpiTrain,
                    channel: self.event_channel(),
                    simulator: self.is_simulator(),
                    ok: true,
                    summary: None,
                    error: None,
                    elapsed_ms,
                    has_backup: false,
                    rate_bytes_per_sec: None,
                };
                self.emit(Event::OperationFinished(result));
            }
            Err(err) => {
                let error = EngineError::from_core(
                    MessageId::SpiTrainingFailed,
                    Params::new().with_u64("elapsed_ms", elapsed_ms),
                    &err,
                );
                self.emit(Event::OperationFinished(OperationResult {
                    operation: OperationId::SpiTrain,
                    channel: self.event_channel(),
                    simulator: self.is_simulator(),
                    ok: false,
                    summary: None,
                    error: Some(error.clone()),
                    elapsed_ms,
                    has_backup: false,
                    rate_bytes_per_sec: None,
                }));
                self.emit_error(error);
            }
        }
    }

    pub(crate) fn cmd_flash_firmware(&mut self, path: &Path) {
        let validation = match self.session.as_ref() {
            None => Err(EngineError::new(
                ErrorCode::DeviceNotFound,
                MessageId::FirmwareUpdateFailed,
            )
            .with_params(Params::new().with_text("path", path.display().to_string()))
            .with_detail("no programmer session is open")),
            Some(session) if session.simulator || session.backend != Some(DriverBackend::Xtw5) => {
                Err(Self::firmware_wrong_device_error(path, session))
            }
            Some(session) => Ok(session.profile_id.clone()),
        };
        match validation {
            Ok(profile_id) => self.execute_flash_firmware(path, &profile_id),
            Err(error) => self.emit_firmware_failure(path, error, 0, false),
        }
    }

    /// BOOT recovery flash: works without an open session as long as the
    /// selected interface is XTW-5 and the target is a real device.
    pub(crate) fn cmd_flash_firmware_boot(&mut self, path: &Path, profile_id: &str) {
        let validation = match self.session.as_ref() {
            Some(session) if session.simulator || session.backend != Some(DriverBackend::Xtw5) => {
                Err(Self::firmware_wrong_device_error(path, session))
            }
            Some(session) => Ok(session.profile_id.clone()),
            None => {
                let pid = if profile_id.trim().is_empty() {
                    "xtw5"
                } else {
                    profile_id.trim()
                };
                if omniprog_transport::XTW5_PROFILES
                    .iter()
                    .any(|p| p.id == pid)
                {
                    Ok(pid.to_string())
                } else {
                    Err(
                        EngineError::new(ErrorCode::Unsupported, MessageId::FirmwareUpdateFailed)
                            .with_params(
                                Params::new()
                                    .with_text("path", path.display().to_string())
                                    .with_text("profile", pid),
                            )
                            .with_detail("firmware update requires the XTW-5 interface"),
                    )
                }
            }
        };
        match validation {
            Ok(profile_id) => self.execute_flash_firmware(path, &profile_id),
            Err(error) => self.emit_firmware_failure(path, error, 0, false),
        }
    }

    fn firmware_wrong_device_error(path: &Path, session: &SessionState) -> EngineError {
        let mut params = Params::new()
            .with_text("path", path.display().to_string())
            .with_bool("simulator", session.simulator)
            .with_text("programmer_id", session.identity.programmer_id.clone());
        if let Some(backend) = session.backend {
            params = params.with_text("backend", backend.id());
        }
        EngineError::new(ErrorCode::Unsupported, MessageId::FirmwareUpdateFailed)
            .with_params(params)
            .with_detail("firmware update requires a real XTW-5 session")
    }

    fn execute_flash_firmware(&mut self, path: &Path, profile_id: &str) {
        // Release the current handle before the raw BOOT flow opens the
        // interface itself. This deliberately does not emit a user-visible
        // Disconnected event yet; the reconnect or flash failure reports it.
        self.clear_session_for_disconnect(TokenInvalidationReason::SessionChanged);
        self.emit(Event::OperationStarted {
            operation: OperationId::FirmwareUpdate,
            channel: self.event_channel(),
        });
        let started = Instant::now();
        let events = self.events.clone();
        let mut on_progress = move |progress: FirmwareFlashProgress| {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let rate = if elapsed_ms > 0 && progress.done > 0 {
                Some((progress.done as f64 * 1024.0 * 1000.0) / elapsed_ms as f64)
            } else {
                None
            };
            let eta_ms = match progress.phase {
                FirmwareFlashPhase::Writing => {
                    if progress.done >= progress.total {
                        Some(0)
                    } else if progress.done > 0 && elapsed_ms > 0 {
                        let remaining = (progress.total - progress.done) as f64;
                        Some((remaining * elapsed_ms as f64 / progress.done as f64).round() as u64)
                    } else {
                        None
                    }
                }
                FirmwareFlashPhase::Verifying | FirmwareFlashPhase::WaitingForDevice => Some(0),
            };
            let phase = match progress.phase {
                FirmwareFlashPhase::Writing => Phase::Programming,
                FirmwareFlashPhase::Verifying => Phase::Verifying,
                FirmwareFlashPhase::WaitingForDevice => Phase::Polling,
            };
            let _ = events.send(Event::Progress(OperationProgress {
                operation: OperationId::FirmwareUpdate,
                phase,
                done: progress.done,
                total: progress.total,
                message: None,
                elapsed_ms,
                eta_ms,
                rate_bytes_per_sec: rate,
                offset: None,
                segment: None,
                chip_size: 0,
            }));
        };
        let result = omniprog_transport::flash_firmware_file(path, &mut on_progress);
        let elapsed_ms = started.elapsed().as_millis() as u64;

        match result {
            Ok(firmware) => {
                self.last_backend = Some(DriverBackend::Xtw5);
                match self
                    .provider
                    .open_real(DriverBackend::Xtw5, None, profile_id)
                {
                    Ok(programmer) => {
                        self.install_real_session(
                            DriverBackend::Xtw5,
                            profile_id.to_string(),
                            programmer,
                        );
                        self.emit_log(
                            LogLevel::Info,
                            MessageId::FirmwareUpdated,
                            Params::new()
                                .with_text("path", path.display().to_string())
                                .with_text("firmware", firmware.clone())
                                .with_u64("elapsed_ms", elapsed_ms)
                                .with_bool("reconnected", true),
                        );
                        self.emit(Event::OperationFinished(OperationResult {
                            operation: OperationId::FirmwareUpdate,
                            channel: self.event_channel(),
                            simulator: self.is_simulator(),
                            ok: true,
                            summary: None,
                            error: None,
                            elapsed_ms,
                            has_backup: false,
                            rate_bytes_per_sec: None,
                        }));
                        self.emit(Event::FirmwareUpdated {
                            ok: true,
                            firmware: Some(firmware),
                            path: path.to_path_buf(),
                            error: None,
                            elapsed_ms,
                            reconnected: true,
                        });
                    }
                    Err(error) => {
                        let detail = error
                            .detail
                            .clone()
                            .unwrap_or_else(|| error.message_id.as_str().to_string());
                        self.emit_log_with_detail(
                            LogLevel::Warning,
                            MessageId::FirmwareUpdated,
                            Params::new()
                                .with_text("path", path.display().to_string())
                                .with_text("firmware", firmware.clone())
                                .with_u64("elapsed_ms", elapsed_ms)
                                .with_bool("reconnected", false),
                            Some(detail),
                        );
                        self.emit(Event::Disconnected {
                            reason: DisconnectReason::ConnectionFailed,
                        });
                        self.emit(Event::OperationFinished(OperationResult {
                            operation: OperationId::FirmwareUpdate,
                            channel: self.event_channel(),
                            simulator: self.is_simulator(),
                            ok: true,
                            summary: None,
                            error: None,
                            elapsed_ms,
                            has_backup: false,
                            rate_bytes_per_sec: None,
                        }));
                        self.emit(Event::FirmwareUpdated {
                            ok: true,
                            firmware: Some(firmware),
                            path: path.to_path_buf(),
                            error: Some(error),
                            elapsed_ms,
                            reconnected: false,
                        });
                    }
                }
            }
            Err(err) => {
                let params = Params::new()
                    .with_text("path", path.display().to_string())
                    .with_u64("elapsed_ms", elapsed_ms)
                    .with_bool("simulator", self.is_simulator());
                let error = EngineError::from_core(MessageId::FirmwareUpdateFailed, params, &err);
                self.emit_firmware_failure(path, error, elapsed_ms, true);
            }
        }
    }

    fn emit_firmware_failure(
        &mut self,
        path: &Path,
        error: EngineError,
        elapsed_ms: u64,
        disconnected: bool,
    ) {
        self.emit_log_with_detail(
            LogLevel::Error,
            MessageId::FirmwareUpdateFailed,
            error.params.clone(),
            error.detail.clone(),
        );
        if disconnected {
            self.emit(Event::Disconnected {
                reason: DisconnectReason::ConnectionFailed,
            });
        }
        self.emit(Event::OperationFinished(OperationResult {
            operation: OperationId::FirmwareUpdate,
            channel: self.event_channel(),
            simulator: self.is_simulator(),
            ok: false,
            summary: None,
            error: Some(error.clone()),
            elapsed_ms,
            has_backup: false,
            rate_bytes_per_sec: None,
        }));
        self.emit(Event::FirmwareUpdated {
            ok: false,
            firmware: None,
            path: path.to_path_buf(),
            error: Some(error),
            elapsed_ms,
            reconnected: false,
        });
    }
}

/// Identity reported by an explicit simulator profile. The actual in-memory
/// programmer still performs every operation; only the reported identity and
/// policy change so mock mode matches the hardware model it represents.
pub(crate) fn mock_profile_info(
    profile: MockProfile,
    actual: &ProgrammerInfo,
) -> (ProgrammerInfo, String) {
    match profile {
        MockProfile::Generic => (actual.clone(), "generic".into()),
        MockProfile::Xtw5f => (
            ProgrammerInfo {
                id: "xtw5".into(),
                name: "XTW-5".into(),
                detail: format!(
                    "XTW-5 via {} · 固件 XTW5F-1.2.3 · 型号 XTW-5F · 序列号 SIM-XTW5F-0001",
                    omniprog_transport::usb_stack_label()
                ),
                capabilities: actual.capabilities,
            },
            "xtw5_sim".into(),
        ),
        MockProfile::Ch341a => (
            ProgrammerInfo {
                id: "ch341a".into(),
                name: "CH341A 3.3V".into(),
                detail: "CH341A 3.3V · simulated profile ch341a_3v3".into(),
                capabilities: actual.capabilities,
            },
            "ch341a_3v3".into(),
        ),
    }
}

pub(crate) fn capability_flags(
    programmer: &mut ProgrammerSession,
    info: &ProgrammerInfo,
) -> CapabilityFlags {
    let caps: ProgrammerCapabilities = info.capabilities;
    CapabilityFlags {
        spi: caps.spi,
        i2c: caps.i2c,
        microwire: caps.microwire,
        spi_speed: programmer.supports_spi_speed(),
        spi_channel_selection: programmer.supports_spi_channel_selection(),
        write_boost: programmer.supports_write_boost(),
        read_boost: programmer.supports_read_boost(),
        vcc_override: programmer.supports_vcc_override(),
        spi_training: programmer.supports_spi_training(),
        fast_verify: programmer.supports_fast_verify(),
        fast_blank_check: programmer.programmer_mut().supports_fast_blank_check(),
        memory_ops: programmer.supports_memory_ops(),
    }
}

fn summary_from_detection(detection: DetectionResult) -> DetectionSummary {
    let candidates = detection
        .candidates
        .iter()
        .map(ChipRow::from_chip)
        .collect();
    let notes = detection
        .notes
        .into_iter()
        .map(|note| DetectionNote::from_legacy(&note))
        .collect();
    DetectionSummary::from_parts(detection.family, detection.id, candidates).with_notes(notes)
}

pub(crate) fn detection_log_params(
    family: ChipFamily,
    id: Option<&[u8]>,
    candidate_count: usize,
    outcome: Option<&str>,
) -> Params {
    let mut params = Params::new()
        .with_text("family", family.label())
        .with_u64("candidate_count", candidate_count as u64);
    if let Some(id) = id {
        params = params.with_bytes("id", id.to_vec());
    }
    if let Some(outcome) = outcome {
        params = params.with_text("outcome", outcome);
    }
    params
}
