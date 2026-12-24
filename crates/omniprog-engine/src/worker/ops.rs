// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::buffer::{BufferPatch, BufferPlane};
use crate::event::{OperationResult, OperationSummary, SecurityRegisterView};
use crate::message::{MessageId, Params};
use crate::types::PatternCheckRequest;
use omniprog_core::buffer::DualBuffer;
use omniprog_core::image::ImageLayout;
use omniprog_core::operation::{ChipIdCheck, OperationOutcome};
use omniprog_core::range::ByteRange;
use omniprog_core::security::security_register_profile;
use std::sync::Arc;
use std::time::Instant;

impl Worker {
    pub(super) fn session_chip_for(&self, failure: MessageId) -> Result<ChipSpec, EngineError> {
        if self.session.is_none() {
            return Err(EngineError::new(ErrorCode::DeviceNotFound, failure)
                .with_params(Params::new().with_message_id("reason", MessageId::NotConnected))
                .with_detail("no programmer session is open"));
        }
        match &self.chip {
            Some(chip) => Ok(chip.clone()),
            None => Err(EngineError::new(ErrorCode::NotFound, failure)
                .with_params(
                    Params::new().with_message_id("reason", MessageId::MutationBlockedNoChip),
                )
                .with_detail("no chip model is selected")),
        }
    }

    /// Convert a core operation outcome into an `OperationFinished` event and
    /// (on failure) a structured error. Returns the structured summary and the
    /// converted error so callers can log success details.
    pub(super) fn finish_core_outcome(
        &mut self,
        operation: OperationId,
        outcome: OperationOutcome,
        error_message: MessageId,
        error_params: Params,
    ) -> (OperationSummary, Option<EngineError>) {
        let OperationOutcome { report, result } = outcome;
        let summary = OperationSummary::from_report(&report);
        if let Some(backup) = report.backup.clone() {
            self.last_backup = Some(backup);
        }
        let ok = result.is_ok();
        let mut error = match result {
            Ok(()) => None,
            Err(err) => Some(EngineError::from_core(error_message, error_params, &err)),
        };
        if let Some(error) = &mut error {
            let params = std::mem::take(&mut error.params);
            error.params = params.with_u64("elapsed_ms", summary.elapsed_ms);
        }
        let has_backup = summary.backup_blocks > 0 || summary.backup_main_bytes > 0;
        let bytes = summary.bytes_read + summary.bytes_written + summary.bytes_erased;
        let rate = if summary.elapsed_ms > 0 && bytes > 0 {
            Some(bytes as f64 * 1000.0 / summary.elapsed_ms as f64)
        } else {
            None
        };
        let operation_result = OperationResult {
            operation,
            channel: self.event_channel(),
            simulator: self.is_simulator(),
            ok,
            summary: Some(summary.clone()),
            error: error.clone(),
            elapsed_ms: summary.elapsed_ms,
            has_backup,
            rate_bytes_per_sec: rate,
        };
        self.emit(Event::OperationFinished(operation_result));
        if let Some(error) = &error {
            self.emit_error(error.clone());
        }
        (summary, error)
    }

    /// Emit the legacy per-operation note log lines (fast verify/blank/pattern
    /// and skip-blank notes). Notes are stored in `technical_detail` and
    /// translated by the front end so no localized prose enters params.
    pub(super) fn emit_operation_notes(&mut self, summary: &OperationSummary) {
        let notes: Vec<String> = summary
            .notes
            .iter()
            .filter(|note| {
                note.starts_with("快速校验")
                    || note.starts_with("快速查空")
                    || note.starts_with("快速图案")
                    || note.starts_with("跳空")
            })
            .cloned()
            .collect();
        for note in notes {
            self.emit_log_with_detail(
                LogLevel::Info,
                MessageId::OperationNote,
                Params::new(),
                Some(note),
            );
        }
    }

    pub(super) fn emit_post_verify_logs(&mut self, summary: &OperationSummary, ok: bool) {
        let subject = match summary.kind {
            omniprog_core::operation::OperationKind::Write => "write",
            omniprog_core::operation::OperationKind::Copy => "copy",
            _ => return,
        };
        if summary.kind == omniprog_core::operation::OperationKind::Copy
            && ok
            && summary.bytes_written == 0
            && summary.bytes_erased == 0
        {
            self.emit_log(LogLevel::Info, MessageId::CopyAlreadyEqual, Params::new());
            return;
        }
        if summary.kind == omniprog_core::operation::OperationKind::Copy
            && summary.bytes_written == 0
            && summary.bytes_erased == 0
        {
            return;
        }
        if let Some(crc) = summary.verify_crc32 {
            self.emit_log(
                LogLevel::Info,
                MessageId::PostVerifyCrc,
                Params::new()
                    .with_text("subject", subject)
                    .with_range("range", summary.target)
                    .with_u64("crc32", u64::from(crc))
                    .with_bool("passed", ok && summary.verified),
            );
        } else if summary.verified && ok {
            self.emit_log(
                LogLevel::Info,
                MessageId::PostVerifySegmented,
                Params::new()
                    .with_text("subject", subject)
                    .with_bool("passed", true),
            );
        } else if summary.verified {
            self.emit_log(
                LogLevel::Info,
                MessageId::PostVerifySegmented,
                Params::new()
                    .with_text("subject", subject)
                    .with_bool("passed", false),
            );
        }
    }

    pub(super) fn emit_simple_operation_result(
        &mut self,
        operation: OperationId,
        ok: bool,
        elapsed_ms: u64,
        error: Option<EngineError>,
    ) {
        self.emit(Event::OperationFinished(OperationResult {
            operation,
            channel: self.event_channel(),
            simulator: self.is_simulator(),
            ok,
            summary: None,
            error,
            elapsed_ms,
            has_backup: false,
            rate_bytes_per_sec: None,
        }));
    }

    pub(crate) fn cmd_read(&mut self, range: ByteRange) {
        let failure = MessageId::ReadFailed;
        let chip = match self.session_chip_for(failure) {
            Ok(chip) => chip,
            Err(error) => {
                self.emit_error(error);
                return;
            }
        };
        let Some(mut buffers) = self.buffers.take() else {
            self.emit_error(
                EngineError::new(ErrorCode::InvalidArgument, failure)
                    .with_params(
                        Params::new().with_message_id("reason", MessageId::BufferUnavailable),
                    )
                    .with_detail("no chip buffer is available"),
            );
            return;
        };
        if let Err(error) = self.begin_operation(OperationId::Read) {
            self.buffers = Some(buffers);
            self.emit_error(error);
            return;
        }
        let old_spare =
            (buffers.layout().spare_size() > 0).then(|| buffers.read_buffer().spare().to_vec());
        let mut progress = progress_callback(self.events.clone(), OperationId::Read, &chip);
        let outcome = {
            let session = self.session.as_mut().expect("session checked");
            session
                .programmer
                .read(&chip, range, &mut buffers, &mut progress)
        };
        self.clear_cancel();
        let read_all_ff = outcome.result.is_ok()
            && range.len > 0
            && buffers
                .read_buffer()
                .get(range.offset, range.len as usize)
                .is_ok_and(|data| data.iter().all(|byte| *byte == 0xFF));
        let read_crc = if outcome.result.is_ok() {
            buffers.read_buffer().crc32_range(range).ok()
        } else {
            None
        };
        let write_crc = if outcome.result.is_ok() {
            buffers.write_buffer().crc32_range(range).ok()
        } else {
            None
        };
        self.buffers = Some(buffers);
        let error_params = Params::new()
            .with_text("chip", chip.name.clone())
            .with_range("range", range)
            .with_bool("simulator", self.is_simulator());
        let (summary, error) =
            self.finish_core_outcome(OperationId::Read, outcome, failure, error_params);
        self.emit_operation_notes(&summary);
        if error.is_some() {
            return;
        }
        self.read_source = ReadBufferSource::ChipRead { range };
        self.buffer_revision = self.buffer_revision.wrapping_add(1);
        let mut patches = Vec::new();
        if range.len > 0
            && let Some(buffers) = self.buffers.as_ref()
            && let Ok(data) = buffers.read_buffer().get(range.offset, range.len as usize)
        {
            patches.push(BufferPatch::data(
                BufferSide::Read,
                BufferPlane::Main,
                range.offset,
                data.to_vec(),
            ));
        }
        if let (Some(old_spare), Some(buffers)) = (old_spare, self.buffers.as_ref()) {
            let new_spare = buffers.read_buffer().spare();
            for (offset, data) in changed_spans(&old_spare, new_spare) {
                patches.push(BufferPatch::data(
                    BufferSide::Read,
                    BufferPlane::Spare,
                    offset as u64,
                    data,
                ));
            }
        }
        self.revoke_tokens(TokenInvalidationReason::BufferChanged);
        self.emit_buffer_update(patches);
        let mut params = Params::new()
            .with_range("range", range)
            .with_u64("bytes_read", summary.bytes_read)
            .with_u64("bytes_written", 0)
            .with_u64("bytes_erased", 0)
            .with_u64("elapsed_ms", summary.elapsed_ms)
            .with_bool("selection_all_ff", read_all_ff);
        if let Some(crc) = read_crc {
            params = params.with_u64("crc32", u64::from(crc));
        }
        self.emit_log(LogLevel::Info, MessageId::ReadCompleted, params);
        let mut updated = Params::new().with_range("range", range);
        if let Some(crc) = read_crc {
            updated = updated.with_u64("crc32", u64::from(crc));
        }
        self.emit_log(LogLevel::Info, MessageId::ReadBufferUpdated, updated);
        if let (Some(read_crc), Some(write_crc)) = (read_crc, write_crc) {
            if read_crc == write_crc {
                self.emit_log(
                    LogLevel::Info,
                    MessageId::SlowVerifyPassed,
                    Params::new().with_u64("crc32", u64::from(read_crc)),
                );
            } else {
                self.emit_log(
                    LogLevel::Info,
                    MessageId::SlowVerifyFailed,
                    Params::new()
                        .with_u64("read_crc32", u64::from(read_crc))
                        .with_u64("write_crc32", u64::from(write_crc)),
                );
            }
        }
        if read_all_ff {
            self.emit_log(LogLevel::Info, MessageId::SelectionReadAllFf, Params::new());
        }
    }

    pub(crate) fn cmd_verify(&mut self, range: ByteRange, fast_verify: bool) {
        let failure = MessageId::VerifyFailed;
        let chip = match self.session_chip_for(failure) {
            Ok(chip) => chip,
            Err(error) => {
                self.emit_error(error);
                return;
            }
        };
        let Some(buffers) = self.buffers.take() else {
            self.emit_error(
                EngineError::new(ErrorCode::InvalidArgument, failure)
                    .with_params(
                        Params::new().with_message_id("reason", MessageId::BufferUnavailable),
                    )
                    .with_detail("no chip buffer is available"),
            );
            return;
        };
        if let Err(error) = self.begin_operation(OperationId::Verify) {
            self.buffers = Some(buffers);
            self.emit_error(error);
            return;
        }
        let mut progress = progress_callback(self.events.clone(), OperationId::Verify, &chip);
        let outcome = {
            let session = self.session.as_mut().expect("session checked");
            session.programmer.verify_with_options(
                &chip,
                range,
                &buffers,
                fast_verify,
                &mut progress,
            )
        };
        self.clear_cancel();
        self.buffers = Some(buffers);
        let error_params = Params::new()
            .with_text("chip", chip.name.clone())
            .with_range("range", range)
            .with_bool("fast_verify", fast_verify)
            .with_bool("simulator", self.is_simulator());
        let (summary, error) =
            self.finish_core_outcome(OperationId::Verify, outcome, failure, error_params);
        self.emit_operation_notes(&summary);
        if error.is_some() {
            return;
        }
        let mut params = Params::new()
            .with_range("range", range)
            .with_u64("bytes_read", summary.bytes_read)
            .with_u64("bytes_written", 0)
            .with_u64("bytes_erased", 0)
            .with_u64("elapsed_ms", summary.elapsed_ms)
            .with_bool("fast_verify", fast_verify);
        if let Some(result) = summary.verify_result {
            params = params
                .with_bool("write_matches", result.write_buffer.is_match())
                .with_bool("read_matches", result.read_matches());
        }
        if let Some(crc) = summary.verify_crc32 {
            params = params.with_u64("verify_crc32", u64::from(crc));
        }
        self.emit_log(LogLevel::Info, MessageId::VerifyPassed, params);
    }

    pub(crate) fn cmd_verify_chip_id(&mut self) {
        let failure = MessageId::ChipIdFailed;
        let chip = match self.session_chip_for(failure) {
            Ok(chip) => chip,
            Err(error) => {
                self.emit_error(error);
                return;
            }
        };
        if let Err(error) = self.begin_operation(OperationId::VerifyChipId) {
            self.emit_error(error);
            return;
        }
        let started = Instant::now();
        let result = {
            let session = self.session.as_mut().expect("session checked");
            session.programmer.verify_chip_id(&chip)
        };
        self.clear_cancel();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(check) => self.finish_chip_id_check(&chip, check, elapsed_ms),
            Err(err) => {
                let error = EngineError::from_core(
                    failure,
                    Params::new()
                        .with_text("chip", chip.name.clone())
                        .with_text("family", chip.family.label())
                        .with_u64("elapsed_ms", elapsed_ms),
                    &err,
                );
                self.emit_simple_operation_result(
                    OperationId::VerifyChipId,
                    false,
                    elapsed_ms,
                    Some(error.clone()),
                );
                self.emit_error(error);
            }
        }
    }

    fn finish_chip_id_check(&mut self, chip: &ChipSpec, check: ChipIdCheck, elapsed_ms: u64) {
        if check.checked {
            let expected = check.expected.unwrap_or_default();
            let actual = check.actual.unwrap_or(expected);
            self.emit_log(
                LogLevel::Info,
                MessageId::ChipIdPassed,
                Params::new()
                    .with_text("family", check.family.label())
                    .with_bytes("expected", expected.to_vec())
                    .with_bytes("actual", actual.to_vec())
                    .with_u64("elapsed_ms", elapsed_ms),
            );
            self.emit_simple_operation_result(OperationId::VerifyChipId, true, elapsed_ms, None);
        } else {
            self.emit_log(
                LogLevel::Info,
                MessageId::ChipIdSkipped,
                Params::new()
                    .with_text("chip", chip.name.clone())
                    .with_text("family", check.family.label())
                    .with_text(
                        "note",
                        check
                            .note
                            .clone()
                            .unwrap_or_else(|| "该芯片不提供标准 ID".into()),
                    )
                    .with_u64("elapsed_ms", elapsed_ms),
            );
            self.emit_simple_operation_result(OperationId::VerifyChipId, true, elapsed_ms, None);
        }
    }

    pub(crate) fn cmd_blank_check(&mut self, range: ByteRange) {
        let failure = MessageId::BlankCheckFailed;
        let chip = match self.session_chip_for(failure) {
            Ok(chip) => chip,
            Err(error) => {
                self.emit_error(error);
                return;
            }
        };
        if let Err(error) = self.begin_operation(OperationId::BlankCheck) {
            self.emit_error(error);
            return;
        }
        let mut progress = progress_callback(self.events.clone(), OperationId::BlankCheck, &chip);
        let outcome = {
            let session = self.session.as_mut().expect("session checked");
            session.programmer.blank_check(&chip, range, &mut progress)
        };
        self.clear_cancel();
        let error_params = Params::new()
            .with_text("chip", chip.name.clone())
            .with_range("range", range)
            .with_bool("simulator", self.is_simulator());
        let (summary, error) =
            self.finish_core_outcome(OperationId::BlankCheck, outcome, failure, error_params);
        self.emit_operation_notes(&summary);
        if error.is_none() {
            self.emit_log(
                LogLevel::Info,
                MessageId::BlankCheckPassed,
                Params::new()
                    .with_range("range", range)
                    .with_u64("bytes_read", summary.bytes_read)
                    .with_u64("bytes_written", 0)
                    .with_u64("bytes_erased", 0)
                    .with_u64("elapsed_ms", summary.elapsed_ms),
            );
        }
    }

    pub(crate) fn cmd_pattern_check(&mut self, request: PatternCheckRequest) {
        let failure = MessageId::PatternCheckFailed;
        let chip = match self.session_chip_for(failure) {
            Ok(chip) => chip,
            Err(error) => {
                self.emit_error(error);
                return;
            }
        };
        if let Err(error) = self.begin_operation(OperationId::PatternCheck) {
            self.emit_error(error);
            return;
        }
        let PatternCheckRequest { range, pattern } = request;
        let mut progress = progress_callback(self.events.clone(), OperationId::PatternCheck, &chip);
        let outcome = {
            let session = self.session.as_mut().expect("session checked");
            session
                .programmer
                .pattern_check(&chip, range, pattern, &mut progress)
        };
        self.clear_cancel();
        let error_params = Params::new()
            .with_text("chip", chip.name.clone())
            .with_range("range", range)
            .with_text("pattern", pattern.label())
            .with_bool("simulator", self.is_simulator());
        let (summary, error) =
            self.finish_core_outcome(OperationId::PatternCheck, outcome, failure, error_params);
        self.emit_operation_notes(&summary);
        if error.is_none() {
            self.emit_log(
                LogLevel::Info,
                MessageId::PatternCheckPassed,
                Params::new()
                    .with_range("range", range)
                    .with_text("pattern", pattern.label())
                    .with_u64("bytes_read", summary.bytes_read)
                    .with_u64("bytes_written", 0)
                    .with_u64("bytes_erased", 0)
                    .with_u64("elapsed_ms", summary.elapsed_ms),
            );
        }
    }

    pub(crate) fn cmd_read_security_register(&mut self, index: usize) {
        let failure = MessageId::SecurityRegisterReadFailed;
        let chip = match self.session_chip_for(failure) {
            Ok(chip) => chip,
            Err(error) => {
                let reason = if self.session.is_none() {
                    "no_session"
                } else {
                    "no_chip"
                };
                let params = error
                    .params
                    .clone()
                    .with_text("security_action", "read")
                    .with_text("security_reason", reason);
                self.emit_error(error.with_params(params));
                return;
            }
        };
        let Some(profile) = security_register_profile(&chip) else {
            self.emit_error(
                EngineError::new(ErrorCode::Unsupported, failure)
                    .with_params(
                        Params::new()
                            .with_text("chip", chip.name.clone())
                            .with_text("manufacturer", chip.manufacturer.clone())
                            .with_u64("index", index as u64)
                            .with_text("security_action", "read")
                            .with_text("security_reason", "profile_missing"),
                    )
                    .with_detail("chip has no supported security-register profile"),
            );
            return;
        };
        if index >= profile.registers.len() {
            self.emit_error(
                EngineError::new(ErrorCode::InvalidArgument, failure)
                    .with_params(
                        Params::new()
                            .with_text("chip", chip.name.clone())
                            .with_u64("index", index as u64)
                            .with_u64("register_count", profile.registers.len() as u64)
                            .with_text("security_action", "read")
                            .with_text("security_reason", "index_out_of_range"),
                    )
                    .with_detail(format!(
                        "security register index {index} out of range (chip has {})",
                        profile.registers.len()
                    )),
            );
            return;
        }
        if let Err(error) = self.begin_operation(OperationId::SecurityRegisterRead) {
            self.emit_error(error);
            return;
        }
        let started = Instant::now();
        let result = {
            let session = self.session.as_mut().expect("session checked");
            session.programmer.read_security_register(&chip, index)
        };
        self.clear_cancel();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(data) => {
                let crc = omniprog_core::crc32(&data.data);
                let view = SecurityRegisterView {
                    index: data.index,
                    number: data.number,
                    address: data.address,
                    data: Arc::from(data.data),
                    elapsed_ms,
                };
                self.emit_log(
                    LogLevel::Info,
                    MessageId::SecurityRegisterRead,
                    Params::new()
                        .with_u64("index", data.index as u64)
                        .with_u64("number", u64::from(data.number))
                        .with_u64("address", u64::from(data.address))
                        .with_u64("bytes", view.data.len() as u64)
                        .with_u64("crc32", u64::from(crc))
                        .with_u64("elapsed_ms", elapsed_ms),
                );
                self.emit(Event::SecurityRegisterRead { data: view });
                self.emit_simple_operation_result(
                    OperationId::SecurityRegisterRead,
                    true,
                    elapsed_ms,
                    None,
                );
            }
            Err(err) => {
                let error = EngineError::from_core(
                    failure,
                    Params::new()
                        .with_text("chip", chip.name.clone())
                        .with_u64("index", index as u64)
                        .with_u64("elapsed_ms", elapsed_ms),
                    &err,
                );
                self.emit_simple_operation_result(
                    OperationId::SecurityRegisterRead,
                    false,
                    elapsed_ms,
                    Some(error.clone()),
                );
                self.emit_error(error);
            }
        }
    }

    pub(crate) fn cmd_read_sfdp(&mut self) {
        let failure = MessageId::SfdpFailed;
        let chip = match self.session_chip_for(failure) {
            Ok(chip) => chip,
            Err(error) => {
                self.emit_error(error);
                return;
            }
        };
        let result = {
            let session = self.session.as_mut().expect("session checked");
            session.programmer.read_sfdp(&chip)
        };
        match result {
            Ok(sfdp) => {
                let (applied, apply_error, refined_chip) = match sfdp.apply_to_chip(&chip) {
                    Ok(refined) => {
                        if refined != chip {
                            self.revoke_tokens(TokenInvalidationReason::ChipChanged);
                            self.chip = Some(refined.clone());
                        }
                        (true, None, Some(ChipRow::from_chip(&refined)))
                    }
                    Err(err) => (false, Some(err.to_string()), None),
                };
                let mut params = Params::new()
                    .with_u64("major", u64::from(sfdp.major))
                    .with_u64("minor", u64::from(sfdp.minor))
                    .with_u64("page_size", u64::from(sfdp.page_size))
                    .with_u64("erase_ops", sfdp.erase_ops.len() as u64)
                    .with_bool("applied", applied);
                if let Some(density) = sfdp.density_bytes {
                    params = params.with_u64("density_bytes", density);
                }
                self.emit_log(LogLevel::Info, MessageId::SfdpRead, params);
                self.emit(Event::SfdpRead {
                    sfdp,
                    applied,
                    apply_error,
                    refined_chip: refined_chip.clone(),
                });
                if let Some(refined) = refined_chip {
                    self.emit(Event::ChipSelected {
                        channel: self.event_channel(),
                        chip: refined,
                        source: self.selection_source.clone(),
                    });
                }
            }
            Err(err) => {
                let error = EngineError::from_core(
                    failure,
                    Params::new().with_text("chip", chip.name.clone()),
                    &err,
                );
                self.emit_error(error);
            }
        }
    }

    pub(crate) fn cmd_scan_bad_blocks(&mut self) {
        let failure = MessageId::BadBlocksFailed;
        let chip = match self.session_chip_for(failure) {
            Ok(chip) => chip,
            Err(error) => {
                self.emit_error(error);
                return;
            }
        };
        if let Err(error) = self.begin_operation(OperationId::ScanBadBlocks) {
            self.emit_error(error);
            return;
        }
        let started = Instant::now();
        let result = {
            let session = self.session.as_mut().expect("session checked");
            session.programmer.scan_bad_blocks(&chip)
        };
        self.clear_cancel();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(blocks) => {
                self.emit_log(
                    LogLevel::Info,
                    MessageId::BadBlocksScanned,
                    Params::new()
                        .with_u64("count", blocks.len() as u64)
                        .with_uint_list("blocks", blocks.clone())
                        .with_u64("elapsed_ms", elapsed_ms),
                );
                self.emit(Event::BadBlocks {
                    blocks: blocks.clone(),
                });
                self.emit_simple_operation_result(
                    OperationId::ScanBadBlocks,
                    true,
                    elapsed_ms,
                    None,
                );
            }
            Err(err) => {
                let error = EngineError::from_core(
                    failure,
                    Params::new()
                        .with_text("chip", chip.name.clone())
                        .with_u64("elapsed_ms", elapsed_ms),
                    &err,
                );
                self.emit_simple_operation_result(
                    OperationId::ScanBadBlocks,
                    false,
                    elapsed_ms,
                    Some(error.clone()),
                );
                self.emit_error(error);
            }
        }
    }

    pub(crate) fn cmd_benchmark(&mut self) {
        let failure = MessageId::BenchmarkFailed;
        let Some(chip) = self.chip.clone() else {
            self.emit_error(missing_chip_error(failure));
            return;
        };
        if self.session.is_none() {
            self.emit_error(missing_session_error(failure));
            return;
        }
        if chip.size_bytes == 0 {
            self.emit_error(
                EngineError::new(ErrorCode::InvalidArgument, failure)
                    .with_params(Params::new().with_text("failure_reason", "zero_capacity"))
                    .with_detail("chip size is 0"),
            );
            return;
        }
        let layout = match ImageLayout::for_chip(&chip) {
            Ok(layout) => layout,
            Err(err) => {
                self.clear_cancel();
                let error = EngineError::from_core(
                    failure,
                    Params::new().with_text("chip", chip.name.clone()),
                    &err,
                );
                self.emit_simple_operation_result(
                    OperationId::Benchmark,
                    false,
                    0,
                    Some(error.clone()),
                );
                self.emit_error(error);
                return;
            }
        };
        let mut buffers = match DualBuffer::new(layout) {
            Ok(buffers) => buffers,
            Err(err) => {
                self.clear_cancel();
                let error = EngineError::from_core(
                    failure,
                    Params::new().with_text("chip", chip.name.clone()),
                    &err,
                );
                self.emit_simple_operation_result(
                    OperationId::Benchmark,
                    false,
                    0,
                    Some(error.clone()),
                );
                self.emit_error(error);
                return;
            }
        };
        if let Err(error) = self.begin_operation(OperationId::Benchmark) {
            self.emit_error(error);
            return;
        }
        let range = ByteRange::new(0, chip.size_bytes.min(1024 * 1024));
        let mut progress = progress_callback(self.events.clone(), OperationId::Benchmark, &chip);
        let outcome = {
            let session = self.session.as_mut().expect("session checked");
            session
                .programmer
                .read(&chip, range, &mut buffers, &mut progress)
        };
        self.clear_cancel();
        let error_params = Params::new()
            .with_text("chip", chip.name.clone())
            .with_range("range", range);
        let (summary, error) =
            self.finish_core_outcome(OperationId::Benchmark, outcome, failure, error_params);
        self.emit_operation_notes(&summary);
        if error.is_none() {
            let throughput = summary
                .bytes_read
                .saturating_mul(1000)
                .checked_div(summary.elapsed_ms)
                .unwrap_or(0);
            self.emit_log(
                LogLevel::Info,
                MessageId::BenchmarkCompleted,
                Params::new()
                    .with_range("range", range)
                    .with_u64("bytes_read", summary.bytes_read)
                    .with_u64("bytes_written", 0)
                    .with_u64("bytes_erased", 0)
                    .with_u64("elapsed_ms", summary.elapsed_ms)
                    .with_u64("throughput_bytes_per_sec", throughput),
            );
        }
    }
}

fn changed_spans(old: &[u8], new: &[u8]) -> Vec<(usize, Vec<u8>)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    let len = old.len().min(new.len());
    for index in 0..len {
        if old[index] != new[index] {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(begin) = start.take() {
            spans.push((begin, new[begin..index].to_vec()));
        }
    }
    if let Some(begin) = start {
        spans.push((begin, new[begin..len].to_vec()));
    }
    if new.len() > len {
        spans.push((len, new[len..].to_vec()));
    }
    spans
}
