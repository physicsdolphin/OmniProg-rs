// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::buffer::{
    BufferPatch, BufferPlane, BufferSnapshot, BufferUpdate, ReadSideSnapshot, WriteSideSnapshot,
};
use crate::event::{BufferResetReason, TokenInvalidationReason};
use crate::message::{MessageId, Params};
use omniprog_core::buffer::BufferDiff;
use omniprog_core::error::Error;
use omniprog_core::image::{FillPattern, ImageLayout};
use omniprog_core::range::ByteRange;
use std::path::Path;
use std::sync::Arc;

impl Worker {
    pub(crate) fn install_buffer_for_chip(&mut self, chip: &ChipSpec) -> Result<(), EngineError> {
        match ImageLayout::for_chip(chip).and_then(DualBuffer::new) {
            Ok(buffers) => {
                self.buffers = Some(buffers);
                self.read_source = ReadBufferSource::Blank;
                self.write_source = WriteBufferSource::Blank;
                self.buffer_revision = self.buffer_revision.wrapping_add(1);
                Ok(())
            }
            Err(err) => {
                self.buffers = None;
                Err(EngineError::from_core(
                    MessageId::BufferCreated,
                    Params::new()
                        .with_text("chip", chip.name.clone())
                        .with_u64("size_bytes", chip.size_bytes),
                    &err,
                ))
            }
        }
    }

    pub(crate) fn build_snapshot(&self) -> Option<BufferSnapshot> {
        let buffers = self.buffers.as_ref()?;
        let layout = buffers.layout();
        let read = buffers.read_buffer();
        let write = buffers.write_buffer();
        let diff = buffers
            .diff(ByteRange::full(layout.main_size))
            .unwrap_or_else(|_| BufferDiff {
                range: ByteRange::full(layout.main_size),
                changed: Vec::new(),
                changed_bytes: 0,
            });
        Some(BufferSnapshot {
            channel: self.event_channel(),
            revision: self.buffer_revision,
            layout: layout.into(),
            read: ReadSideSnapshot {
                data: Arc::from(read.main()),
                spare: Arc::from(read.spare()),
                segments: read.segments().to_vec(),
                crc32: read.crc32(),
                spare_crc32: read.spare_crc32(),
                source: self.read_source.clone(),
            },
            write: WriteSideSnapshot {
                data: Arc::from(write.main()),
                spare: Arc::from(write.spare()),
                segments: write.segments().to_vec(),
                written_ranges: write.written_ranges().to_vec(),
                spare_edited: write.spare_edited(),
                crc32: write.crc32(),
                spare_crc32: write.spare_crc32(),
                source: self.write_source.clone(),
            },
            diff_ranges: diff.changed,
            diff_bytes: diff.changed_bytes,
        })
    }

    pub(crate) fn emit_buffer_reset(&mut self, reason: BufferResetReason) {
        if let Some(snapshot) = self.build_snapshot() {
            let channel = snapshot.channel;
            self.emit(Event::BufferReset {
                channel,
                reason,
                snapshot,
            });
        }
    }

    pub(crate) fn build_update(&self, patches: Vec<BufferPatch>) -> Option<BufferUpdate> {
        let buffers = self.buffers.as_ref()?;
        let layout = buffers.layout();
        let diff = buffers
            .diff(ByteRange::full(layout.main_size))
            .unwrap_or_else(|_| BufferDiff {
                range: ByteRange::full(layout.main_size),
                changed: Vec::new(),
                changed_bytes: 0,
            });
        Some(BufferUpdate {
            channel: self.event_channel(),
            revision: self.buffer_revision,
            patches,
            layout: layout.into(),
            read_segments: buffers.read_buffer().segments().to_vec(),
            write_segments: buffers.write_buffer().segments().to_vec(),
            written_ranges: buffers.write_buffer().written_ranges().to_vec(),
            spare_edited: buffers.write_buffer().spare_edited(),
            read_crc32: buffers.read_buffer().crc32(),
            write_crc32: buffers.write_buffer().crc32(),
            read_spare_crc32: buffers.read_buffer().spare_crc32(),
            write_spare_crc32: buffers.write_buffer().spare_crc32(),
            diff_ranges: diff.changed,
            diff_bytes: diff.changed_bytes,
            read_source: self.read_source.clone(),
            write_source: self.write_source.clone(),
        })
    }

    pub(crate) fn emit_buffer_update(&mut self, patches: Vec<BufferPatch>) {
        if let Some(update) = self.build_update(patches) {
            self.emit(Event::BufferUpdated { update });
        }
    }

    pub(crate) fn emit_buffer_snapshot(&mut self) {
        if let Some(snapshot) = self.build_snapshot() {
            self.emit(Event::BufferSnapshot { snapshot });
        }
    }

    pub(crate) fn cmd_request_buffer_snapshot(&mut self) {
        self.emit_buffer_snapshot();
    }

    pub(crate) fn cmd_copy_read_to_write(&mut self) {
        if self.buffers.is_none() {
            let error =
                EngineError::new(ErrorCode::InvalidArgument, MessageId::BufferCopiedToWrite)
                    .with_params(
                        Params::new().with_message_id("reason", MessageId::BufferUnavailable),
                    )
                    .with_detail("no chip buffer is available");
            self.emit_error(error);
            return;
        }
        let write_crc;
        {
            let buffers = self.buffers.as_mut().expect("buffers checked");
            buffers.copy_read_to_write();
            write_crc = buffers.write_buffer().crc32();
        }
        self.write_source = WriteBufferSource::CopiedFromRead;
        self.buffer_revision = self.buffer_revision.wrapping_add(1);
        self.revoke_tokens(TokenInvalidationReason::BufferChanged);
        self.emit_buffer_reset(BufferResetReason::CopiedReadToWrite);
        self.emit_log(
            LogLevel::Info,
            MessageId::BufferCopiedToWrite,
            Params::new()
                .with_u64("write_crc32", u64::from(write_crc))
                .with_bool("simulator", self.is_simulator()),
        );
    }

    pub(crate) fn cmd_swap_buffers(&mut self) {
        if self.buffers.is_none() {
            let error = EngineError::new(ErrorCode::InvalidArgument, MessageId::BufferEditFailed)
                .with_params(Params::new().with_message_id("reason", MessageId::BufferUnavailable))
                .with_detail("no chip buffer is available");
            self.emit_error(error);
            return;
        }
        let (read_crc, write_crc);
        {
            let buffers = self.buffers.as_mut().expect("buffers checked");
            buffers.swap_read_write();
            read_crc = buffers.read_buffer().crc32();
            write_crc = buffers.write_buffer().crc32();
        }
        self.write_source = WriteBufferSource::CopiedFromRead;
        self.read_source = ReadBufferSource::Blank;
        self.buffer_revision = self.buffer_revision.wrapping_add(1);
        self.revoke_tokens(TokenInvalidationReason::BufferChanged);
        self.emit_buffer_reset(BufferResetReason::Swapped);
        self.emit_log(
            LogLevel::Info,
            MessageId::BufferCopiedToWrite,
            Params::new()
                .with_bool("swapped", true)
                .with_u64("read_crc32", u64::from(read_crc))
                .with_u64("write_crc32", u64::from(write_crc))
                .with_bool("simulator", self.is_simulator()),
        );
    }

    pub(crate) fn cmd_edit_buffer(&mut self, plane: BufferPlane, offset: u64, data: &[u8]) {
        let Some(buffers) = self.buffers.as_ref() else {
            self.emit_buffer_error(
                MessageId::BufferEditFailed,
                ErrorCode::InvalidArgument,
                MessageId::BufferUnavailable,
                Params::new().with_text("plane", plane_name(plane)),
                "no chip buffer is available",
            );
            return;
        };
        let len = region_len(buffers, plane);
        if offset >= len {
            self.emit_buffer_error(
                MessageId::BufferEditFailed,
                ErrorCode::InvalidArgument,
                MessageId::BufferUnavailable,
                Params::new()
                    .with_text("plane", plane_name(plane))
                    .with_u64("offset", offset)
                    .with_u64("limit", len),
                "edit offset is outside the buffer",
            );
            return;
        }
        let remaining = (len - offset).min(usize::MAX as u64) as usize;
        let take = data.len().min(remaining);
        if take == 0 {
            return;
        }
        let result = write_plane(
            self.buffers.as_mut().expect("buffers checked"),
            plane,
            offset,
            &data[..take],
        );
        if let Err(err) = result {
            let error = EngineError::from_core(
                MessageId::BufferEditFailed,
                Params::new()
                    .with_text("plane", plane_name(plane))
                    .with_u64("offset", offset),
                &err,
            );
            self.emit_error(error);
            return;
        }
        self.write_source = WriteBufferSource::ManualEdit;
        self.buffer_revision = self.buffer_revision.wrapping_add(1);
        self.revoke_tokens(TokenInvalidationReason::BufferChanged);
        self.emit_buffer_update(vec![BufferPatch::data(
            BufferSide::Write,
            plane,
            offset,
            data[..take].to_vec(),
        )]);
    }

    pub(crate) fn cmd_paste_buffer(
        &mut self,
        plane: BufferPlane,
        offset: u64,
        data: &[u8],
        insert: bool,
    ) {
        if self.buffers.is_none() {
            self.emit_buffer_error(
                MessageId::BufferEditFailed,
                ErrorCode::InvalidArgument,
                MessageId::BufferUnavailable,
                Params::new().with_text("plane", plane_name(plane)),
                "no chip buffer is available",
            );
            return;
        }
        let len = region_len(self.buffers.as_ref().expect("buffers checked"), plane);
        if offset >= len {
            self.emit_buffer_error(
                MessageId::BufferEditFailed,
                ErrorCode::InvalidArgument,
                MessageId::BufferUnavailable,
                Params::new()
                    .with_text("plane", plane_name(plane))
                    .with_u64("offset", offset)
                    .with_u64("limit", len),
                "paste offset is outside the buffer",
            );
            return;
        }
        if data.is_empty() {
            return;
        }
        let remaining = (len - offset).min(usize::MAX as u64) as usize;
        let take = data.len().min(remaining);
        let new_bytes = if insert {
            let existing = region_data(self.buffers.as_ref().expect("buffers checked"), plane);
            let start = offset as usize;
            let mut tail = Vec::with_capacity(len as usize - start);
            tail.extend_from_slice(&data[..take]);
            tail.extend_from_slice(&existing[start..existing.len() - take]);
            tail
        } else {
            data[..take].to_vec()
        };
        let result = write_plane(
            self.buffers.as_mut().expect("buffers checked"),
            plane,
            offset,
            &new_bytes,
        );
        if let Err(err) = result {
            let error = EngineError::from_core(
                MessageId::BufferEditFailed,
                Params::new()
                    .with_text("plane", plane_name(plane))
                    .with_u64("offset", offset),
                &err,
            );
            self.emit_error(error);
            return;
        }
        self.write_source = WriteBufferSource::Paste { insert };
        self.buffer_revision = self.buffer_revision.wrapping_add(1);
        self.revoke_tokens(TokenInvalidationReason::BufferChanged);
        self.emit_buffer_update(vec![BufferPatch::data(
            BufferSide::Write,
            plane,
            offset,
            new_bytes,
        )]);
        let clipped = take < data.len();
        self.emit_log(
            LogLevel::Info,
            if insert {
                MessageId::BufferInserted
            } else {
                MessageId::BufferPasted
            },
            Params::new()
                .with_text("plane", plane_name(plane))
                .with_u64("offset", offset)
                .with_u64("len", take as u64)
                .with_u64("source_len", data.len() as u64)
                .with_bool("clipped", clipped),
        );
    }

    pub(crate) fn cmd_fill_buffer(
        &mut self,
        plane: BufferPlane,
        range: ByteRange,
        pattern: FillPattern,
        seed: u64,
    ) {
        let Some(buffers) = self.buffers.as_ref() else {
            self.emit_buffer_error(
                MessageId::BufferEditFailed,
                ErrorCode::InvalidArgument,
                MessageId::BufferUnavailable,
                Params::new().with_text("plane", plane_name(plane)),
                "no chip buffer is available",
            );
            return;
        };
        let len = region_len(buffers, plane);
        if let Err(err) = range.validate(len, "fill") {
            let error = EngineError::from_core(
                MessageId::BufferEditFailed,
                Params::new()
                    .with_text("plane", plane_name(plane))
                    .with_range("range", range)
                    .with_u64("limit", len),
                &err,
            );
            self.emit_error(error);
            return;
        }
        if range.len == 0 {
            self.emit_buffer_error(
                MessageId::BufferEditFailed,
                ErrorCode::InvalidArgument,
                MessageId::BufferUnavailable,
                Params::new()
                    .with_text("plane", plane_name(plane))
                    .with_range("range", range),
                "fill length must be non-zero",
            );
            return;
        }
        let result = match plane {
            BufferPlane::Main => self
                .buffers
                .as_mut()
                .expect("buffers checked")
                .write_buffer_mut()
                .fill_pattern(range, pattern, seed),
            BufferPlane::Spare => self
                .buffers
                .as_mut()
                .expect("buffers checked")
                .write_buffer_mut()
                .fill_spare_pattern(range, pattern, seed),
        };
        let filled = match result {
            Ok(filled) => filled,
            Err(err) => {
                let error = EngineError::from_core(
                    MessageId::BufferEditFailed,
                    Params::new()
                        .with_text("plane", plane_name(plane))
                        .with_range("range", range),
                    &err,
                );
                self.emit_error(error);
                return;
            }
        };
        let patch = match pattern {
            FillPattern::Byte(value) => {
                BufferPatch::fill(BufferSide::Write, plane, filled.offset, filled.len, value)
            }
            FillPattern::Word(_) | FillPattern::Random => {
                let buffers = self.buffers.as_ref().expect("buffers checked");
                let source = match plane {
                    BufferPlane::Main => buffers.write_buffer().main(),
                    BufferPlane::Spare => buffers.write_buffer().spare(),
                };
                let start = (filled.offset as usize).min(source.len());
                let end = start.saturating_add(filled.len as usize).min(source.len());
                BufferPatch::data(
                    BufferSide::Write,
                    plane,
                    filled.offset,
                    source[start..end].to_vec(),
                )
            }
        };
        self.write_source = WriteBufferSource::Fill { pattern };
        self.buffer_revision = self.buffer_revision.wrapping_add(1);
        self.revoke_tokens(TokenInvalidationReason::BufferChanged);
        self.emit_buffer_update(vec![patch]);
        let mut params = Params::new()
            .with_text("plane", plane_name(plane))
            .with_range("range", filled);
        match pattern {
            FillPattern::Byte(value) => {
                params = params
                    .with_text("pattern", "byte")
                    .with_u64("value", u64::from(value));
            }
            FillPattern::Word(value) => {
                params = params
                    .with_text("pattern", "word")
                    .with_u64("value", u64::from(value));
            }
            FillPattern::Random => {
                params = params.with_text("pattern", "random");
            }
        }
        self.emit_log(LogLevel::Info, MessageId::BufferFilled, params);
    }

    pub(crate) fn cmd_clear_buffer(&mut self, side: Option<BufferSide>) {
        let Some(mut buffers) = self.buffers.take() else {
            self.emit_buffer_error(
                MessageId::BufferCleared,
                ErrorCode::InvalidArgument,
                MessageId::BufferUnavailable,
                Params::new(),
                "no chip buffer is available",
            );
            return;
        };
        let clear_write = matches!(side, None | Some(BufferSide::Write));
        let clear_read = matches!(side, None | Some(BufferSide::Read));
        if clear_write {
            if let Err(err) = buffers.write_buffer_mut().reset() {
                let error = EngineError::from_core(
                    MessageId::BufferCleared,
                    Params::new().with_text("side", "write"),
                    &err,
                );
                self.buffers = Some(buffers);
                self.emit_error(error);
                return;
            }
            self.write_source = WriteBufferSource::Blank;
        }
        if clear_read {
            let layout = buffers.layout();
            // Snapshot the write side before rebuilding so clearing the read
            // coverage never discards pending write data.
            let preserve = !clear_write;
            let ranges = buffers.write_buffer().written_ranges().to_vec();
            let spare_edited = buffers.write_buffer().spare_edited();
            let copied_from_read = matches!(self.write_source, WriteBufferSource::CopiedFromRead);
            let read_segments = buffers.read_buffer().segments().to_vec();
            let write_main = preserve.then(|| buffers.write_buffer().main().to_vec());
            let write_spare =
                (preserve && spare_edited).then(|| buffers.write_buffer().spare().to_vec());
            let fresh = match DualBuffer::new(layout) {
                Ok(fresh) => fresh,
                Err(err) => {
                    let error = EngineError::from_core(
                        MessageId::BufferCleared,
                        Params::new().with_text("side", "read"),
                        &err,
                    );
                    self.buffers = Some(buffers);
                    self.emit_error(error);
                    return;
                }
            };
            buffers = fresh;
            if let Some(write_main) = write_main {
                let mut ranges = ranges;
                if ranges.is_empty() && !matches!(self.write_source, WriteBufferSource::Blank) {
                    ranges = if copied_from_read && !read_segments.is_empty() {
                        read_segments
                    } else {
                        vec![ByteRange::new(0, layout.main_size)]
                    };
                }
                for range in ranges {
                    let Some(end) = range.end() else { continue };
                    if range.len == 0
                        || end > layout.main_size
                        || range.offset > usize::MAX as u64
                        || end > usize::MAX as u64
                    {
                        continue;
                    }
                    let data = &write_main[range.offset as usize..end as usize];
                    let _ = buffers.write_buffer_mut().write_range(range.offset, data);
                }
                if let Some(spare) = write_spare {
                    let _ = buffers.write_buffer_mut().write_spare(0, &spare);
                }
            }
            self.read_source = ReadBufferSource::Blank;
        }
        self.buffers = Some(buffers);
        self.buffer_revision = self.buffer_revision.wrapping_add(1);
        self.emit_buffer_reset(BufferResetReason::Cleared);
        let side_name = match side {
            None => "all",
            Some(BufferSide::Read) => "read",
            Some(BufferSide::Write) => "write",
        };
        self.emit_log(
            LogLevel::Info,
            MessageId::BufferCleared,
            Params::new()
                .with_text("side", side_name)
                .with_bool("simulator", self.is_simulator()),
        );
    }

    pub(crate) fn cmd_load_file(&mut self, path: &Path, offset: u64) {
        let file_name = file_display_name(path);
        let Some(buffers) = self.buffers.as_mut() else {
            self.emit_buffer_error(
                MessageId::FileLoadFailed,
                ErrorCode::InvalidArgument,
                MessageId::BufferUnavailable,
                Params::new()
                    .with_text("file", file_name)
                    .with_u64("offset", offset),
                "no chip buffer is available",
            );
            return;
        };
        let ranges = match buffers.write_buffer_mut().load_file(path, offset) {
            Ok(ranges) => ranges,
            Err(err) => {
                let error = EngineError::from_core(
                    MessageId::FileLoadFailed,
                    Params::new()
                        .with_text("file", file_name)
                        .with_text("path", path.display().to_string())
                        .with_u64("offset", offset),
                    &err,
                );
                self.emit_error(error);
                return;
            }
        };
        let buffers = self.buffers.as_ref().expect("buffers checked");
        let mut patches = Vec::with_capacity(ranges.len());
        for range in &ranges {
            if range.len == 0 {
                continue;
            }
            if let Ok(data) = buffers.write_buffer().get(range.offset, range.len as usize) {
                patches.push(BufferPatch::data(
                    BufferSide::Write,
                    BufferPlane::Main,
                    range.offset,
                    data.to_vec(),
                ));
            }
        }
        let total: u64 = ranges.iter().map(|range| range.len).sum();
        let crc = buffers.write_buffer().crc32();
        self.write_source = WriteBufferSource::File {
            name: file_name.clone(),
            offset,
        };
        self.buffer_revision = self.buffer_revision.wrapping_add(1);
        self.revoke_tokens(TokenInvalidationReason::BufferChanged);
        self.emit_buffer_update(patches);
        self.emit_log(
            LogLevel::Info,
            MessageId::FileLoaded,
            Params::new()
                .with_text("file", file_name.clone())
                .with_text("path", path.display().to_string())
                .with_u64("offset", offset)
                .with_u64("bytes", total)
                .with_u64("ranges", ranges.len() as u64)
                .with_u64("write_crc32", u64::from(crc)),
        );
    }

    pub(crate) fn cmd_save_file(&mut self, path: &Path, range: ByteRange, source: BufferSide) {
        let file_name = file_display_name(path);
        let Some(buffers) = self.buffers.as_ref() else {
            self.emit_buffer_error(
                MessageId::FileSaveFailed,
                ErrorCode::InvalidArgument,
                MessageId::BufferUnavailable,
                Params::new()
                    .with_text("file", file_name)
                    .with_text("source", side_param(source))
                    .with_range("range", range),
                "no chip buffer is available",
            );
            return;
        };
        let hex = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("hex") || extension.eq_ignore_ascii_case("ihex")
            });
        let (range_crc, result) = match source {
            BufferSide::Read => (
                buffers.read_buffer().crc32_range(range).ok(),
                buffers.read_buffer().save_file(path, range, hex),
            ),
            BufferSide::Write => (
                buffers.write_buffer().crc32_range(range).ok(),
                buffers.write_buffer().save_file(path, range, hex),
            ),
        };
        match result {
            Ok(()) => {
                let mut params = Params::new()
                    .with_text("file", file_name)
                    .with_text("path", path.display().to_string())
                    .with_text("source", side_param(source))
                    .with_range("range", range);
                if let Some(crc) = range_crc {
                    params = params.with_u64("crc32", u64::from(crc));
                }
                self.emit_log(LogLevel::Info, MessageId::FileSaved, params);
            }
            Err(err) => {
                let error = EngineError::from_core(
                    MessageId::FileSaveFailed,
                    Params::new()
                        .with_text("file", file_name)
                        .with_text("path", path.display().to_string())
                        .with_text("source", side_param(source))
                        .with_range("range", range),
                    &err,
                );
                self.emit_error(error);
            }
        }
    }

    pub(crate) fn cmd_save_backup(&mut self, dir: &Path) {
        let Some(backup) = self.last_backup.as_ref() else {
            self.emit_buffer_error(
                MessageId::BackupSaveFailed,
                ErrorCode::NotFound,
                MessageId::NotFound,
                Params::new(),
                "no captured backup is available",
            );
            return;
        };
        match save_backup_files(backup, dir) {
            Ok(files) => {
                self.emit_log(
                    LogLevel::Info,
                    MessageId::BackupSaved,
                    Params::new()
                        .with_text("dir", dir.display().to_string())
                        .with_u64("files", files as u64),
                );
            }
            Err(err) => {
                let error = EngineError::new(ErrorCode::Io, MessageId::BackupSaveFailed)
                    .with_params(Params::new().with_text("dir", dir.display().to_string()))
                    .with_detail(err.to_string());
                self.emit_error(error);
            }
        }
    }

    fn emit_buffer_error(
        &mut self,
        message_id: MessageId,
        code: ErrorCode,
        reason: MessageId,
        mut params: Params,
        detail: &str,
    ) {
        params = params
            .with_message_id("reason", reason)
            .with_error_code("cause_code", code);
        let error = EngineError::new(code, message_id)
            .with_params(params)
            .with_detail(detail.to_string());
        self.emit_error(error);
    }
}

fn plane_name(plane: BufferPlane) -> &'static str {
    match plane {
        BufferPlane::Main => "main",
        BufferPlane::Spare => "spare",
    }
}

fn region_len(buffers: &DualBuffer, plane: BufferPlane) -> u64 {
    match plane {
        BufferPlane::Main => buffers.layout().main_size,
        BufferPlane::Spare => buffers.layout().spare_size(),
    }
}

fn region_data(buffers: &DualBuffer, plane: BufferPlane) -> Vec<u8> {
    match plane {
        BufferPlane::Main => buffers.write_buffer().main().to_vec(),
        BufferPlane::Spare => buffers.write_buffer().spare().to_vec(),
    }
}

fn write_plane(
    buffers: &mut DualBuffer,
    plane: BufferPlane,
    offset: u64,
    data: &[u8],
) -> Result<(), Error> {
    match plane {
        BufferPlane::Main => buffers.write_buffer_mut().write_range(offset, data),
        BufferPlane::Spare => buffers.write_buffer_mut().write_spare(offset, data),
    }
}

fn file_display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn save_backup_files(backup: &Backup, dir: &Path) -> std::io::Result<usize> {
    std::fs::create_dir_all(dir)?;
    let mut count = 0;
    for block in &backup.blocks {
        let path = dir.join(format!("block-{:08X}.bin", block.offset));
        std::fs::write(path, &block.main)?;
        count += 1;
        if let Some(spare) = &block.spare {
            let spare_path = dir.join(format!("block-{:08X}.spare.bin", block.offset));
            std::fs::write(spare_path, spare)?;
            count += 1;
        }
    }
    Ok(count)
}
