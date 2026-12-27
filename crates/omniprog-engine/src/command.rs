// SPDX-License-Identifier: GPL-3.0-or-later
//! Commands sent to the engine worker.
//!
//! Only `Prepare`/`Execute` can modify chip contents. All read, detect, verify,
//! search and buffer commands are separate and never carry a mutation flag.

use crate::buffer::{BufferPlane, BufferSide};
use crate::token::OperationToken;
use crate::types::{MockProfile, MutationRequest, PatternCheckRequest};
use omniprog_core::bus::{MemoryPattern, SpiChannelSetting, SpiSpeed, SpiVcc};
use omniprog_core::image::FillPattern;
use omniprog_core::model::ChipFamily;
use omniprog_core::range::ByteRange;
use omniprog_transport::DriverBackend;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Enumerate known programmer devices for a backend. Never opens a device.
    ListDevices {
        backend: DriverBackend,
    },
    /// Connect to a physical programmer. Failure is reported and never falls
    /// back to the simulator.
    ConnectReal {
        backend: DriverBackend,
        profile_id: String,
        device: Option<usize>,
    },
    /// Connect explicitly to the in-memory simulator. The simulator flag is
    /// carried on the connection event and every prepared operation.
    ConnectMock {
        seed_pattern: bool,
    },
    /// Connect explicitly to the in-memory simulator while reporting a
    /// specific programmer profile (XTW-5F or CH341A). The simulator flag is
    /// always set; policy comes from the connected profile.
    ConnectMockProfile {
        profile: MockProfile,
        /// Optional board profile reported for the generic simulator (legacy
        /// passes the selected CH341A board profile id).
        profile_id: Option<String>,
        seed_pattern: bool,
    },
    Disconnect,
    /// Ask the worker to re-enumerate the backend used by the live session
    /// (hotplug notification). Never reconnects automatically.
    UsbDevicesChanged,

    /// Request a snapshot of engine state.
    GetState,

    // Device configuration. These change programmer state (not chip memory);
    // applying one invalidates any pending prepared-operation tokens.
    SetSpiSpeed {
        speed: SpiSpeed,
    },
    SetSpiChannel {
        setting: SpiChannelSetting,
    },
    SetSpiVcc {
        vcc: Option<SpiVcc>,
    },
    SetWriteBoost {
        enabled: bool,
    },
    SetReadBoost {
        enabled: bool,
    },
    TrainSpi,

    // Chip database and selection.
    SearchChips {
        query: String,
        family: Option<ChipFamily>,
        limit: usize,
    },
    SelectChip {
        id: usize,
    },
    DetectChip,
    DetectFamily {
        family: ChipFamily,
    },
    ProbeI2c,

    // Read-only chip operations.
    Read {
        range: ByteRange,
    },
    Verify {
        range: ByteRange,
        fast_verify: bool,
    },
    VerifyChipId,
    BlankCheck {
        range: ByteRange,
    },
    PatternCheck(PatternCheckRequest),
    ReadSecurityRegister {
        index: usize,
    },
    ReadSfdp,
    ScanBadBlocks,
    Benchmark,

    // Buffer and file operations.
    RequestBufferSnapshot,
    CopyReadToWrite,
    SwapBuffers,
    LoadFile {
        path: PathBuf,
        offset: u64,
    },
    SaveFile {
        path: PathBuf,
        range: ByteRange,
        source: BufferSide,
    },
    EditBuffer {
        plane: BufferPlane,
        offset: u64,
        data: Vec<u8>,
    },
    PasteBuffer {
        plane: BufferPlane,
        offset: u64,
        data: Vec<u8>,
        insert: bool,
    },
    FillBuffer {
        plane: BufferPlane,
        range: ByteRange,
        pattern: FillPattern,
        seed: u64,
    },
    /// Reset the write buffer (`Some(Write)`), clear the read-buffer coverage
    /// (`Some(Read)`) or both (`None`). Never touches chip contents.
    ClearBuffer {
        side: Option<BufferSide>,
    },

    // Mutation gate.
    Prepare {
        request: MutationRequest,
    },
    /// Compute the structured plan and buffer diff for a write/erase request
    /// without re-detecting hardware or issuing an operation token.
    PreviewPlan {
        request: MutationRequest,
    },
    Execute {
        token: OperationToken,
    },

    /// Flash a firmware package to a connected real XTW-5 programmer.
    FlashFirmware {
        path: PathBuf,
    },
    /// Flash an XTW-5 firmware package without requiring an open session.
    /// Used for recovery when the device is in BOOT mode or disconnected.
    FlashFirmwareBoot {
        path: PathBuf,
        profile_id: String,
    },

    Cancel,
    SaveBackup {
        dir: PathBuf,
    },
}

impl Command {
    /// True for commands that can never modify chip contents or programmer
    /// state. Used by audits and by front ends that show a "safe" badge.
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Self::ListDevices { .. }
                | Self::GetState
                | Self::SearchChips { .. }
                | Self::DetectChip
                | Self::DetectFamily { .. }
                | Self::ProbeI2c
                | Self::Read { .. }
                | Self::Verify { .. }
                | Self::VerifyChipId
                | Self::BlankCheck { .. }
                | Self::PatternCheck(_)
                | Self::ReadSecurityRegister { .. }
                | Self::ReadSfdp
                | Self::ScanBadBlocks
                | Self::Benchmark
                | Self::RequestBufferSnapshot
                | Self::PreviewPlan { .. }
                | Self::SaveFile { .. }
                | Self::SaveBackup { .. }
                | Self::Cancel
        )
    }

    /// True for the only command family that can mutate chip contents.
    pub fn can_mutate_chip(&self) -> bool {
        matches!(self, Self::Execute { .. })
    }
}

/// Convenience constructor for a memory-pattern check command.
pub fn pattern_check(range: ByteRange, pattern: MemoryPattern) -> Command {
    Command::PatternCheck(PatternCheckRequest { range, pattern })
}
