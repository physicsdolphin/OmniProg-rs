// SPDX-License-Identifier: GPL-3.0-or-later
//! UI-independent programmer session engine.
//!
//! The engine owns the programmer session, chip selection, read/write buffers,
//! operation state and the mutation safety gate. It is driven by typed
//! [`Command`] values and reports typed [`Event`] values through
//! [`Engine`]'s receiver.
//!
//! # Design invariants
//!
//! * **No localized prose.** Logs and errors carry a stable [`MessageId`] plus
//!   structured [`Params`]; raw OS/USB/protocol error text is kept only as
//!   `technical_detail`/`detail`.
//! * **Explicit simulator only.** `ConnectReal` failures never fall back to
//!   the mock programmer. `ConnectMock` marks the connection, operation results
//!   and prepared operations with `simulator = true`.
//! * **Prepared single-use mutation tokens.** Every chip mutation (write,
//!   erase, raw SPI, security-register/OTP write or erase, copy to the second
//!   chip) must pass `Command::Prepare` and then `Command::Execute` with the
//!   issued [`OperationToken`]. A token is bound to the opened session,
//!   device/model/firmware identity, device policy, resolved channel, chip
//!   identity and geometry, settings, range and buffer revision. Any change
//!   invalidates it; consuming it removes it before execution, so a second
//!   `Execute` fails.
//! * **Re-detection before mutation.** `Prepare` and `Execute` both re-read the
//!   chip ID through the core detection API and refuse a mismatch with the
//!   selected model. All XTW-5/XTW-5F models and firmware versions are
//!   treated as supported; mutation policy is allowed by default.
//! * **Indeterminate state.** Cancellation, timeout or disconnect during a
//!   mutation marks the affected range/register indeterminate and blocks new
//!   mutations until a re-detection succeeds.
//! * **Revisioned buffers.** Edits emit incremental [`BufferPatch`] updates
//!   with the new revision instead of cloning full images; full snapshots are
//!   sent on creation, after mutations, and on explicit request.
//!
//! # Known gaps / TODO
//!
//! * Underlying [`omniprog_core::buffer::DualBuffer`] storage is still a flat
//!   contiguous image; engine-level revisions and patches are implemented, but
//!   true page-granular storage (loading/saving pages lazily) remains a TODO.
//! * Raw SPI mutation and OTP programming are classified and gated as
//!   mutations but their execution is not wired in this pass.
//! * Mutation re-detection re-reads JEDEC/NAND ID for SPI families; I2C
//!   EEPROM probes its base address for an ACK, while Microwire has no
//!   standard ID and relies on the manually selected geometry plus protocol
//!   errors, matching the legacy capability set.
//! * Programmer setting commands (`SetSpiSpeed`, channel, VCC, boosts,
//!   training) are applied directly and revoke pending tokens; preparing them
//!   through the token gate is a remaining TODO.
//! * Production copy is wired for XTW-5 dual-channel sessions; firmware update
//!   is wired for real XTW-5 sessions and requires reopening the device after
//!   flashing. `PreviewPlan` returns structured plan/diff data without issuing
//!   a token.

pub mod buffer;
pub mod command;
pub mod engine;
pub mod error;
pub mod event;
pub mod message;
pub mod policy;
pub mod provider;
pub mod token;
pub mod types;

mod worker;

pub use buffer::{
    BufferLayoutInfo, BufferPatch, BufferPlane, BufferSide, BufferSnapshot, BufferUpdate,
    ReadBufferSource, ReadSideSnapshot, WriteBufferSource, WriteSideSnapshot,
};
pub use command::{Command, pattern_check};
pub use engine::Engine;
pub use error::EngineError;
pub use event::{
    BufferDiffSummary, BufferResetReason, DeviceInfo, DisconnectReason, Event, OperationId,
    OperationProgress, OperationResult, OperationSummary, PlanPreviewEvent, PlanSummary,
    PreparedOperation, SecurityRegisterTarget, SecurityRegisterView, SpiTrainingAttemptSummary,
    TokenInvalidationReason,
};
pub use message::{LogEntry, LogLevel, MessageId, ParamValue, Params};
pub use policy::{
    CapabilityFlags, DeviceIdentity, DevicePolicy, MutationPolicy, ReadOnlyReason,
    Xtw5DetailIdentity, parse_xtw5_detail,
};
pub use provider::{EngineConfig, ProgrammerProvider, SystemProvider};
pub use token::{BindingMismatch, CopyBinding, OperationToken, TokenBinding, validate_binding};
pub use types::{
    BufferStateInfo, ChannelBinding, ChipFingerprint, ChipRow, ChipSelectionSource,
    DetectedIdentity, DetectionNote, DetectionOutcome, DetectionSummary, DeviceSessionInfo,
    EngineState, EraseRequest, IncrementalBufferUpdate, IndeterminateCause, IndeterminateScope,
    IndeterminateState, MockProfile, MutationKind, MutationRequest, OperationClass,
    OperationSettings, PatternCheckRequest, WriteRequest, classify_operation, classify_raw_spi,
};
