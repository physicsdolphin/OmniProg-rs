// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::event::{
    BufferDiffSummary, BufferResetReason, PlanPreviewEvent, PlanSummary, PreparedOperation,
    SecurityRegisterTarget, SecurityRegisterView,
};
use crate::message::{MessageId, Params};
use crate::token::{BindingMismatch, CopyBinding, OperationToken, TokenBinding, validate_binding};
use crate::types::{
    ChipFingerprint, DetectedIdentity, EraseRequest, IndeterminateCause, IndeterminateScope,
    MutationKind, MutationRequest, WriteRequest,
};
use omniprog_core::bus::SpiChannelSetting;
use omniprog_core::control::{Phase, Progress};
use omniprog_core::error::Error as CoreError;
use omniprog_core::model::{ChipFamily, ChipGeometry};
use omniprog_core::operation::{DifferentialMode, OperationOptions, OperationReport, WriteMode};
use omniprog_core::plan::{PlanMode, PlanPreview};
use omniprog_core::range::ByteRange;
use omniprog_core::security::security_register_profile;
use std::sync::Arc;
use std::time::Instant;

struct PreparedInternal {
    prepared: PreparedOperation,
    binding: TokenBinding,
}

struct RequestDetails {
    range: Option<ByteRange>,
    plan: Option<PlanSummary>,
    buffer_diff: Option<BufferDiffSummary>,
    security_register: Option<SecurityRegisterTarget>,
    source_chip: Option<ChipRow>,
}

impl Worker {
    pub(crate) fn cmd_prepare(&mut self, request: MutationRequest) {
        match self.prepare_mutation(&request) {
            Ok(internal) => {
                let token = internal.prepared.token;
                let kind = internal.prepared.mutation;
                let simulator = internal.prepared.simulator;
                let range = internal.prepared.range;
                self.pending_tokens.insert(
                    token.id(),
                    PendingToken {
                        request,
                        binding: internal.binding,
                    },
                );
                let mut params = mutation_params(kind, simulator).with_u64("token_id", token.id());
                if let Some(range) = range {
                    params = params.with_range("range", range);
                }
                self.emit_log(LogLevel::Info, MessageId::MutationPrepared, params);
                self.emit_log(
                    LogLevel::Info,
                    MessageId::TokenIssued,
                    Params::new()
                        .with_u64("token_id", token.id())
                        .with_text("mutation", kind.as_str()),
                );
                self.emit(Event::Prepared(Box::new(internal.prepared)));
            }
            Err(error) => self.emit_error(error),
        }
    }

    /// Read-only plan/diff preview for confirmation dialogs. Shares the
    /// request-specific validation of `Prepare` but never re-detects hardware
    /// or issues an operation token.
    pub(crate) fn cmd_preview_plan(&mut self, request: MutationRequest) {
        let kind = request.kind();
        let simulator = self.is_simulator();
        let base_params = mutation_params(kind, simulator);
        let Some(chip) = self.chip.clone() else {
            self.emit_error(
                EngineError::new(ErrorCode::NotFound, MessageId::MutationBlockedNoChip)
                    .with_params(base_params)
                    .with_detail("no chip model is selected"),
            );
            return;
        };
        let (preserve_outside, verify, differential, skip_blank) = match &request {
            MutationRequest::Write(write) => {
                (true, write.verify, write.differential, write.skip_blank)
            }
            MutationRequest::Erase(erase) => (erase.preserve_outside, erase.verify, false, false),
            _ => {
                self.emit_error(
                    EngineError::new(
                        ErrorCode::Unsupported,
                        MessageId::MutationBlockedUnsupported,
                    )
                    .with_params(base_params.clone().with_text("mutation", kind.as_str()))
                    .with_detail("plan preview is only available for write and erase"),
                );
                return;
            }
        };
        let chip_params = base_params.clone().with_text("chip", chip.name.clone());
        match self.prepare_request_details(&chip, &request, &chip_params) {
            Ok(details) => {
                self.emit(Event::PlanPreview(PlanPreviewEvent {
                    kind,
                    request,
                    plan: details.plan,
                    buffer_diff: details.buffer_diff,
                    range: details.range,
                    preserve_outside,
                    verify,
                    differential,
                    skip_blank,
                }));
            }
            Err(error) => self.emit_error(error),
        }
    }

    fn prepare_mutation(
        &mut self,
        request: &MutationRequest,
    ) -> Result<PreparedInternal, EngineError> {
        let kind = request.kind();
        let simulator = self.is_simulator();
        let base_params = mutation_params(kind, simulator);
        let Some((identity, policy)) = self
            .session
            .as_ref()
            .map(|session| (session.identity.clone(), session.policy.clone()))
        else {
            return Err(blocked_no_session(&base_params));
        };
        // 1. Device/transport policy is enforced before any hardware action.
        if let Some(reason) = policy.read_only_reason() {
            let mut params = base_params.merge(reason.params());
            params = params.with_text("programmer_id", identity.programmer_id.clone());
            return Err(EngineError::new(
                ErrorCode::WriteProtected,
                MessageId::MutationBlockedReadOnly,
            )
            .with_params(params)
            .with_detail(
                reason
                    .detail
                    .clone()
                    .unwrap_or_else(|| "device policy is read-only".into()),
            ));
        }
        // 2. A previous interrupted mutation blocks automatic retry until a
        //    successful re-detection clears it.
        if let Some(previous) = self.indeterminate.clone() {
            let mut params = base_params
                .with_text("previous_mutation", previous.operation.as_str())
                .with_u64("channel", u64::from(previous.channel))
                .with_text("cause", cause_str(previous.cause))
                .with_message_id("previous_error", previous.error_message_id);
            if let Some(range) = previous.affected_range() {
                params = params.with_range("range", range);
            }
            return Err(EngineError::new(
                ErrorCode::PartialState,
                MessageId::MutationBlockedIndeterminate,
            )
            .with_params(params)
            .with_detail(
                "chip state is indeterminate; re-detect the chip before preparing a mutation",
            ));
        }
        // Copy-to-second-chip uses two channel slots instead of the single
        // active-channel chip, so it has its own validation path.
        if let MutationRequest::CopyToSecondChip {
            source_channel,
            destination_channel,
            verify,
        } = request
        {
            return self.prepare_copy_mutation(
                request,
                *source_channel,
                *destination_channel,
                *verify,
                &base_params,
            );
        }
        // 3. Selected chip must exist and be writable.
        let Some(chip) = self.chip.clone() else {
            return Err(
                EngineError::new(ErrorCode::NotFound, MessageId::MutationBlockedNoChip)
                    .with_params(base_params)
                    .with_detail("no chip model is selected"),
            );
        };
        let chip_params = base_params.clone().with_text("chip", chip.name.clone());
        if !chip.writable || !chip.is_supported() {
            return Err(EngineError::new(
                ErrorCode::WriteProtected,
                MessageId::MutationBlockedChipNotWritable,
            )
            .with_params(chip_params)
            .with_detail("selected chip is not writable or its geometry is unsupported"));
        }
        // 4. Dual-channel programmers require an explicit resolved channel.
        let channel = self.channel_binding();
        validate_channel_for_mutation(&channel, &chip_params)?;
        // 5. Request-specific validation and confirmation data.
        let details = self.prepare_request_details(&chip, request, &chip_params)?;
        // 6. Re-detect the chip before any mutation can be prepared.
        let detected = self.redetect_for_mutation(&chip, &chip_params)?;
        // 7. Bind the token to every precondition.
        let binding = self.build_binding(request, &detected)?;
        let token_id = self.next_token_id;
        self.next_token_id = self.next_token_id.wrapping_add(1).max(1);
        let token = OperationToken::new(token_id);
        let prepared = PreparedOperation {
            token,
            mutation: kind,
            request: request.clone(),
            simulator,
            device: identity,
            policy,
            channel,
            chip: ChipRow::from_chip(&chip),
            chip_fingerprint: ChipFingerprint::from(&chip),
            detected,
            source_chip: details.source_chip,
            range: details.range,
            settings: self.settings,
            buffer_revision: binding.buffer_revision,
            plan: details.plan,
            buffer_diff: details.buffer_diff,
            security_register: details.security_register,
        };
        Ok(PreparedInternal { prepared, binding })
    }

    fn prepare_request_details(
        &self,
        chip: &ChipSpec,
        request: &MutationRequest,
        base_params: &Params,
    ) -> Result<RequestDetails, EngineError> {
        match request {
            MutationRequest::Write(write) => {
                let WriteRequest {
                    range,
                    verify,
                    differential,
                    skip_blank,
                    fast_verify: _,
                } = write;
                let preview = PlanPreview::for_range(chip, PlanMode::Write, *range, true, *verify)
                    .map_err(|err| {
                        EngineError::from_core(
                            MessageId::MutationBlockedRangeInvalid,
                            base_params.clone().with_range("range", *range),
                            &err,
                        )
                    })?;
                let plan = Some(PlanSummary::from(&preview));
                let require_buffers = || {
                    self.buffers.as_ref().ok_or_else(|| {
                        EngineError::new(
                            ErrorCode::InvalidArgument,
                            MessageId::MutationBlockedBufferChanged,
                        )
                        .with_params(
                            base_params
                                .clone()
                                .with_message_id("reason", MessageId::BufferUnavailable),
                        )
                        .with_detail("no chip buffer is available for the write")
                    })
                };
                let buffer_diff = if *skip_blank {
                    let buffers = require_buffers()?;
                    let data = buffers
                        .write_buffer()
                        .get(range.offset, range.len as usize)
                        .map_err(|err| {
                            EngineError::from_core(
                                MessageId::MutationBlockedRangeInvalid,
                                base_params.clone().with_range("range", *range),
                                &err,
                            )
                        })?;
                    let non_ff = data.iter().filter(|byte| **byte != 0xFF).count() as u64;
                    let diff = buffers.diff(*range).ok();
                    Some(BufferDiffSummary {
                        range: *range,
                        changed_bytes: diff.as_ref().map_or(0, |diff| diff.changed_bytes),
                        changed_ranges: diff.map(|diff| diff.changed).unwrap_or_default(),
                        differential_mode: None,
                        skip_blank: true,
                        non_ff_bytes: Some(non_ff),
                        segment_count: None,
                    })
                } else if *differential {
                    let buffers = require_buffers()?;
                    match DifferentialMode::select(buffers, *range) {
                        DifferentialMode::FullRange => {
                            let pending = buffers.diff_pending(*range).map_err(|err| {
                                EngineError::from_core(
                                    MessageId::MutationBlockedRangeInvalid,
                                    base_params.clone().with_range("range", *range),
                                    &err,
                                )
                            })?;
                            Some(BufferDiffSummary {
                                range: *range,
                                changed_bytes: pending.changed_bytes,
                                changed_ranges: pending.changed,
                                differential_mode: Some(DifferentialMode::FullRange),
                                skip_blank: false,
                                non_ff_bytes: None,
                                segment_count: None,
                            })
                        }
                        DifferentialMode::Realtime => Some(BufferDiffSummary {
                            range: *range,
                            changed_bytes: 0,
                            changed_ranges: Vec::new(),
                            differential_mode: Some(DifferentialMode::Realtime),
                            skip_blank: false,
                            non_ff_bytes: None,
                            segment_count: omniprog_core::operation::differential_segments(
                                chip, *range,
                            )
                            .ok()
                            .map(|segments| segments.len() as u64),
                        }),
                    }
                } else {
                    let buffers = self.buffers.as_ref();
                    buffers
                        .and_then(|buffers| buffers.diff(*range).ok())
                        .map(|diff| BufferDiffSummary {
                            range: *range,
                            changed_bytes: diff.changed_bytes,
                            changed_ranges: diff.changed,
                            differential_mode: None,
                            skip_blank: false,
                            non_ff_bytes: None,
                            segment_count: None,
                        })
                };
                Ok(RequestDetails {
                    range: Some(*range),
                    plan,
                    buffer_diff,
                    security_register: None,
                    source_chip: None,
                })
            }
            MutationRequest::Erase(EraseRequest {
                range,
                verify,
                preserve_outside,
            }) => {
                let preview = PlanPreview::for_range(
                    chip,
                    PlanMode::Erase,
                    *range,
                    *preserve_outside,
                    *verify,
                )
                .map_err(|err| {
                    EngineError::from_core(
                        MessageId::MutationBlockedRangeInvalid,
                        base_params.clone().with_range("range", *range),
                        &err,
                    )
                })?;
                Ok(RequestDetails {
                    range: Some(*range),
                    plan: Some(PlanSummary::from(&preview)),
                    buffer_diff: None,
                    security_register: None,
                    source_chip: None,
                })
            }
            MutationRequest::WriteSecurityRegister { index, data } => {
                let target =
                    security_target_for(chip, *index, Some(data.len()), true, base_params)?;
                Ok(RequestDetails {
                    range: None,
                    plan: None,
                    buffer_diff: None,
                    security_register: Some(target),
                    source_chip: None,
                })
            }
            MutationRequest::EraseSecurityRegister { index } => {
                let target = security_target_for(chip, *index, None, false, base_params)?;
                Ok(RequestDetails {
                    range: None,
                    plan: None,
                    buffer_diff: None,
                    security_register: Some(target),
                    source_chip: None,
                })
            }
            MutationRequest::CopyToSecondChip { .. } => Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::MutationBlockedUnsupported,
            )
            .with_params(
                base_params
                    .clone()
                    .with_text("mutation", MutationKind::CopyToSecondChip.as_str()),
            )
            .with_detail("copy-to-second-chip request details are prepared by the copy path")),
            MutationRequest::RawSpi { write, read_len } => {
                let class = crate::types::classify_raw_spi(write, *read_len);
                let message = match class {
                    crate::types::OperationClass::Mutation(_) => {
                        "raw SPI mutation path is gated but not exposed in this pass"
                    }
                    crate::types::OperationClass::ReadOnly => {
                        "raw SPI read frames are not used by engine read-only verification"
                    }
                };
                Err(EngineError::new(
                    ErrorCode::Unsupported,
                    MessageId::MutationBlockedUnsupported,
                )
                .with_params(
                    base_params
                        .clone()
                        .with_text("mutation", MutationKind::RawSpi.as_str()),
                )
                .with_detail(message))
            }
            MutationRequest::OtpProgram { range, .. } => Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::MutationBlockedUnsupported,
            )
            .with_params(
                base_params
                    .clone()
                    .with_text("mutation", MutationKind::OtpProgram.as_str())
                    .with_range("range", *range),
            )
            .with_detail(
                "OTP programming is classified as a mutation but is not wired in this pass",
            )),
        }
    }

    fn prepare_copy_mutation(
        &mut self,
        request: &MutationRequest,
        source_channel: u8,
        destination_channel: u8,
        verify: bool,
        base_params: &Params,
    ) -> Result<PreparedInternal, EngineError> {
        let simulator = self.is_simulator();
        let Some((identity, policy)) = self
            .session
            .as_ref()
            .map(|session| (session.identity.clone(), session.policy.clone()))
        else {
            return Err(blocked_no_session(base_params));
        };
        let channel_params = base_params
            .clone()
            .with_u64("source_channel", u64::from(source_channel))
            .with_u64("destination_channel", u64::from(destination_channel));
        if source_channel > 1 || destination_channel > 1 {
            return Err(EngineError::new(
                ErrorCode::InvalidArgument,
                MessageId::MutationBlockedUnsupportedChannel,
            )
            .with_params(channel_params)
            .with_detail("channel index must be 0 or 1"));
        }
        if source_channel == destination_channel {
            return Err(EngineError::new(
                ErrorCode::InvalidArgument,
                MessageId::MutationBlockedUnsupportedChannel,
            )
            .with_params(channel_params)
            .with_detail("copy source and destination channels must differ"));
        }
        if !self
            .session
            .as_ref()
            .is_some_and(|session| session.programmer.supports_spi_channel_selection())
        {
            return Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::MutationBlockedUnsupportedChannel,
            )
            .with_params(
                channel_params
                    .clone()
                    .with_text("programmer_id", identity.programmer_id.clone()),
            )
            .with_detail("programmer does not support explicit SPI channel selection"));
        }
        let Some(source_chip) = self.chip_for_channel(source_channel) else {
            return Err(EngineError::new(
                ErrorCode::NotFound,
                MessageId::MutationBlockedCopySource,
            )
            .with_params(
                channel_params
                    .clone()
                    .with_u64("channel", u64::from(source_channel)),
            )
            .with_detail("no chip is selected on the source channel"));
        };
        let Some(destination_chip) = self.chip_for_channel(destination_channel) else {
            return Err(EngineError::new(
                ErrorCode::NotFound,
                MessageId::MutationBlockedCopyDestination,
            )
            .with_params(
                channel_params
                    .clone()
                    .with_u64("channel", u64::from(destination_channel)),
            )
            .with_detail("no chip is selected on the destination channel"));
        };
        let chip_params = channel_params
            .clone()
            .with_text("source_chip", source_chip.name.clone())
            .with_text("destination_chip", destination_chip.name.clone());
        if !matches!(source_chip.geometry, ChipGeometry::SpiNor { .. })
            || !matches!(destination_chip.geometry, ChipGeometry::SpiNor { .. })
        {
            return Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::MutationBlockedCopyGeometry,
            )
            .with_params(
                chip_params
                    .with_text("source_family", source_chip.family.label())
                    .with_text("destination_family", destination_chip.family.label()),
            )
            .with_detail(
                "copy-to-second-chip only supports SPI NOR source and destination chips",
            ));
        }
        if !destination_chip.writable || !destination_chip.is_supported() {
            return Err(EngineError::new(
                ErrorCode::WriteProtected,
                MessageId::MutationBlockedChipNotWritable,
            )
            .with_params(
                channel_params
                    .clone()
                    .with_text("chip", destination_chip.name.clone()),
            )
            .with_detail("copy destination chip is not writable or its geometry is unsupported"));
        }
        if source_chip.size_bytes != destination_chip.size_bytes {
            return Err(EngineError::new(
                ErrorCode::InvalidArgument,
                MessageId::MutationBlockedCopySizeMismatch,
            )
            .with_params(
                chip_params
                    .with_u64("source_size_bytes", source_chip.size_bytes)
                    .with_u64("destination_size_bytes", destination_chip.size_bytes),
            )
            .with_detail("copy requires source and destination chips to have the same capacity"));
        }
        let source_detected =
            self.redetect_for_mutation_on_channel(&source_chip, source_channel, &chip_params)?;
        let destination_detected = self.redetect_for_mutation_on_channel(
            &destination_chip,
            destination_channel,
            &chip_params,
        )?;
        let channel = self.channel_binding();
        let binding = self.build_copy_binding(
            request,
            &source_chip,
            &destination_chip,
            &source_detected,
            &destination_detected,
        )?;
        let token_id = self.next_token_id;
        self.next_token_id = self.next_token_id.wrapping_add(1).max(1);
        let token = OperationToken::new(token_id);
        let range = Some(ByteRange::new(0, destination_chip.size_bytes));
        let plan = PlanPreview::for_range(
            &destination_chip,
            PlanMode::Write,
            ByteRange::new(0, destination_chip.size_bytes),
            true,
            verify,
        )
        .ok()
        .map(|preview| PlanSummary::from(&preview));
        let prepared = PreparedOperation {
            token,
            mutation: MutationKind::CopyToSecondChip,
            request: request.clone(),
            simulator,
            device: identity,
            policy,
            channel,
            chip: ChipRow::from_chip(&destination_chip),
            chip_fingerprint: ChipFingerprint::from(&destination_chip),
            detected: destination_detected,
            source_chip: Some(ChipRow::from_chip(&source_chip)),
            range,
            settings: self.settings,
            buffer_revision: binding.buffer_revision,
            plan,
            buffer_diff: None,
            security_register: None,
        };
        Ok(PreparedInternal { prepared, binding })
    }

    pub(crate) fn chip_for_channel(&self, channel: u8) -> Option<ChipSpec> {
        let channel = channel.min(1);
        if self.active_channel.min(1) == channel {
            self.chip.clone()
        } else {
            self.channel_slots[usize::from(channel)].chip.clone()
        }
    }

    fn redetect_for_mutation(
        &mut self,
        chip: &ChipSpec,
        base_params: &Params,
    ) -> Result<DetectedIdentity, EngineError> {
        let chip_params = base_params.clone().with_text("chip", chip.name.clone());
        if self.session.is_none() {
            return Err(blocked_no_session(&chip_params));
        }
        // I2C EEPROM, Microwire and database entries without a standard ID
        // (for example SPI NAND parts documented as manual-selection only)
        // cannot be identity-checked via 0x9F. The legacy main branch still
        // allowed programming them after manual model selection; keep that
        // capability and rely on the core protocol / verify path instead of
        // adding a defensive refusal here.
        match chip.family {
            ChipFamily::I2cEeprom => {
                return Ok(DetectedIdentity {
                    family: ChipFamily::I2cEeprom,
                    id: None,
                });
            }
            ChipFamily::Microwire => {
                return Ok(DetectedIdentity {
                    family: ChipFamily::Microwire,
                    id: None,
                });
            }
            _ => {}
        }
        let Some(expected) = chip.jedec_id else {
            return Ok(DetectedIdentity {
                family: chip.family,
                id: None,
            });
        };
        let result = {
            let Some(db) = self.db.as_ref() else {
                return Err(EngineError::new(
                    ErrorCode::Database,
                    MessageId::MutationBlockedChipMismatch,
                )
                .with_params(chip_params.clone())
                .with_detail("chip database is not loaded; cannot re-detect the chip"));
            };
            let session = self.session.as_mut().expect("session checked");
            match chip.family {
                ChipFamily::SpiNor => session.programmer.detect_nor(db),
                ChipFamily::SpiNand => session.programmer.detect_nand(db),
                _ => {
                    return Err(EngineError::new(
                        ErrorCode::Unsupported,
                        MessageId::MutationBlockedChipIdentityUnverifiable,
                    )
                    .with_params(
                        chip_params
                            .clone()
                            .with_text("family", chip.family.label()),
                    )
                    .with_detail(
                        "mutation requires a chip family whose identity can be re-detected via a standard ID",
                    ));
                }
            }
        };
        let detection = result.map_err(|err| {
            EngineError::from_core(
                MessageId::MutationBlockedChipMismatch,
                chip_params.clone(),
                &err,
            )
        })?;
        let actual = match detection.id.as_deref() {
            Some(bytes) if bytes.len() == 3 => Some([bytes[0], bytes[1], bytes[2]]),
            _ => None,
        };
        match actual {
            Some(actual) if actual == expected => Ok(DetectedIdentity {
                family: detection.family,
                id: detection.id,
            }),
            other => {
                let mut params = chip_params
                    .clone()
                    .with_bytes("expected", expected.to_vec());
                if let Some(actual) = other {
                    params = params.with_bytes("actual", actual.to_vec());
                } else if let Some(id) = &detection.id {
                    params = params.with_bytes("actual", id.clone());
                }
                Err(EngineError::new(
                    ErrorCode::ChipMismatch,
                    MessageId::MutationBlockedChipMismatch,
                )
                .with_params(params)
                .with_detail("re-detected chip ID does not match the manually selected chip model"))
            }
        }
    }

    fn redetect_for_mutation_on_channel(
        &mut self,
        chip: &ChipSpec,
        channel: u8,
        base_params: &Params,
    ) -> Result<DetectedIdentity, EngineError> {
        let chip_params = base_params
            .clone()
            .with_text("chip", chip.name.clone())
            .with_u64("channel", u64::from(channel));
        let expected = chip.jedec_id.ok_or_else(|| {
            EngineError::new(
                ErrorCode::Unsupported,
                MessageId::MutationBlockedChipIdentityUnverifiable,
            )
            .with_params(chip_params.clone())
            .with_detail("selected chip has no expected JEDEC ID to verify against")
        })?;
        if !matches!(chip.family, ChipFamily::SpiNor) {
            return Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::MutationBlockedChipIdentityUnverifiable,
            )
            .with_params(chip_params.clone().with_text("family", chip.family.label()))
            .with_detail("copy requires SPI NOR chips whose identity can be re-detected"));
        }
        if self.session.is_none() {
            return Err(blocked_no_session(&chip_params));
        }
        let original_channel = self
            .session
            .as_ref()
            .and_then(|session| session.programmer.spi_channel_state());
        let boost_restorable =
            original_channel.is_some_and(|state| state.boost_capable && state.active == 0);
        let restore_read_boost = boost_restorable && self.settings.read_boost;
        let restore_write_boost = boost_restorable && self.settings.write_boost;
        let switched =
            original_channel.is_none_or(|state| state.setting != SpiChannelSetting::Fixed(channel));
        let cleared_boosts = switched && channel != 0 && boost_restorable;
        let result = {
            let Some(db) = self.db.as_ref() else {
                return Err(EngineError::new(
                    ErrorCode::Database,
                    MessageId::MutationBlockedChipMismatch,
                )
                .with_params(chip_params.clone())
                .with_detail("chip database is not loaded; cannot re-detect the chip"));
            };
            let session = self.session.as_mut().expect("session checked");
            if switched
                && let Err(err) = session
                    .programmer
                    .set_spi_channel(SpiChannelSetting::Fixed(channel))
            {
                return Err(EngineError::from_core(
                    MessageId::MutationBlockedUnsupportedChannel,
                    chip_params.clone(),
                    &err,
                ));
            }
            let detect_result = session.programmer.detect_nor(db);
            let restore_result = match original_channel {
                Some(original) => match original.setting {
                    SpiChannelSetting::Fixed(previous) => session
                        .programmer
                        .set_spi_channel(SpiChannelSetting::Fixed(previous)),
                    SpiChannelSetting::Auto => session
                        .programmer
                        .set_spi_channel(SpiChannelSetting::Fixed(original.active))
                        .and_then(|()| session.programmer.set_spi_channel(SpiChannelSetting::Auto)),
                },
                None => Ok(()),
            };
            match restore_result {
                Ok(()) => Ok(detect_result),
                Err(err) => Err(EngineError::from_core(
                    MessageId::MutationBlockedChannelChanged,
                    chip_params.clone(),
                    &err,
                )
                .with_detail("failed to restore the SPI channel selection after re-detection")),
            }
        };
        if cleared_boosts {
            self.restore_boosts_after_switch(restore_read_boost, restore_write_boost);
        }
        let result = result?;
        let detection = result.map_err(|err| {
            EngineError::from_core(
                MessageId::MutationBlockedChipMismatch,
                chip_params.clone(),
                &err,
            )
        })?;
        let actual = match detection.id.as_deref() {
            Some(bytes) if bytes.len() == 3 => Some([bytes[0], bytes[1], bytes[2]]),
            _ => None,
        };
        match actual {
            Some(actual) if actual == expected => Ok(DetectedIdentity {
                family: detection.family,
                id: detection.id,
            }),
            other => {
                let mut params = chip_params
                    .clone()
                    .with_bytes("expected", expected.to_vec());
                if let Some(actual) = other {
                    params = params.with_bytes("actual", actual.to_vec());
                } else if let Some(id) = &detection.id {
                    params = params.with_bytes("actual", id.clone());
                }
                Err(EngineError::new(
                    ErrorCode::ChipMismatch,
                    MessageId::MutationBlockedChipMismatch,
                )
                .with_params(params)
                .with_detail("re-detected chip ID does not match the selected chip model"))
            }
        }
    }

    fn restore_boosts_after_switch(&mut self, restore_read: bool, restore_write: bool) {
        let mut read_active = false;
        let mut write_active = false;
        let mut errors: Vec<(bool, CoreError)> = Vec::new();
        if let Some(session) = self.session.as_mut() {
            if restore_read && session.programmer.supports_read_boost() {
                match session.programmer.set_read_boost(true) {
                    Ok(()) => read_active = true,
                    Err(err) => {
                        errors.push((true, err));
                    }
                }
            }
            if restore_write && session.programmer.supports_write_boost() {
                match session.programmer.set_write_boost(true) {
                    Ok(()) => write_active = true,
                    Err(err) => {
                        errors.push((false, err));
                    }
                }
            }
        }
        self.settings.read_boost = read_active;
        self.settings.write_boost = write_active;
        for (is_read, err) in errors {
            let message_id = if is_read {
                MessageId::SpiReadBoostChangeFailed
            } else {
                MessageId::SpiWriteBoostChangeFailed
            };
            let params = Params::new()
                .with_bool("enabled", true)
                .with_bool("restored", false);
            let error = EngineError::from_core(message_id, params, &err);
            self.emit_log_with_detail(
                LogLevel::Warning,
                error.message_id,
                error.params,
                error.detail,
            );
        }
    }

    fn build_binding(
        &self,
        request: &MutationRequest,
        detected: &DetectedIdentity,
    ) -> Result<TokenBinding, EngineError> {
        let Some(session) = self.session.as_ref() else {
            return Err(blocked_no_session(&mutation_params(
                request.kind(),
                self.is_simulator(),
            )));
        };
        let Some(chip) = self.chip.as_ref() else {
            return Err(
                EngineError::new(ErrorCode::NotFound, MessageId::MutationBlockedNoChip)
                    .with_params(mutation_params(request.kind(), self.is_simulator())),
            );
        };
        Ok(TokenBinding {
            session_id: session.id,
            device: session.identity.clone(),
            policy: session.policy.clone(),
            channel: self.channel_binding(),
            chip: ChipFingerprint::from(chip),
            detected: detected.clone(),
            geometry: chip.geometry.clone(),
            settings: self.settings,
            range: request.range(),
            buffer_revision: self.buffers.as_ref().map(|_| self.buffer_revision),
            mutation: request.kind(),
            copy: None,
        })
    }

    fn build_copy_binding(
        &self,
        request: &MutationRequest,
        source_chip: &ChipSpec,
        destination_chip: &ChipSpec,
        source_detected: &DetectedIdentity,
        destination_detected: &DetectedIdentity,
    ) -> Result<TokenBinding, EngineError> {
        let Some(session) = self.session.as_ref() else {
            return Err(blocked_no_session(&mutation_params(
                request.kind(),
                self.is_simulator(),
            )));
        };
        let (source_channel, destination_channel) = match request {
            MutationRequest::CopyToSecondChip {
                source_channel,
                destination_channel,
                ..
            } => (*source_channel, *destination_channel),
            _ => {
                return Err(EngineError::new(
                    ErrorCode::InvalidArgument,
                    MessageId::MutationBlockedUnsupported,
                )
                .with_params(
                    mutation_params(request.kind(), self.is_simulator())
                        .with_text("mutation", request.kind().as_str()),
                )
                .with_detail("copy binding requires a copy-to-second-chip request"));
            }
        };
        Ok(TokenBinding {
            session_id: session.id,
            device: session.identity.clone(),
            policy: session.policy.clone(),
            channel: self.channel_binding(),
            chip: ChipFingerprint::from(destination_chip),
            detected: destination_detected.clone(),
            geometry: destination_chip.geometry.clone(),
            settings: self.settings,
            range: Some(ByteRange::new(0, destination_chip.size_bytes)),
            buffer_revision: None,
            mutation: MutationKind::CopyToSecondChip,
            copy: Some(CopyBinding {
                source_chip: ChipFingerprint::from(source_chip),
                source_detected: source_detected.clone(),
                source_geometry: source_chip.geometry.clone(),
                source_channel,
                destination_channel,
            }),
        })
    }

    pub(crate) fn cmd_execute(&mut self, token: OperationToken) {
        let Some(pending) = self.pending_tokens.remove(&token.id()) else {
            let reason = self.take_invalidation_reason(token.id());
            let mut params = Params::new().with_u64("token_id", token.id());
            if let Some(reason) = reason {
                params = params
                    .with_text("invalidation_reason", reason.as_str())
                    .with_message_id("invalidation_message", reason.message_id());
            } else {
                params = params.with_text("invalidation_reason", "consumed_or_unknown");
            }
            let error = EngineError::new(
                ErrorCode::InvalidArgument,
                MessageId::MutationBlockedTokenInvalid,
            )
            .with_params(params)
            .with_detail("operation token is unknown, expired or already consumed");
            self.emit_error(error);
            return;
        };
        self.emit_log(
            LogLevel::Info,
            MessageId::TokenConsumed,
            Params::new().with_u64("token_id", token.id()),
        );
        self.emit(Event::TokenConsumed { token });
        if let Err(error) = self.execute_prepared(token, pending) {
            self.emit_error(error);
        }
    }

    fn execute_prepared(
        &mut self,
        token: OperationToken,
        pending: PendingToken,
    ) -> Result<(), EngineError> {
        let PendingToken { request, binding } = pending;
        let kind = request.kind();
        let simulator = self.is_simulator();
        let base_params = mutation_params(kind, simulator).with_u64("token_id", token.id());
        let Some(session) = self.session.as_ref() else {
            return Err(EngineError::new(
                ErrorCode::InvalidArgument,
                MessageId::MutationBlockedSessionChanged,
            )
            .with_params(base_params)
            .with_detail("the programmer session that issued the token is no longer open"));
        };
        if let Some(reason) = session.policy.read_only_reason() {
            let mut params = base_params.merge(reason.params());
            params = params.with_text("programmer_id", session.identity.programmer_id.clone());
            return Err(EngineError::new(
                ErrorCode::WriteProtected,
                MessageId::MutationBlockedReadOnly,
            )
            .with_params(params)
            .with_detail(
                reason
                    .detail
                    .clone()
                    .unwrap_or_else(|| "device policy is read-only".into()),
            ));
        }
        if self.indeterminate.is_some() {
            return Err(EngineError::new(
                ErrorCode::PartialState,
                MessageId::MutationBlockedIndeterminate,
            )
            .with_params(base_params)
            .with_detail("chip state is indeterminate; re-detect the chip before executing"));
        }
        if let MutationRequest::CopyToSecondChip {
            source_channel,
            destination_channel,
            verify,
        } = &request
        {
            return self.execute_prepared_copy(
                &request,
                &binding,
                *source_channel,
                *destination_channel,
                *verify,
                base_params,
            );
        }
        let Some(chip) = self.chip.clone() else {
            return Err(EngineError::new(
                ErrorCode::NotFound,
                MessageId::MutationBlockedChipChanged,
            )
            .with_params(base_params)
            .with_detail("the selected chip disappeared after the token was issued"));
        };
        let channel = self.channel_binding();
        validate_channel_for_mutation(&channel, &base_params)?;
        let detected = self.redetect_for_mutation(&chip, &base_params)?;
        let current_binding = self.build_binding(&request, &detected)?;
        if let Err(mismatch) = validate_binding(&binding, &current_binding, &detected) {
            return Err(binding_mismatch_error(mismatch, base_params));
        }
        let operation = OperationId::from_mutation(kind);
        if let Err(error) = self.begin_operation(operation) {
            self.emit_error(error);
            return Ok(());
        }
        // Inhibit system sleep only while an actual chip mutation runs; on
        // platforms without a backend the guard is an inert no-op.
        let _sleep_guard = if simulator {
            omniprog_platform::SleepGuard::inactive()
        } else {
            omniprog_platform::SleepGuard::inhibit("OmniProg chip mutation in progress")
        };
        match request {
            MutationRequest::Write(write) => {
                self.execute_write(&write, &chip);
            }
            MutationRequest::Erase(erase) => {
                self.execute_erase(&erase, &chip);
            }
            MutationRequest::WriteSecurityRegister { index, data } => {
                self.execute_security_write(index, &data, &chip);
            }
            MutationRequest::EraseSecurityRegister { index } => {
                self.execute_security_erase(index, &chip);
            }
            _ => {
                self.clear_cancel();
                let error = EngineError::new(
                    ErrorCode::Unsupported,
                    MessageId::MutationBlockedUnsupported,
                )
                .with_params(mutation_params(kind, self.is_simulator()))
                .with_detail("this mutation was not implemented");
                self.emit_error(error);
            }
        }
        Ok(())
    }

    fn execute_prepared_copy(
        &mut self,
        request: &MutationRequest,
        stored_binding: &TokenBinding,
        source_channel: u8,
        destination_channel: u8,
        verify: bool,
        base_params: Params,
    ) -> Result<(), EngineError> {
        let Some(source_chip) = self.chip_for_channel(source_channel) else {
            return Err(EngineError::new(
                ErrorCode::NotFound,
                MessageId::MutationBlockedChipChanged,
            )
            .with_params(
                base_params
                    .clone()
                    .with_u64("channel", u64::from(source_channel)),
            )
            .with_detail("the source-channel chip disappeared after the token was issued"));
        };
        let Some(destination_chip) = self.chip_for_channel(destination_channel) else {
            return Err(EngineError::new(
                ErrorCode::NotFound,
                MessageId::MutationBlockedChipChanged,
            )
            .with_params(
                base_params
                    .clone()
                    .with_u64("channel", u64::from(destination_channel)),
            )
            .with_detail("the destination-channel chip disappeared after the token was issued"));
        };
        if !self.session_channel_capable() {
            return Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::MutationBlockedSessionChanged,
            )
            .with_params(base_params.clone())
            .with_detail("the session no longer supports explicit SPI channel selection"));
        }
        let source_detected =
            self.redetect_for_mutation_on_channel(&source_chip, source_channel, &base_params)?;
        let destination_detected = self.redetect_for_mutation_on_channel(
            &destination_chip,
            destination_channel,
            &base_params,
        )?;
        let current_binding = self.build_copy_binding(
            request,
            &source_chip,
            &destination_chip,
            &source_detected,
            &destination_detected,
        )?;
        if let Err(mismatch) =
            validate_binding(stored_binding, &current_binding, &destination_detected)
        {
            return Err(binding_mismatch_error(mismatch, base_params));
        }
        if let Err(error) = self.begin_operation(OperationId::CopyToSecondChip) {
            self.emit_error(error);
            return Ok(());
        }
        let _sleep_guard = if self.is_simulator() {
            omniprog_platform::SleepGuard::inactive()
        } else {
            omniprog_platform::SleepGuard::inhibit("OmniProg chip mutation in progress")
        };
        self.execute_copy(
            &source_chip,
            &destination_chip,
            source_channel,
            destination_channel,
            verify,
        );
        Ok(())
    }

    fn execute_copy(
        &mut self,
        source_chip: &ChipSpec,
        destination_chip: &ChipSpec,
        source_channel: u8,
        destination_channel: u8,
        verify: bool,
    ) {
        let full_range = ByteRange::new(0, destination_chip.size_bytes);
        // Core switches hardware channels internally (which clears SPI1 boost
        // flags) and restores the prior selection itself; capture the boost
        // configuration so channel 0 boosts are re-applied afterwards.
        let original_channel = self
            .session
            .as_ref()
            .and_then(|session| session.programmer.spi_channel_state());
        let boost_restorable =
            original_channel.is_some_and(|state| state.boost_capable && state.active == 0);
        let restore_read_boost = boost_restorable && self.settings.read_boost;
        let restore_write_boost = boost_restorable && self.settings.write_boost;
        self.emit_log(
            LogLevel::Info,
            MessageId::CopyStartedLog,
            Params::new()
                .with_text("source_chip", source_chip.name.clone())
                .with_text("destination_chip", destination_chip.name.clone())
                .with_u64("source_channel", u64::from(source_channel))
                .with_u64("destination_channel", u64::from(destination_channel))
                .with_u64("size_bytes", destination_chip.size_bytes),
        );
        let mut progress = progress_callback(
            self.events.clone(),
            OperationId::CopyToSecondChip,
            destination_chip,
        );
        let outcome = {
            let session = self.session.as_mut().expect("session checked");
            session.programmer.production_copy(
                source_chip,
                destination_chip,
                source_channel,
                destination_channel,
                verify,
                &mut progress,
            )
        };
        let ok = outcome.result.is_ok();
        if ok {
            progress(Progress {
                phase: Phase::Copying,
                done: full_range.len,
                total: full_range.len,
                message: None,
                offset: Some(full_range.len),
                segment: None,
            });
        }
        self.clear_cancel();
        self.restore_boosts_after_switch(restore_read_boost, restore_write_boost);
        let mutated = outcome.report.bytes_written > 0
            || outcome.report.bytes_erased > 0
            || outcome.report.partial;
        let error_risk = outcome
            .result
            .as_ref()
            .err()
            .is_some_and(|err| is_indeterminate_core_error(err, &outcome.report));
        let invalidated = ok || mutated || error_risk;
        let active_destination = destination_channel.min(1) == self.active_channel.min(1);
        let destination_buffers_present =
            invalidated && self.invalidate_destination_buffers(destination_channel, full_range);
        let error_params = Params::new()
            .with_text("source_chip", source_chip.name.clone())
            .with_text("destination_chip", destination_chip.name.clone())
            .with_u64("source_channel", u64::from(source_channel))
            .with_u64("destination_channel", u64::from(destination_channel))
            .with_bool("verify", verify)
            .with_bool("simulator", self.is_simulator());
        let (summary, error) = self.finish_core_outcome(
            OperationId::CopyToSecondChip,
            outcome,
            MessageId::CopyFailed,
            error_params,
        );
        self.emit_operation_notes(&summary);
        self.emit_post_verify_logs(&summary, error.is_none());
        if let Some(error) = error {
            if destination_buffers_present && active_destination {
                self.emit_buffer_reset(BufferResetReason::AfterMutation);
            }
            let must_mark =
                error_risk || mutated || summary.partial || error.is_indeterminate_risk();
            if must_mark {
                self.mark_indeterminate_on_channel(
                    destination_channel.min(1),
                    cause_from_code(error.code),
                    MutationKind::CopyToSecondChip,
                    IndeterminateScope::Range(full_range),
                    destination_chip,
                    &error,
                );
            }
            self.revoke_tokens(TokenInvalidationReason::StateChanged);
            return;
        }
        let mut params = Params::new()
            .with_text("source_chip", source_chip.name.clone())
            .with_text("destination_chip", destination_chip.name.clone())
            .with_u64("source_channel", u64::from(source_channel))
            .with_u64("destination_channel", u64::from(destination_channel))
            .with_range("range", full_range)
            .with_u64("bytes_read", summary.bytes_read)
            .with_u64("bytes_written", summary.bytes_written)
            .with_u64("bytes_erased", summary.bytes_erased)
            .with_u64("elapsed_ms", summary.elapsed_ms)
            .with_bool("mutated", mutated)
            .with_bool("verified", summary.verified)
            .with_bool("simulator", self.is_simulator());
        if let Some(crc) = summary.verify_crc32 {
            params = params.with_u64("verify_crc32", u64::from(crc));
        }
        self.emit_log(LogLevel::Info, MessageId::CopyCompleted, params);
        self.revoke_tokens(TokenInvalidationReason::StateChanged);
        if destination_buffers_present && active_destination {
            self.emit_buffer_reset(BufferResetReason::AfterMutation);
        }
    }

    fn invalidate_destination_buffers(&mut self, channel: u8, range: ByteRange) -> bool {
        let channel = channel.min(1);
        if channel == self.active_channel.min(1) {
            if let Some(buffers) = self.buffers.as_mut() {
                buffers.invalidate_read(range);
                self.buffer_revision = self.buffer_revision.wrapping_add(1);
                true
            } else {
                false
            }
        } else {
            let slot = &mut self.channel_slots[usize::from(channel)];
            if let Some(buffers) = slot.buffers.as_mut() {
                buffers.invalidate_read(range);
                slot.revision = slot.revision.wrapping_add(1);
                true
            } else {
                false
            }
        }
    }

    fn execute_write(&mut self, write: &WriteRequest, chip: &ChipSpec) {
        let range = write.range;
        let Some(mut buffers) = self.buffers.take() else {
            self.clear_cancel();
            let error = EngineError::new(
                ErrorCode::InvalidArgument,
                MessageId::MutationBlockedBufferChanged,
            )
            .with_params(
                mutation_params(MutationKind::Write, self.is_simulator())
                    .with_message_id("reason", MessageId::BufferUnavailable),
            )
            .with_detail("no chip buffer is available for the write");
            self.emit_error(error);
            return;
        };
        let options = OperationOptions {
            verify: write.verify,
            fast_verify: write.fast_verify && write.verify,
            preserve_outside: true,
            write_mode: if write.differential {
                WriteMode::Differential
            } else {
                WriteMode::Full
            },
            skip_blank: write.skip_blank,
        };
        let mut progress = progress_callback(self.events.clone(), OperationId::Write, chip);
        let outcome = {
            let session = self.session.as_mut().expect("session checked");
            if write.differential {
                session.programmer.write_differential_auto(
                    chip,
                    range,
                    &mut buffers,
                    options,
                    &mut progress,
                )
            } else {
                session
                    .programmer
                    .write(chip, range, &buffers, options, &mut progress)
            }
        };
        self.clear_cancel();
        let mode = outcome.report.differential_mode;
        let realtime = mode == Some(DifferentialMode::Realtime);
        let mutated = outcome.report.bytes_written > 0
            || outcome.report.bytes_erased > 0
            || outcome.report.partial;
        let error_risk = outcome
            .result
            .as_ref()
            .err()
            .is_some_and(|err| is_indeterminate_core_error(err, &outcome.report));
        if (mutated && !realtime) || error_risk {
            buffers.invalidate_read(range);
        }
        self.buffers = Some(buffers);
        let error_params = Params::new()
            .with_text("chip", chip.name.clone())
            .with_range("range", range)
            .with_bool("differential", write.differential)
            .with_bool("skip_blank", write.skip_blank)
            .with_bool("simulator", self.is_simulator());
        let (summary, error) = self.finish_core_outcome(
            OperationId::Write,
            outcome,
            MessageId::WriteFailed,
            error_params,
        );
        self.emit_operation_notes(&summary);
        self.emit_post_verify_logs(&summary, error.is_none());
        if let Some(error) = error {
            let must_mark =
                error_risk || mutated || summary.partial || error.is_indeterminate_risk();
            if must_mark {
                self.mark_indeterminate(
                    cause_from_code(error.code),
                    MutationKind::Write,
                    IndeterminateScope::Range(range),
                    chip,
                    &error,
                );
            }
            if mutated || error_risk || write.differential || write.skip_blank {
                self.buffer_revision = self.buffer_revision.wrapping_add(1);
                self.emit_buffer_reset(BufferResetReason::AfterMutation);
            }
            if mutated && mode.is_none() {
                self.emit_log(
                    LogLevel::Info,
                    MessageId::WriteReadBufferStale,
                    Params::new().with_bool("mutated", mutated),
                );
            }
            self.revoke_tokens(TokenInvalidationReason::StateChanged);
            return;
        }
        let mut params = Params::new()
            .with_range("range", range)
            .with_u64("bytes_read", summary.bytes_read)
            .with_u64("bytes_written", summary.bytes_written)
            .with_u64("bytes_erased", summary.bytes_erased)
            .with_u64("elapsed_ms", summary.elapsed_ms)
            .with_bool("mutated", mutated)
            .with_bool("verified", summary.verified)
            .with_bool("simulator", self.is_simulator());
        if let Some(mode) = summary.differential_mode {
            params = params.with_text("differential_mode", differential_mode_str(mode));
        }
        if let Some(crc) = summary.verify_crc32 {
            params = params.with_u64("verify_crc32", u64::from(crc));
        }
        self.emit_log(LogLevel::Info, MessageId::WriteCompleted, params);
        self.revoke_tokens(TokenInvalidationReason::StateChanged);
        if mutated || write.differential || write.skip_blank {
            self.buffer_revision = self.buffer_revision.wrapping_add(1);
            self.emit_buffer_reset(BufferResetReason::AfterMutation);
        }
        match summary.differential_mode {
            Some(DifferentialMode::Realtime) => {
                self.emit_log(
                    LogLevel::Info,
                    MessageId::WriteRealtimeDiffDone,
                    Params::new().with_bool("mutated", mutated),
                );
            }
            Some(DifferentialMode::FullRange) => {
                self.emit_log(
                    LogLevel::Info,
                    MessageId::WriteFullDiffDone,
                    Params::new().with_bool("mutated", mutated),
                );
            }
            None if write.skip_blank => {
                self.emit_log(
                    LogLevel::Info,
                    MessageId::WriteSkipBlankDone,
                    Params::new().with_bool("mutated", mutated),
                );
            }
            None if mutated => {
                self.emit_log(
                    LogLevel::Info,
                    MessageId::WriteReadBufferStale,
                    Params::new().with_bool("mutated", mutated),
                );
            }
            None => {}
        }
    }

    fn execute_erase(&mut self, erase: &EraseRequest, chip: &ChipSpec) {
        let range = erase.range;
        let options = OperationOptions {
            verify: erase.verify,
            fast_verify: false,
            preserve_outside: erase.preserve_outside,
            write_mode: WriteMode::Full,
            skip_blank: false,
        };
        let mut progress = progress_callback(self.events.clone(), OperationId::Erase, chip);
        let outcome = {
            let session = self.session.as_mut().expect("session checked");
            session
                .programmer
                .erase(chip, range, options, &mut progress)
        };
        self.clear_cancel();
        let mutated = outcome.report.bytes_written > 0
            || outcome.report.bytes_erased > 0
            || outcome.report.partial;
        let error_risk = outcome
            .result
            .as_ref()
            .err()
            .is_some_and(|err| is_indeterminate_core_error(err, &outcome.report));
        if (mutated || error_risk)
            && let Some(buffers) = self.buffers.as_mut()
        {
            buffers.invalidate_read(range);
        }
        let error_params = Params::new()
            .with_text("chip", chip.name.clone())
            .with_range("range", range)
            .with_bool("preserve_outside", erase.preserve_outside)
            .with_bool("simulator", self.is_simulator());
        let (summary, error) = self.finish_core_outcome(
            OperationId::Erase,
            outcome,
            MessageId::EraseFailed,
            error_params,
        );
        self.emit_operation_notes(&summary);
        self.emit_post_verify_logs(&summary, error.is_none());
        if let Some(error) = error {
            let must_mark =
                error_risk || mutated || summary.partial || error.is_indeterminate_risk();
            if must_mark {
                self.mark_indeterminate(
                    cause_from_code(error.code),
                    MutationKind::Erase,
                    IndeterminateScope::Range(range),
                    chip,
                    &error,
                );
            }
            if mutated || error_risk {
                self.buffer_revision = self.buffer_revision.wrapping_add(1);
                self.emit_buffer_reset(BufferResetReason::AfterMutation);
            }
            self.revoke_tokens(TokenInvalidationReason::StateChanged);
            return;
        }
        self.emit_log(
            LogLevel::Info,
            MessageId::EraseCompleted,
            Params::new()
                .with_range("range", range)
                .with_u64("bytes_read", summary.bytes_read)
                .with_u64("bytes_erased", summary.bytes_erased)
                .with_u64("bytes_written", summary.bytes_written)
                .with_u64("elapsed_ms", summary.elapsed_ms)
                .with_bool("mutated", mutated)
                .with_bool("verified", summary.verified)
                .with_bool("simulator", self.is_simulator()),
        );
        self.revoke_tokens(TokenInvalidationReason::StateChanged);
        if mutated {
            self.buffer_revision = self.buffer_revision.wrapping_add(1);
            self.emit_buffer_reset(BufferResetReason::AfterMutation);
        }
        self.emit_log(LogLevel::Info, MessageId::EraseDoneHint, Params::new());
    }

    fn execute_security_write(&mut self, index: usize, data: &[u8], chip: &ChipSpec) {
        let started = Instant::now();
        let result = {
            let session = self.session.as_mut().expect("session checked");
            session
                .programmer
                .write_security_register(chip, index, data)
        };
        self.clear_cancel();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(written) => {
                let crc = omniprog_core::crc32(&written.data);
                let view = SecurityRegisterView {
                    index: written.index,
                    number: written.number,
                    address: written.address,
                    data: Arc::from(written.data),
                    elapsed_ms,
                };
                self.emit_log(
                    LogLevel::Info,
                    MessageId::SecurityRegisterWritten,
                    Params::new()
                        .with_u64("index", written.index as u64)
                        .with_u64("number", u64::from(written.number))
                        .with_u64("address", u64::from(written.address))
                        .with_u64("bytes", view.data.len() as u64)
                        .with_u64("crc32", u64::from(crc))
                        .with_u64("elapsed_ms", elapsed_ms),
                );
                self.emit(Event::SecurityRegisterWritten { data: view });
                self.emit_simple_operation_result(
                    OperationId::SecurityRegisterWrite,
                    true,
                    elapsed_ms,
                    None,
                );
                self.revoke_tokens(TokenInvalidationReason::StateChanged);
            }
            Err(err) => {
                let error = EngineError::from_core(
                    MessageId::SecurityRegisterWriteFailed,
                    Params::new()
                        .with_text("chip", chip.name.clone())
                        .with_u64("index", index as u64)
                        .with_u64("elapsed_ms", elapsed_ms),
                    &err,
                );
                self.emit_simple_operation_result(
                    OperationId::SecurityRegisterWrite,
                    false,
                    elapsed_ms,
                    Some(error.clone()),
                );
                self.emit_error(error.clone());
                if is_indeterminate_core_error(&err, &empty_report()) {
                    self.mark_indeterminate(
                        cause_from_code(err.code()),
                        MutationKind::SecurityRegisterWrite,
                        IndeterminateScope::SecurityRegister { index },
                        chip,
                        &error,
                    );
                }
                self.revoke_tokens(TokenInvalidationReason::StateChanged);
            }
        }
    }

    fn execute_security_erase(&mut self, index: usize, chip: &ChipSpec) {
        let started = Instant::now();
        let result = {
            let session = self.session.as_mut().expect("session checked");
            session.programmer.erase_security_register(chip, index)
        };
        self.clear_cancel();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let register = security_register_profile(chip)
            .and_then(|profile| profile.registers.get(index).cloned());
        match result {
            Ok(()) => {
                let number = register.as_ref().map_or(0, |reg| reg.number);
                let address = register.as_ref().map_or(0, |reg| reg.address);
                let size = register.as_ref().map_or(0, |reg| reg.size);
                let view = SecurityRegisterView {
                    index,
                    number,
                    address,
                    data: Arc::from(vec![0xFFu8; size]),
                    elapsed_ms,
                };
                self.emit_log(
                    LogLevel::Info,
                    MessageId::SecurityRegisterErased,
                    Params::new()
                        .with_u64("index", index as u64)
                        .with_u64("number", u64::from(number))
                        .with_u64("address", u64::from(address))
                        .with_u64("elapsed_ms", elapsed_ms),
                );
                self.emit(Event::SecurityRegisterErased { data: view });
                self.emit_simple_operation_result(
                    OperationId::SecurityRegisterErase,
                    true,
                    elapsed_ms,
                    None,
                );
                self.revoke_tokens(TokenInvalidationReason::StateChanged);
            }
            Err(err) => {
                let error = EngineError::from_core(
                    MessageId::SecurityRegisterEraseFailed,
                    Params::new()
                        .with_text("chip", chip.name.clone())
                        .with_u64("index", index as u64)
                        .with_u64("elapsed_ms", elapsed_ms),
                    &err,
                );
                self.emit_simple_operation_result(
                    OperationId::SecurityRegisterErase,
                    false,
                    elapsed_ms,
                    Some(error.clone()),
                );
                self.emit_error(error.clone());
                if is_indeterminate_core_error(&err, &empty_report()) {
                    self.mark_indeterminate(
                        cause_from_code(err.code()),
                        MutationKind::SecurityRegisterErase,
                        IndeterminateScope::SecurityRegister { index },
                        chip,
                        &error,
                    );
                }
                self.revoke_tokens(TokenInvalidationReason::StateChanged);
            }
        }
    }

    fn mark_indeterminate(
        &mut self,
        cause: IndeterminateCause,
        operation: MutationKind,
        scope: IndeterminateScope,
        chip: &ChipSpec,
        error: &EngineError,
    ) {
        let channel = self.event_channel();
        self.mark_indeterminate_on_channel(channel, cause, operation, scope, chip, error);
    }

    fn mark_indeterminate_on_channel(
        &mut self,
        channel: u8,
        cause: IndeterminateCause,
        operation: MutationKind,
        scope: IndeterminateScope,
        chip: &ChipSpec,
        error: &EngineError,
    ) {
        let state = IndeterminateState {
            cause,
            operation,
            scope,
            channel,
            chip: Some(ChipFingerprint::from(chip)),
            error_message_id: error.message_id,
            error_params: error.params.clone(),
        };
        let mut params = Params::new()
            .with_text("mutation", operation.as_str())
            .with_u64("channel", u64::from(channel))
            .with_text("cause", cause_str(cause))
            .with_message_id("error", error.message_id);
        match &state.scope {
            IndeterminateScope::Range(range) => {
                params = params.with_range("range", *range);
            }
            IndeterminateScope::SecurityRegister { index } => {
                params = params.with_u64("index", *index as u64);
            }
            IndeterminateScope::WholeChip => {}
        }
        self.indeterminate = Some(state.clone());
        self.emit(Event::IndeterminateChanged { state: Some(state) });
        self.emit_log(
            LogLevel::Warning,
            MessageId::IndeterminateStateEntered,
            params,
        );
    }
}

fn binding_mismatch_error(mismatch: BindingMismatch, base_params: Params) -> EngineError {
    let (code, message_id) = match mismatch {
        BindingMismatch::Policy => (ErrorCode::WriteProtected, mismatch.message_id()),
        BindingMismatch::Chip | BindingMismatch::Geometry | BindingMismatch::Detection => {
            (ErrorCode::ChipMismatch, mismatch.message_id())
        }
        _ => (ErrorCode::InvalidArgument, mismatch.message_id()),
    };
    let params = base_params
        .with_text("mismatch", mismatch.as_str())
        .with_text("changed_field", mismatch.as_str());
    EngineError::new(code, message_id)
        .with_params(params)
        .with_detail("the prepared operation token no longer matches current state")
}

fn blocked_no_session(base_params: &Params) -> EngineError {
    EngineError::new(
        ErrorCode::DeviceNotFound,
        MessageId::MutationBlockedNoSession,
    )
    .with_params(base_params.clone())
    .with_detail("no programmer session is open")
}

fn validate_channel_for_mutation(
    binding: &ChannelBinding,
    base_params: &Params,
) -> Result<(), EngineError> {
    if !binding.capable {
        return Ok(());
    }
    match binding.setting {
        // Legacy treats Auto on a dual-channel XTW-5 as the hardware's
        // currently active/available channel; mutation validation uses that
        // resolved channel instead of forcing an explicit selector value.
        SpiChannelSetting::Auto => {
            if binding.resolved <= 1 {
                Ok(())
            } else {
                Err(EngineError::new(
                    ErrorCode::InvalidArgument,
                    MessageId::MutationBlockedUnsupportedChannel,
                )
                .with_params(
                    base_params
                        .clone()
                        .with_channel("setting", binding.setting)
                        .with_u64("resolved_channel", u64::from(binding.resolved)),
                )
                .with_detail("auto channel resolved outside the supported channel range"))
            }
        }
        SpiChannelSetting::Fixed(requested) => {
            if requested > 1 || binding.resolved != requested {
                Err(EngineError::new(
                    ErrorCode::InvalidArgument,
                    MessageId::MutationBlockedUnsupportedChannel,
                )
                .with_params(
                    base_params
                        .clone()
                        .with_u64("requested_channel", u64::from(requested))
                        .with_u64("resolved_channel", u64::from(binding.resolved)),
                )
                .with_detail("requested channel is not the resolved active channel"))
            } else {
                Ok(())
            }
        }
    }
}

fn security_target_for(
    chip: &ChipSpec,
    index: usize,
    data_len: Option<usize>,
    is_write: bool,
    base_params: &Params,
) -> Result<SecurityRegisterTarget, EngineError> {
    let profile = security_register_profile(chip).ok_or_else(|| {
        EngineError::new(
            ErrorCode::Unsupported,
            MessageId::MutationBlockedUnsupported,
        )
        .with_params(
            base_params
                .clone()
                .with_text("chip", chip.name.clone())
                .with_text("manufacturer", chip.manufacturer.clone())
                .with_text("security_reason", "profile_missing"),
        )
        .with_detail("chip has no supported security-register profile")
    })?;
    let register = profile.registers.get(index).cloned().ok_or_else(|| {
        EngineError::new(
            ErrorCode::InvalidArgument,
            MessageId::MutationBlockedRangeInvalid,
        )
        .with_params(
            base_params
                .clone()
                .with_u64("index", index as u64)
                .with_u64("register_count", profile.registers.len() as u64)
                .with_text("security_action", if is_write { "write" } else { "erase" })
                .with_text("security_reason", "index_out_of_range"),
        )
        .with_detail("security register index is out of range")
    })?;
    if is_write {
        if profile.opcodes.write == 0 {
            return Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::MutationBlockedUnsupported,
            )
            .with_params(
                base_params
                    .clone()
                    .with_text("chip", chip.name.clone())
                    .with_text("manufacturer", chip.manufacturer.clone())
                    .with_u64("index", index as u64)
                    .with_u64("number", u64::from(register.number))
                    .with_text("security_action", "write")
                    .with_text("security_reason", "no_write_opcode"),
            )
            .with_detail("security-register profile has no program command"));
        }
        if let Some(len) = data_len
            && len != register.size
        {
            return Err(EngineError::new(
                ErrorCode::InvalidArgument,
                MessageId::MutationBlockedRangeInvalid,
            )
            .with_params(
                base_params
                    .clone()
                    .with_u64("index", index as u64)
                    .with_u64("number", u64::from(register.number))
                    .with_u64("expected_len", register.size as u64)
                    .with_u64("actual_len", len as u64)
                    .with_text("security_action", "write")
                    .with_text("security_reason", "data_length_mismatch"),
            )
            .with_detail("security-register data length does not match the register size"));
        }
    } else if profile.opcodes.erase == 0 {
        return Err(EngineError::new(
            ErrorCode::Unsupported,
            MessageId::MutationBlockedUnsupported,
        )
        .with_params(
            base_params
                .clone()
                .with_text("chip", chip.name.clone())
                .with_u64("index", index as u64)
                .with_u64("number", u64::from(register.number))
                .with_text("security_action", "erase")
                .with_text("security_reason", "no_erase_opcode"),
        )
        .with_detail("security-register profile has no erase command"));
    }
    Ok(SecurityRegisterTarget {
        index,
        number: register.number,
        address: register.address,
        size: register.size,
    })
}

fn is_indeterminate_core_error(err: &CoreError, report: &OperationReport) -> bool {
    if report.partial || report.bytes_written > 0 || report.bytes_erased > 0 {
        return true;
    }
    matches!(
        err.code(),
        ErrorCode::Cancelled
            | ErrorCode::Timeout
            | ErrorCode::Usb
            | ErrorCode::Io
            | ErrorCode::Protocol
            | ErrorCode::PartialState
            | ErrorCode::DeviceNotFound
            | ErrorCode::DriverUnavailable
            | ErrorCode::VerifyMismatch
            | ErrorCode::Internal
    )
}

fn empty_report() -> OperationReport {
    OperationReport {
        kind: omniprog_core::operation::OperationKind::Write,
        target: ByteRange::new(0, 0),
        bytes_read: 0,
        bytes_written: 0,
        bytes_erased: 0,
        skipped_units: 0,
        skipped_blank_pages: 0,
        skipped_blank_bytes: 0,
        backup: None,
        bad_blocks: Vec::new(),
        ecc_corrected_pages: 0,
        verified: false,
        verify_crc32: None,
        verify_result: None,
        differential_mode: None,
        partial: false,
        stats: omniprog_core::bus::BusStats::default(),
        elapsed_ms: 0,
        notes: Vec::new(),
    }
}

fn cause_from_code(code: ErrorCode) -> IndeterminateCause {
    match code {
        ErrorCode::Cancelled => IndeterminateCause::Cancelled,
        ErrorCode::Timeout => IndeterminateCause::Timeout,
        ErrorCode::DeviceNotFound | ErrorCode::DriverUnavailable | ErrorCode::Usb => {
            IndeterminateCause::Disconnected
        }
        _ => IndeterminateCause::PartialWrite,
    }
}

fn cause_str(cause: IndeterminateCause) -> &'static str {
    match cause {
        IndeterminateCause::Cancelled => "cancelled",
        IndeterminateCause::Timeout => "timeout",
        IndeterminateCause::Disconnected => "disconnected",
        IndeterminateCause::PartialWrite => "partial_write",
        IndeterminateCause::Other => "other",
    }
}

fn differential_mode_str(mode: DifferentialMode) -> &'static str {
    match mode {
        DifferentialMode::FullRange => "full_range",
        DifferentialMode::Realtime => "realtime",
    }
}
