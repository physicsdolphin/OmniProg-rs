// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end engine tests using the explicit mock programmer, wrapped
//! programmers for policy/failure injection, and an audit recorder.

use omniprog_core::bus::{
    BusStats, MemoryDetection, MicrowireRequest, Programmer, ProgrammerCapabilities,
    ProgrammerInfo, SpiChannelSetting, SpiChannelState, SpiSpeed,
};
use omniprog_core::database::ChipDatabase;
use omniprog_core::error::{Error, ErrorCode};
use omniprog_core::model::{ChipFamily, ChipSpec};
use omniprog_core::operation::OperationKind;
use omniprog_core::plan::PlanMode;
use omniprog_core::range::ByteRange;
use omniprog_engine::{
    BufferPatch, BufferPlane, BufferResetReason, BufferSide, Command, DetectionOutcome,
    DisconnectReason, Engine, EngineConfig, EngineError, Event, LogLevel, MessageId, MockProfile,
    MutationKind, MutationRequest, OperationClass, OperationToken, ParamValue, Params,
    PreparedOperation, ProgrammerProvider, WriteRequest, classify_operation, classify_raw_spi,
    pattern_check,
};
use omniprog_testkit::MockProgrammer;
use omniprog_testkit::samples::spi_nor_chip;
use omniprog_transport::{DeviceEntry, DriverBackend};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Test programmer harness
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailMode {
    Cancelled,
    Timeout,
    Disconnected,
}

impl FailMode {
    fn error(self) -> Error {
        match self {
            Self::Cancelled => Error::Cancelled,
            Self::Timeout => Error::Timeout {
                phase: "test",
                timeout_ms: 1,
            },
            Self::Disconnected => Error::Usb("device disconnected during test".into()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct FailSpec {
    opcode: u8,
    mode: FailMode,
    remaining: usize,
}

#[derive(Debug)]
struct ChannelHarness {
    setting: SpiChannelSetting,
    active: u8,
    available: [bool; 2],
    boost_capable: bool,
}

impl Default for ChannelHarness {
    fn default() -> Self {
        Self {
            setting: SpiChannelSetting::Auto,
            active: 0,
            available: [true, false],
            boost_capable: true,
        }
    }
}

#[derive(Default)]
struct HarnessShared {
    transfers: Vec<Vec<u8>>,
    speed_supported: bool,
    speed: Option<SpiSpeed>,
    channel: Option<ChannelHarness>,
    fail: Option<FailSpec>,
}

impl HarnessShared {
    fn set_fail(&mut self, opcode: u8, mode: FailMode, remaining: usize) {
        self.fail = Some(FailSpec {
            opcode,
            mode,
            remaining,
        });
    }

    fn clear_fail(&mut self) {
        self.fail = None;
    }

    fn clear_transfers(&mut self) {
        self.transfers.clear();
    }

    fn opcodes(&self) -> Vec<u8> {
        self.transfers
            .iter()
            .filter_map(|write| write.first().copied())
            .collect()
    }
}

struct HarnessProgrammer {
    inner: MockProgrammer,
    info: ProgrammerInfo,
    shared: Arc<Mutex<HarnessShared>>,
}

impl HarnessProgrammer {
    fn new(
        chip: &ChipSpec,
        info: ProgrammerInfo,
        seed: bool,
        shared: Arc<Mutex<HarnessShared>>,
    ) -> Self {
        let mut inner = MockProgrammer::for_chip(chip).expect("mock programmer for chip");
        if seed {
            inner.fill_pattern();
        }
        Self {
            inner,
            info,
            shared,
        }
    }

    fn mock_info(chip: &ChipSpec) -> ProgrammerInfo {
        let mock = MockProgrammer::for_chip(chip).expect("mock programmer for chip");
        mock.info().clone()
    }
}

impl Programmer for HarnessProgrammer {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn spi_transfer(&mut self, write: &[u8], read_len: usize) -> Result<Vec<u8>, Error> {
        {
            let mut shared = self.shared.lock().expect("harness lock");
            shared.transfers.push(write.to_vec());
            if let Some(fail) = shared.fail.as_mut()
                && write.first().copied() == Some(fail.opcode)
                && fail.remaining > 0
            {
                fail.remaining -= 1;
                let mode = fail.mode;
                if fail.remaining == 0 {
                    shared.fail = None;
                }
                return Err(mode.error());
            }
        }
        self.inner.spi_transfer(write, read_len)
    }

    fn i2c_write(&mut self, addr7: u8, data: &[u8]) -> Result<(), Error> {
        self.inner.i2c_write(addr7, data)
    }

    fn i2c_read(&mut self, addr7: u8, buf: &mut [u8]) -> Result<(), Error> {
        self.inner.i2c_read(addr7, buf)
    }

    fn i2c_write_read(&mut self, addr7: u8, write: &[u8], read: &mut [u8]) -> Result<(), Error> {
        self.inner.i2c_write_read(addr7, write, read)
    }

    fn i2c_probe(&mut self, addr7: u8) -> Result<bool, Error> {
        self.inner.i2c_probe(addr7)
    }

    fn microwire_transfer(&mut self, request: &MicrowireRequest) -> Result<Vec<u16>, Error> {
        self.inner.microwire_transfer(request)
    }

    fn microwire_ready(&mut self) -> Result<bool, Error> {
        self.inner.microwire_ready()
    }

    fn supports_spi_speed(&self) -> bool {
        self.shared.lock().expect("harness lock").speed_supported
    }

    fn set_spi_speed(&mut self, speed: SpiSpeed) -> Result<(), Error> {
        let mut shared = self.shared.lock().expect("harness lock");
        if !shared.speed_supported {
            return Err(Error::Unsupported(
                "programmer does not support SPI speed".into(),
            ));
        }
        shared.speed = Some(speed);
        Ok(())
    }

    fn supports_spi_channel_selection(&self) -> bool {
        self.shared.lock().expect("harness lock").channel.is_some()
    }

    fn spi_channel_state(&self) -> Option<SpiChannelState> {
        self.shared
            .lock()
            .expect("harness lock")
            .channel
            .as_ref()
            .map(|channel| SpiChannelState {
                setting: channel.setting,
                active: channel.active,
                available: channel.available,
                boost_capable: channel.boost_capable,
            })
    }

    fn set_spi_channel(&mut self, setting: SpiChannelSetting) -> Result<(), Error> {
        let mut shared = self.shared.lock().expect("harness lock");
        let Some(channel) = shared.channel.as_mut() else {
            return Err(Error::Unsupported(
                "programmer does not support SPI channel selection".into(),
            ));
        };
        channel.setting = setting;
        channel.active = match setting {
            SpiChannelSetting::Auto => {
                if channel.available[0] {
                    0
                } else if channel.available[1] {
                    1
                } else {
                    0
                }
            }
            SpiChannelSetting::Fixed(index) => index.min(1),
        };
        Ok(())
    }

    fn now(&mut self) -> Duration {
        self.inner.now()
    }

    fn detect_memory(&mut self) -> Result<MemoryDetection, Error> {
        let id = self.inner.spi_transfer(&[0x9F], 3)?;
        Ok(MemoryDetection {
            family: ChipFamily::SpiNor,
            id: Some(id),
            notes: Vec::new(),
        })
    }

    fn delay(&mut self, duration: Duration) {
        self.inner.delay(duration);
    }

    fn stats(&self) -> BusStats {
        self.inner.stats()
    }

    fn reset_stats(&mut self) {
        self.inner.reset_stats();
    }

    fn close(&mut self) -> Result<(), Error> {
        self.inner.close()
    }
}

type RealOpen = Arc<dyn Fn() -> Result<Box<dyn Programmer>, EngineError> + Send + Sync>;
type MockOpen =
    Arc<dyn Fn(&ChipSpec, bool) -> Result<Box<dyn Programmer>, EngineError> + Send + Sync>;

#[derive(Clone)]
struct TestProvider {
    real: RealOpen,
    mock: MockOpen,
    real_calls: Arc<AtomicUsize>,
    mock_calls: Arc<AtomicUsize>,
}

impl TestProvider {
    fn new<F, G>(real: F, mock: G) -> Self
    where
        F: Fn() -> Result<Box<dyn Programmer>, EngineError> + Send + Sync + 'static,
        G: Fn(&ChipSpec, bool) -> Result<Box<dyn Programmer>, EngineError> + Send + Sync + 'static,
    {
        Self {
            real: Arc::new(real),
            mock: Arc::new(mock),
            real_calls: Arc::new(AtomicUsize::new(0)),
            mock_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn default_mock() -> Self {
        let mock_calls = Arc::new(AtomicUsize::new(0));
        let inner_calls = Arc::clone(&mock_calls);
        Self {
            real: Arc::new(|| {
                Err(EngineError::new(
                    ErrorCode::DeviceNotFound,
                    MessageId::ConnectionFailed,
                ))
            }),
            mock: Arc::new(move |chip, seed| {
                inner_calls.fetch_add(1, Ordering::SeqCst);
                let mut mock = MockProgrammer::for_chip(chip).map_err(|err| {
                    EngineError::from_core(MessageId::MockConnected, Params::new(), &err)
                })?;
                if seed {
                    mock.fill_pattern();
                }
                Ok(Box::new(mock))
            }),
            real_calls: Arc::new(AtomicUsize::new(0)),
            mock_calls,
        }
    }
}

impl ProgrammerProvider for TestProvider {
    fn list_devices(&self, _backend: DriverBackend) -> Result<Vec<DeviceEntry>, EngineError> {
        Ok(Vec::new())
    }

    fn open_real(
        &self,
        _backend: DriverBackend,
        _device: Option<usize>,
        _profile_id: &str,
    ) -> Result<Box<dyn Programmer>, EngineError> {
        self.real_calls.fetch_add(1, Ordering::SeqCst);
        (self.real)()
    }

    fn open_mock(
        &self,
        chip: &ChipSpec,
        seed_pattern: bool,
    ) -> Result<Box<dyn Programmer>, EngineError> {
        self.mock_calls.fetch_add(1, Ordering::SeqCst);
        (self.mock)(chip, seed_pattern)
    }
}

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

fn spawn(provider: TestProvider) -> Engine {
    Engine::spawn_with(provider, EngineConfig::default())
}

fn send_collect<F>(engine: &Engine, command: Command, done: F) -> Vec<Event>
where
    F: Fn(&Event) -> bool,
{
    let _ = engine.drain_events();
    assert!(engine.send(command), "worker channel should be open");
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Some(event) = engine.recv_timeout(remaining) else {
            panic!("timed out waiting for event; collected {events:#?}");
        };
        let finished = done(&event);
        events.push(event);
        if finished {
            break;
        }
    }
    while let Some(event) = engine.recv_timeout(Duration::from_millis(25)) {
        events.push(event);
    }
    events
}

fn is_error(event: &Event, expected: MessageId) -> bool {
    matches!(event, Event::Error(error) if error.message_id == expected)
}

fn first_error(events: &[Event]) -> Option<&EngineError> {
    events.iter().find_map(Event::as_error)
}

fn connect_mock(engine: &Engine) -> Vec<Event> {
    send_collect(
        engine,
        Command::ConnectMock { seed_pattern: true },
        |event| matches!(event, Event::BufferReset { .. }),
    )
}

fn small_chip_id(db: &ChipDatabase) -> usize {
    db.chips()
        .iter()
        .filter(|chip| {
            chip.family == omniprog_core::model::ChipFamily::SpiNor
                && chip.writable
                && chip.is_supported()
                && chip.jedec_id.is_some()
                && chip.size_bytes >= 4096
        })
        .min_by_key(|chip| chip.size_bytes)
        .map(|chip| chip.id)
        .expect("bundled database has a small writable SPI NOR chip")
}

fn select_small_chip(engine: &Engine, db: &ChipDatabase) -> usize {
    let id = small_chip_id(db);
    send_collect(engine, Command::SelectChip { id }, |event| {
        matches!(event, Event::BufferReset { .. })
    });
    id
}

fn write_request(range: ByteRange) -> MutationRequest {
    MutationRequest::Write(WriteRequest {
        range,
        verify: true,
        differential: false,
        skip_blank: false,
        fast_verify: false,
    })
}

fn prepare(engine: &Engine, request: MutationRequest) -> Vec<Event> {
    send_collect(engine, Command::Prepare { request }, |event| {
        matches!(event, Event::Prepared(_)) || matches!(event, Event::Error(_))
    })
}

fn prepared_operation(events: &[Event]) -> &PreparedOperation {
    events
        .iter()
        .find_map(|event| match event {
            Event::Prepared(prepared) => Some(prepared.as_ref()),
            _ => None,
        })
        .expect("prepare should emit Prepared")
}

fn execute(engine: &Engine, token: OperationToken) -> Vec<Event> {
    send_collect(engine, Command::Execute { token }, |event| {
        matches!(event, Event::OperationFinished(_))
            || is_error(event, MessageId::MutationBlockedTokenInvalid)
            || matches!(event, Event::Error(error) if error.message_id != MessageId::WriteCompleted)
    })
}

fn is_mutating_opcode(opcode: u8) -> bool {
    matches!(
        opcode,
        0x02 | 0x06 | 0x04 | 0x20 | 0x52 | 0xD8 | 0xC7 | 0x01 | 0xB7 | 0xE9 | 0x17
    )
}

fn params_contain_cjk(params: &Params) -> bool {
    fn value_has_cjk(value: &ParamValue) -> bool {
        match value {
            ParamValue::Text(text) => text.chars().any(is_cjk),
            ParamValue::TextList(list) => list.iter().any(|text| text.chars().any(is_cjk)),
            ParamValue::Bytes(_)
            | ParamValue::UInt(_)
            | ParamValue::Int(_)
            | ParamValue::Bool(_)
            | ParamValue::Range(_)
            | ParamValue::UintList(_)
            | ParamValue::RangeList(_)
            | ParamValue::Channel(_)
            | ParamValue::ErrorCode(_)
            | ParamValue::MessageId(_) => false,
        }
    }
    fn is_cjk(c: char) -> bool {
        matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
    }
    params.iter().any(|(_, value)| value_has_cjk(value))
}

fn assert_logs_are_semantic(events: &[Event]) {
    for event in events {
        if let Some(entry) = event.as_log() {
            assert!(
                entry.message_id.as_str().starts_with("omniprog."),
                "unexpected message id {}",
                entry.message_id.as_str()
            );
            assert!(
                !params_contain_cjk(&entry.params),
                "log params must not contain localized prose: {entry:?}"
            );
        }
        if let Some(error) = event.as_error() {
            assert!(error.message_id.as_str().starts_with("omniprog."));
            assert!(
                !params_contain_cjk(&error.params),
                "error params must not contain localized prose: {error:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Explicit mock / no silent fallback
// ---------------------------------------------------------------------------

#[test]
fn real_connect_failure_never_falls_back_to_mock() {
    let calls = Arc::new(AtomicUsize::new(0));
    let open_calls = Arc::clone(&calls);
    let provider = TestProvider::new(
        move || {
            open_calls.fetch_add(1, Ordering::SeqCst);
            Err(
                EngineError::new(ErrorCode::DeviceNotFound, MessageId::ConnectionFailed)
                    .with_detail("injected missing hardware"),
            )
        },
        |_chip, _seed| unreachable!("mock must never be opened for a real connect"),
    );
    let mock_calls = Arc::clone(&provider.mock_calls);
    let engine = spawn(provider);
    let events = send_collect(
        &engine,
        Command::ConnectReal {
            backend: DriverBackend::Xtw5,
            profile_id: "xtw5".into(),
            device: None,
        },
        |event| matches!(event, Event::Disconnected { .. }),
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(mock_calls.load(Ordering::SeqCst), 0);
    assert!(events.iter().any(
        |event| matches!(event, Event::Error(error) if error.code == ErrorCode::DeviceNotFound)
    ));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Connected { .. }))
    );
    assert!(!events.iter().any(|event| {
        event
            .as_log()
            .is_some_and(|log| log.message_id == MessageId::MockConnected)
    }));
    let state_events = send_collect(&engine, Command::GetState, |event| {
        matches!(event, Event::State(_))
    });
    let state = state_events
        .iter()
        .find_map(|event| match event {
            Event::State(state) => Some(state.as_ref()),
            _ => None,
        })
        .expect("state snapshot");
    assert!(state.session.is_none());
    assert!(state.chip.is_none());
}

#[test]
fn explicit_mock_connection_is_clearly_marked() {
    let engine = spawn(TestProvider::default_mock());
    let events = connect_mock(&engine);
    let connected = events
        .iter()
        .find_map(|event| match event {
            Event::Connected {
                session, buffer, ..
            } => Some((session, buffer)),
            _ => None,
        })
        .expect("mock connect emits Connected");
    assert!(connected.0.identity.simulator);
    assert_eq!(connected.0.identity.programmer_id, "mock");
    assert!(connected.1.is_some());
    assert!(events.iter().any(|event| {
        event.as_log().is_some_and(|log| {
            log.message_id == MessageId::MockConnected
                && log.params.get("simulator") == Some(&ParamValue::Bool(true))
        })
    }));
    let state_events = send_collect(&engine, Command::GetState, |event| {
        matches!(event, Event::State(_))
    });
    let state = state_events
        .iter()
        .find_map(|event| match event {
            Event::State(state) => Some(state.as_ref()),
            _ => None,
        })
        .unwrap();
    let session = state.session.as_ref().expect("session");
    assert!(session.identity.simulator);
    assert!(session.policy.mutation_allowed());
    assert_eq!(
        state.selection_source,
        omniprog_engine::ChipSelectionSource::Manual
    );
}

// ---------------------------------------------------------------------------
// Mutation gate: prepare/execute, single use, invalidation
// ---------------------------------------------------------------------------

#[test]
fn prepare_execute_write_succeeds_and_token_is_single_use() {
    let db = ChipDatabase::bundled().unwrap();
    let engine = spawn(TestProvider::default_mock());
    connect_mock(&engine);
    let chip_id = select_small_chip(&engine, &db);
    let chip = db.get(chip_id).unwrap().clone();
    let range = ByteRange::new(0, 16);
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![0x00; 16],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let prep_events = prepare(&engine, write_request(range));
    let prepared = prepared_operation(&prep_events);
    assert!(prepared.simulator);
    assert_eq!(prepared.mutation, MutationKind::Write);
    assert_eq!(prepared.chip.id, chip.id);
    assert_eq!(prepared.range, Some(range));
    assert!(prepared.buffer_revision.is_some());
    assert!(prepared.plan.is_some());
    let diff = prepared.buffer_diff.as_ref().expect("write diff summary");
    assert_eq!(diff.changed_bytes, 16);
    assert_eq!(prepared.detected.family, chip.family);
    assert_eq!(
        prepared.detected.id.as_deref(),
        chip.jedec_id.map(|id| id.to_vec()).as_deref()
    );
    let token = prepared.token;
    assert!(
        Command::Execute { token }.can_mutate_chip(),
        "only Execute may mutate chip contents"
    );
    let exec_events = execute(&engine, token);
    assert!(
        exec_events.iter().any(|event| matches!(
            event,
            Event::OperationFinished(result) if result.operation == omniprog_engine::OperationId::Write && result.ok && result.simulator
        )),
        "write should finish ok: {exec_events:#?}"
    );
    assert!(exec_events.iter().any(|event| {
        event
            .as_log()
            .is_some_and(|log| log.message_id == MessageId::WriteCompleted)
    }));
    assert_logs_are_semantic(&exec_events);

    // Double execute must fail with token invalid and must not start another write.
    let second = execute(&engine, token);
    let error = first_error(&second).expect("second execute must fail");
    assert_eq!(error.message_id, MessageId::MutationBlockedTokenInvalid);
    assert!(!second.iter().any(|event| matches!(
        event,
        Event::OperationStarted {
            operation: omniprog_engine::OperationId::Write,
            ..
        }
    )));
}

#[test]
fn buffer_edit_invalidates_prepared_token() {
    let db = ChipDatabase::bundled().unwrap();
    let engine = spawn(TestProvider::default_mock());
    connect_mock(&engine);
    select_small_chip(&engine, &db);
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![0x00; 8],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let prep = prepare(&engine, write_request(ByteRange::new(0, 8)));
    let token = prepared_operation(&prep).token;

    let edit = send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 2,
            data: vec![0x55],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    assert!(edit.iter().any(|event| matches!(
        event,
        Event::TokensInvalidated {
            reason: omniprog_engine::TokenInvalidationReason::BufferChanged,
            ..
        }
    )));

    let exec = execute(&engine, token);
    let error = first_error(&exec).expect("stale token must fail");
    assert_eq!(error.message_id, MessageId::MutationBlockedTokenInvalid);
    assert_eq!(
        error
            .params
            .get("invalidation_reason")
            .and_then(ParamValue::as_text),
        Some("buffer_changed")
    );
    assert!(
        !exec
            .iter()
            .any(|event| matches!(event, Event::OperationStarted { .. }))
    );
}

#[test]
fn settings_channel_chip_and_session_changes_invalidate_tokens() {
    let db = ChipDatabase::bundled().unwrap();
    let shared = Arc::new(Mutex::new(HarnessShared {
        speed_supported: true,
        ..HarnessShared::default()
    }));
    let open_shared = Arc::clone(&shared);
    let provider = TestProvider::new(
        || {
            Err(EngineError::new(
                ErrorCode::DeviceNotFound,
                MessageId::ConnectionFailed,
            ))
        },
        move |chip, seed| {
            let info = HarnessProgrammer::mock_info(chip);
            Ok(Box::new(HarnessProgrammer::new(
                chip,
                info,
                seed,
                Arc::clone(&open_shared),
            )))
        },
    );
    let engine = spawn(provider);
    connect_mock(&engine);
    select_small_chip(&engine, &db);
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![0x00; 8],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );

    // Settings change invalidates.
    let prep = prepare(&engine, write_request(ByteRange::new(0, 8)));
    let token = prepared_operation(&prep).token;
    let applied = send_collect(
        &engine,
        Command::SetSpiSpeed {
            speed: SpiSpeed::Mhz9,
        },
        |event| matches!(event, Event::SpiSpeedApplied { .. }),
    );
    assert!(applied.iter().any(|event| matches!(
        event,
        Event::SpiSpeedApplied {
            speed: SpiSpeed::Mhz9,
            ok: true
        }
    )));
    assert!(applied.iter().any(|event| matches!(
        event,
        Event::TokensInvalidated {
            reason: omniprog_engine::TokenInvalidationReason::SettingsChanged,
            ..
        }
    )));
    let exec = execute(&engine, token);
    assert_eq!(
        first_error(&exec).unwrap().message_id,
        MessageId::MutationBlockedTokenInvalid
    );
    assert_eq!(
        first_error(&exec)
            .unwrap()
            .params
            .get("invalidation_reason")
            .and_then(ParamValue::as_text),
        Some("settings_changed")
    );

    // Chip selection change invalidates.
    let prep = prepare(&engine, write_request(ByteRange::new(0, 8)));
    let token = prepared_operation(&prep).token;
    let select_events = send_collect(
        &engine,
        Command::SelectChip {
            id: small_chip_id(&db),
        },
        |event| matches!(event, Event::BufferReset { .. }),
    );
    assert!(select_events.iter().any(|event| matches!(
        event,
        Event::TokensInvalidated {
            reason: omniprog_engine::TokenInvalidationReason::ChipChanged,
            ..
        }
    )));
    let exec = execute(&engine, token);
    assert_eq!(
        first_error(&exec).unwrap().message_id,
        MessageId::MutationBlockedTokenInvalid
    );

    // Session disconnect invalidates.
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![0x00; 8],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let prep = prepare(&engine, write_request(ByteRange::new(0, 8)));
    let token = prepared_operation(&prep).token;
    let disconnect = send_collect(&engine, Command::Disconnect, |event| {
        matches!(event, Event::Disconnected { .. })
    });
    assert!(disconnect.iter().any(|event| matches!(
        event,
        Event::TokensInvalidated {
            reason: omniprog_engine::TokenInvalidationReason::Disconnected,
            ..
        }
    )));
    let exec = execute(&engine, token);
    let error = first_error(&exec).unwrap();
    assert_eq!(error.message_id, MessageId::MutationBlockedTokenInvalid);
    assert_eq!(
        error
            .params
            .get("invalidation_reason")
            .and_then(ParamValue::as_text),
        Some("disconnected")
    );
}

// ---------------------------------------------------------------------------
// Erase and security-register flows through the token gate
// ---------------------------------------------------------------------------

fn security_chip(
    db: &ChipDatabase,
) -> (
    usize,
    ChipSpec,
    omniprog_core::security::SecurityRegisterProfile,
) {
    let chip = db
        .chips()
        .iter()
        .filter(|chip| {
            chip.family == omniprog_core::model::ChipFamily::SpiNor
                && chip.writable
                && chip.is_supported()
                && chip.jedec_id.is_some()
                && omniprog_core::security::security_register_profile(chip).is_some()
        })
        .min_by_key(|chip| chip.size_bytes)
        .expect("bundled database has a writable SPI NOR chip with a security-register profile");
    let profile = omniprog_core::security::security_register_profile(chip).unwrap();
    (chip.id, chip.clone(), profile)
}

#[test]
fn erase_and_security_register_mutations_require_tokens() {
    let db = ChipDatabase::bundled().unwrap();
    let engine = spawn(TestProvider::default_mock());
    connect_mock(&engine);
    select_small_chip(&engine, &db);

    let erase_range = ByteRange::new(0, 256);
    let prep = prepare(
        &engine,
        MutationRequest::Erase(omniprog_engine::EraseRequest {
            range: erase_range,
            verify: true,
            preserve_outside: true,
        }),
    );
    let prepared = prepared_operation(&prep);
    assert_eq!(prepared.mutation, MutationKind::Erase);
    assert_eq!(prepared.range, Some(erase_range));
    assert!(prepared.plan.is_some());
    assert!(prepared.buffer_diff.is_none());
    let erase = execute(&engine, prepared.token);
    assert!(
        erase.iter().any(|event| matches!(
            event,
            Event::OperationFinished(result)
                if result.operation == omniprog_engine::OperationId::Erase && result.ok
        )),
        "erase should succeed: {erase:#?}"
    );
    assert!(erase.iter().any(|event| matches!(
        event,
        Event::BufferReset {
            reason: BufferResetReason::AfterMutation,
            ..
        }
    )));
    assert!(erase.iter().any(|event| {
        event
            .as_log()
            .is_some_and(|log| log.message_id == MessageId::EraseCompleted)
    }));
    // Erase invalidated the read buffer; a fresh read observes all 0xFF.
    let read = send_collect(&engine, Command::Read { range: erase_range }, |event| {
        matches!(event, Event::Error(_))
            || event
                .as_log()
                .is_some_and(|log| log.message_id == MessageId::ReadCompleted)
    });
    assert!(read.iter().any(|event| matches!(
        event,
        Event::BufferUpdated { update }
            if update.patches.iter().any(|patch| matches!(
                patch,
                BufferPatch::Data { data, .. } if data.iter().all(|byte| *byte == 0xFF)
            ))
    )));
    // The consumed erase token cannot be replayed.
    let replay = execute(&engine, prepared.token);
    assert_eq!(
        first_error(&replay).unwrap().message_id,
        MessageId::MutationBlockedTokenInvalid
    );

    // Security-register write / erase, selected from the database profile.
    let (chip_id, chip, profile) = security_chip(&db);
    send_collect(&engine, Command::SelectChip { id: chip_id }, |event| {
        matches!(event, Event::BufferReset { .. })
    });
    let register = profile.registers[0].clone();
    let data = vec![0x00u8; register.size];
    let prep = prepare(
        &engine,
        MutationRequest::WriteSecurityRegister {
            index: 0,
            data: data.clone(),
        },
    );
    let prepared = prepared_operation(&prep);
    assert_eq!(prepared.mutation, MutationKind::SecurityRegisterWrite);
    assert!(
        prepared
            .security_register
            .as_ref()
            .is_some_and(|target| target.index == 0 && target.size == register.size)
    );
    let write = execute(&engine, prepared.token);
    assert!(
        write.iter().any(|event| matches!(
            event,
            Event::OperationFinished(result)
                if result.operation == omniprog_engine::OperationId::SecurityRegisterWrite && result.ok
        )),
        "security-register write should succeed: {write:#?}"
    );
    let written_view = write
        .iter()
        .find_map(|event| match event {
            Event::SecurityRegisterWritten { data } => Some(data.clone()),
            _ => None,
        })
        .expect("written register view");
    assert_eq!(&*written_view.data, &data[..]);
    assert!(write.iter().any(|event| {
        event
            .as_log()
            .is_some_and(|log| log.message_id == MessageId::SecurityRegisterWritten)
    }));

    let read_back = send_collect(
        &engine,
        Command::ReadSecurityRegister { index: 0 },
        |event| matches!(event, Event::SecurityRegisterRead { .. } | Event::Error(_)),
    );
    let read_view = read_back
        .iter()
        .find_map(|event| match event {
            Event::SecurityRegisterRead { data } => Some(data),
            _ => None,
        })
        .expect("security register read back");
    assert_eq!(&*read_view.data, &data[..]);

    let prep = prepare(&engine, MutationRequest::EraseSecurityRegister { index: 0 });
    let prepared = prepared_operation(&prep);
    assert_eq!(prepared.mutation, MutationKind::SecurityRegisterErase);
    let erased = execute(&engine, prepared.token);
    assert!(
        erased.iter().any(|event| matches!(
            event,
            Event::OperationFinished(result)
                if result.operation == omniprog_engine::OperationId::SecurityRegisterErase && result.ok
        )),
        "security-register erase should succeed: {erased:#?}"
    );
    let erased_view = erased
        .iter()
        .find_map(|event| match event {
            Event::SecurityRegisterErased { data } => Some(data.clone()),
            _ => None,
        })
        .expect("erased register view");
    assert_eq!(erased_view.data.len(), register.size);
    assert!(erased_view.data.iter().all(|byte| *byte == 0xFF));
    assert_eq!(chip.id, chip_id);

    // Validation failures never issue tokens.
    let bad_len = prepare(
        &engine,
        MutationRequest::WriteSecurityRegister {
            index: 0,
            data: vec![0u8; register.size + 1],
        },
    );
    assert_eq!(
        first_error(&bad_len).unwrap().message_id,
        MessageId::MutationBlockedRangeInvalid
    );
    assert!(
        !bad_len
            .iter()
            .any(|event| matches!(event, Event::Prepared(_)))
    );
    let bad_index = prepare(
        &engine,
        MutationRequest::EraseSecurityRegister {
            index: profile.registers.len(),
        },
    );
    assert_eq!(
        first_error(&bad_index).unwrap().message_id,
        MessageId::MutationBlockedRangeInvalid
    );
    assert_logs_are_semantic(&write);
    assert_logs_are_semantic(&erased);
}

#[test]
fn copy_raw_spi_and_otp_mutations_are_refused_on_writable_device() {
    let db = ChipDatabase::bundled().unwrap();
    let engine = spawn(TestProvider::default_mock());
    connect_mock(&engine);
    select_small_chip(&engine, &db);
    let requests = [
        MutationRequest::RawSpi {
            write: vec![0x02, 0, 0, 0, 0xAA],
            read_len: 0,
        },
        MutationRequest::OtpProgram {
            range: ByteRange::new(0, 4),
            data: vec![0; 4],
        },
    ];
    for request in requests {
        let kind = request.kind();
        let events = prepare(&engine, request);
        let error = first_error(&events).unwrap_or_else(|| {
            panic!("{kind:?} is gated but not wired; prepare must refuse: {events:#?}")
        });
        assert_eq!(error.code, ErrorCode::Unsupported, "{kind:?}");
        assert_eq!(
            error.message_id,
            MessageId::MutationBlockedUnsupported,
            "{kind:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Prepared(_)))
        );
    }
    // Copy-to-second-chip is now wired, but requires a programmer with
    // explicit SPI channel selection.
    let copy = prepare(
        &engine,
        MutationRequest::CopyToSecondChip {
            source_channel: 0,
            destination_channel: 1,
            verify: false,
        },
    );
    let error = first_error(&copy).expect("single-channel session must reject copy");
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert_eq!(
        error.message_id,
        MessageId::MutationBlockedUnsupportedChannel
    );
    assert!(!copy.iter().any(|event| matches!(event, Event::Prepared(_))));
}

// ---------------------------------------------------------------------------
// Read-only device policy
// ---------------------------------------------------------------------------

fn xtw5f_provider(shared: Arc<Mutex<HarnessShared>>, base_chip: ChipSpec) -> TestProvider {
    let open_shared = Arc::clone(&shared);
    TestProvider::new(
        move || {
            let chip = base_chip.clone();
            let info = ProgrammerInfo {
                id: "xtw5".into(),
                name: "XTW-5".into(),
                detail: "XTW-5 via WinUSB · 固件 XTW5F-1.1.3.8N · 型号 XTW-5F · 序列号 TEST".into(),
                capabilities: ProgrammerCapabilities::XTW5,
            };
            Ok(Box::new(HarnessProgrammer::new(
                &chip,
                info,
                true,
                Arc::clone(&open_shared),
            )))
        },
        |_chip, _seed| unreachable!("no mock fallback"),
    )
}

#[test]
fn xtw5f_device_policy_allows_mutation_kinds() {
    let db = ChipDatabase::bundled().unwrap();
    let chip = db
        .get(small_chip_id(&db))
        .expect("small chip in database")
        .clone();
    let shared = Arc::new(Mutex::new(HarnessShared::default()));
    let engine = spawn(xtw5f_provider(Arc::clone(&shared), chip));
    let connect = send_collect(
        &engine,
        Command::ConnectReal {
            backend: DriverBackend::Xtw5,
            profile_id: "xtw5".into(),
            device: None,
        },
        |event| matches!(event, Event::Connected { .. }),
    );
    let connected = connect
        .iter()
        .find_map(|event| match event {
            Event::Connected { session, .. } => Some(session),
            _ => None,
        })
        .expect("Connected");
    assert!(!connected.identity.simulator);
    assert_eq!(connected.identity.model.as_deref(), Some("XTW-5F"));
    assert_eq!(
        connected.identity.firmware.as_deref(),
        Some("XTW5F-1.1.3.8N")
    );
    assert!(connected.policy.mutation_allowed());
    assert!(connected.policy.read_only_reason().is_none());
    // Select a model so buffers and chip selection exist.
    select_small_chip(&engine, &db);
    shared.lock().unwrap().clear_transfers();

    let requests = vec![
        write_request(ByteRange::new(0, 16)),
        MutationRequest::Erase(omniprog_engine::EraseRequest {
            range: ByteRange::new(0, 16),
            verify: true,
            preserve_outside: true,
        }),
        MutationRequest::WriteSecurityRegister {
            index: 0,
            data: vec![0u8; 4],
        },
        MutationRequest::EraseSecurityRegister { index: 0 },
        MutationRequest::CopyToSecondChip {
            source_channel: 0,
            destination_channel: 1,
            verify: false,
        },
        MutationRequest::RawSpi {
            write: vec![0x02, 0, 0, 0, 0xAA],
            read_len: 0,
        },
        MutationRequest::OtpProgram {
            range: ByteRange::new(0, 4),
            data: vec![0u8; 4],
        },
    ];
    let mut write_prepared = false;
    for request in requests {
        let kind = request.kind();
        let events = prepare(&engine, request);
        assert!(
            !events.iter().any(|event| matches!(
                event,
                Event::Error(error)
                    if error.code == ErrorCode::WriteProtected
                        && error.message_id == MessageId::MutationBlockedReadOnly
            )),
            "XTW-5F mutation {kind:?} must not be blocked by a read-only policy: {events:#?}"
        );
        if kind == MutationKind::Write {
            assert!(
                prepared_operation_opt(&events).is_some(),
                "XTW-5F write prepare events: {events:#?}"
            );
            write_prepared = true;
        }
    }
    assert!(
        write_prepared,
        "XTW-5F write must be preparable without firmware allowlist gating"
    );
    let state_events = send_collect(&engine, Command::GetState, |event| {
        matches!(event, Event::State(_))
    });
    let state = state_events
        .iter()
        .find_map(|event| match event {
            Event::State(state) => Some(state.as_ref()),
            _ => None,
        })
        .unwrap();
    assert!(state.session.as_ref().unwrap().policy.mutation_allowed());

    let opcodes = shared.lock().unwrap().opcodes();
    assert!(
        !opcodes.iter().any(|opcode| is_mutating_opcode(*opcode)),
        "preparing mutations must not emit mutating bus commands: {opcodes:02x?}"
    );
}

// ---------------------------------------------------------------------------
// Channel and chip mismatch safeguards
// ---------------------------------------------------------------------------

#[test]
fn dual_channel_auto_resolves_active_channel_for_mutation() {
    let db = ChipDatabase::bundled().unwrap();
    let shared = Arc::new(Mutex::new(HarnessShared {
        channel: Some(ChannelHarness::default()),
        ..HarnessShared::default()
    }));
    let open_shared = Arc::clone(&shared);
    let provider = TestProvider::new(
        || {
            Err(EngineError::new(
                ErrorCode::DeviceNotFound,
                MessageId::ConnectionFailed,
            ))
        },
        move |chip, seed| {
            let info = HarnessProgrammer::mock_info(chip);
            Ok(Box::new(HarnessProgrammer::new(
                chip,
                info,
                seed,
                Arc::clone(&open_shared),
            )))
        },
    );
    let engine = spawn(provider);
    connect_mock(&engine);
    select_small_chip(&engine, &db);
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![0x00; 8],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let prepared_auto = prepare(&engine, write_request(ByteRange::new(0, 8)));
    let prepared_auto_op = prepared_operation(&prepared_auto);
    assert!(prepared_auto_op.channel.capable);
    assert_eq!(prepared_auto_op.channel.setting, SpiChannelSetting::Auto);
    assert_eq!(prepared_auto_op.channel.resolved, 0);
    let exec_auto = execute(&engine, prepared_auto_op.token);
    assert!(exec_auto.iter().any(|event| matches!(
        event,
        Event::OperationFinished(result) if result.ok && result.operation == omniprog_engine::OperationId::Write
    )));

    let applied = send_collect(
        &engine,
        Command::SetSpiChannel {
            setting: SpiChannelSetting::Fixed(0),
        },
        |event| matches!(event, Event::SpiChannelApplied { .. }),
    );
    assert!(
        applied
            .iter()
            .any(|event| matches!(event, Event::SpiChannelApplied { ok: true, .. }))
    );
    let prepared = prepare(&engine, write_request(ByteRange::new(0, 8)));
    let prepared = prepared_operation(&prepared);
    assert!(prepared.channel.capable);
    assert_eq!(prepared.channel.setting, SpiChannelSetting::Fixed(0));
    assert_eq!(prepared.channel.resolved, 0);
    let exec = execute(&engine, prepared.token);
    assert!(exec.iter().any(|event| matches!(
        event,
        Event::OperationFinished(result) if result.ok && result.operation == omniprog_engine::OperationId::Write
    )));
}

#[test]
fn manual_selection_mismatching_detected_chip_is_refused() {
    let db = ChipDatabase::bundled().unwrap();
    let detected_chip = {
        let mut chip = spi_nor_chip(64 * 1024, 4096, false);
        chip.jedec_id = Some([0xAA, 0xBB, 0xCC]);
        chip.name = "DETECTED25Q".into();
        chip
    };
    let open_shared = Arc::new(Mutex::new(HarnessShared::default()));
    let provider = TestProvider::new(
        || {
            Err(EngineError::new(
                ErrorCode::DeviceNotFound,
                MessageId::ConnectionFailed,
            ))
        },
        move |_requested_chip, seed| {
            let info = HarnessProgrammer::mock_info(&detected_chip);
            Ok(Box::new(HarnessProgrammer::new(
                &detected_chip,
                info,
                seed,
                Arc::clone(&open_shared),
            )))
        },
    );
    let engine = spawn(provider);
    connect_mock(&engine);
    select_small_chip(&engine, &db);
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![0x00; 8],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let events = prepare(&engine, write_request(ByteRange::new(0, 8)));
    let error = first_error(&events).expect("chip mismatch must fail prepare");
    assert_eq!(error.message_id, MessageId::MutationBlockedChipMismatch);
    assert_eq!(error.code, ErrorCode::ChipMismatch);
    assert_eq!(
        error.params.get("expected"),
        Some(&ParamValue::Bytes(
            db.get(small_chip_id(&db))
                .unwrap()
                .jedec_id
                .unwrap()
                .to_vec()
        ))
    );
    assert_eq!(
        error.params.get("actual"),
        Some(&ParamValue::Bytes(vec![0xAA, 0xBB, 0xCC]))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Prepared(_)))
    );
}

// ---------------------------------------------------------------------------
// Indeterminate state after cancel / timeout / disconnect
// ---------------------------------------------------------------------------

fn run_indeterminate_flow(
    fail_mode: FailMode,
    expected_cause: omniprog_engine::IndeterminateCause,
) {
    let db = ChipDatabase::bundled().unwrap();
    let shared = Arc::new(Mutex::new(HarnessShared::default()));
    let open_shared = Arc::clone(&shared);
    let provider = TestProvider::new(
        || {
            Err(EngineError::new(
                ErrorCode::DeviceNotFound,
                MessageId::ConnectionFailed,
            ))
        },
        move |chip, seed| {
            let info = HarnessProgrammer::mock_info(chip);
            Ok(Box::new(HarnessProgrammer::new(
                chip,
                info,
                seed,
                Arc::clone(&open_shared),
            )))
        },
    );
    let engine = spawn(provider);
    connect_mock(&engine);
    select_small_chip(&engine, &db);
    let range = ByteRange::new(0, 16);
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![0x00; 16],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let prep = prepare(&engine, write_request(range));
    let token = prepared_operation(&prep).token;
    shared.lock().unwrap().set_fail(0x02, fail_mode, 1);
    let exec = execute(&engine, token);
    let error = first_error(&exec).expect("injected failure should surface");
    assert_eq!(
        error.code,
        match fail_mode {
            FailMode::Cancelled => ErrorCode::Cancelled,
            FailMode::Timeout => ErrorCode::Timeout,
            FailMode::Disconnected => ErrorCode::Usb,
        }
    );
    let indeterminate = exec
        .iter()
        .find_map(|event| match event {
            Event::IndeterminateChanged { state: Some(state) } => Some(state),
            _ => None,
        })
        .expect("interrupted mutation must enter indeterminate state");
    assert_eq!(indeterminate.cause, expected_cause);
    assert_eq!(indeterminate.operation, MutationKind::Write);
    assert_eq!(indeterminate.affected_range(), Some(range));
    assert!(exec.iter().any(|event| matches!(
        event,
        Event::BufferReset {
            reason: BufferResetReason::AfterMutation,
            ..
        }
    )));
    assert!(exec.iter().any(|event| {
        event
            .as_log()
            .is_some_and(|log| log.message_id == MessageId::IndeterminateStateEntered)
    }));

    // Automatic retry (prepare) is blocked until a re-detect clears it.
    let retry = prepare(&engine, write_request(range));
    let blocked = first_error(&retry).expect("retry must be blocked");
    assert_eq!(blocked.message_id, MessageId::MutationBlockedIndeterminate);
    assert_eq!(blocked.code, ErrorCode::PartialState);
    assert!(
        !retry
            .iter()
            .any(|event| matches!(event, Event::Prepared(_)))
    );

    shared.lock().unwrap().clear_fail();
    let detect = send_collect(&engine, Command::DetectChip, |event| {
        matches!(event, Event::Detection { .. } | Event::Error(_))
    });
    assert!(
        detect
            .iter()
            .any(|event| matches!(event, Event::Detection { .. })),
        "detect should succeed: {detect:#?}"
    );
    assert!(
        detect
            .iter()
            .any(|event| matches!(event, Event::IndeterminateChanged { state: None }))
    );
    assert!(detect.iter().any(|event| {
        event
            .as_log()
            .is_some_and(|log| log.message_id == MessageId::IndeterminateStateCleared)
    }));
    let state_events = send_collect(&engine, Command::GetState, |event| {
        matches!(event, Event::State(_))
    });
    let state = state_events
        .iter()
        .find_map(|event| match event {
            Event::State(state) => Some(state.as_ref()),
            _ => None,
        })
        .unwrap();
    assert!(state.indeterminate.is_none());

    // Detection auto-selected the matching chip and recreated blank buffers,
    // so stage the write bytes again before retrying the same operation.
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![0x00; 16],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let reprepare = prepare(&engine, write_request(range));
    let token = prepared_operation(&reprepare).token;
    let exec = execute(&engine, token);
    assert!(exec.iter().any(|event| matches!(
        event,
        Event::OperationFinished(result) if result.ok && result.operation == omniprog_engine::OperationId::Write
    )), "final execute failed: {exec:#?}");
}

#[test]
fn cancelled_mutation_marks_state_indeterminate_until_redetect() {
    run_indeterminate_flow(
        FailMode::Cancelled,
        omniprog_engine::IndeterminateCause::Cancelled,
    );
}

#[test]
fn timed_out_mutation_marks_state_indeterminate_until_redetect() {
    run_indeterminate_flow(
        FailMode::Timeout,
        omniprog_engine::IndeterminateCause::Timeout,
    );
}

#[test]
fn disconnected_mutation_marks_state_indeterminate_until_redetect() {
    run_indeterminate_flow(
        FailMode::Disconnected,
        omniprog_engine::IndeterminateCause::Disconnected,
    );
}

// ---------------------------------------------------------------------------
// Read-only command flow audit
// ---------------------------------------------------------------------------

#[test]
fn read_only_command_flow_emits_no_mutating_bus_commands() {
    let db = ChipDatabase::bundled().unwrap();
    let shared = Arc::new(Mutex::new(HarnessShared::default()));
    let open_shared = Arc::clone(&shared);
    let provider = TestProvider::new(
        || {
            Err(EngineError::new(
                ErrorCode::DeviceNotFound,
                MessageId::ConnectionFailed,
            ))
        },
        move |chip, seed| {
            let info = HarnessProgrammer::mock_info(chip);
            Ok(Box::new(HarnessProgrammer::new(
                chip,
                info,
                seed,
                Arc::clone(&open_shared),
            )))
        },
    );
    let engine = spawn(provider);
    connect_mock(&engine);
    select_small_chip(&engine, &db);
    shared.lock().unwrap().clear_transfers();

    let mut all_events = Vec::new();
    all_events.extend(send_collect(&engine, Command::DetectChip, |event| {
        matches!(event, Event::Detection { .. } | Event::Error(_))
    }));
    let read = send_collect(
        &engine,
        Command::Read {
            range: ByteRange::new(0, 256),
        },
        |event| {
            matches!(event, Event::Error(_))
                || event
                    .as_log()
                    .is_some_and(|log| log.message_id == MessageId::ReadCompleted)
        },
    );
    assert!(
        read.iter().any(|event| matches!(
            event,
            Event::OperationFinished(result) if result.operation == omniprog_engine::OperationId::Read && result.ok
        )),
        "read should succeed: {read:#?}"
    );
    assert!(read.iter().any(|event| matches!(
        event,
        Event::BufferUpdated { update } if update.patches.iter().any(|patch| matches!(
            patch,
            BufferPatch::Data { side: BufferSide::Read, plane: BufferPlane::Main, offset: 0, data }
            if data.len() == 256
        ))
    )));
    all_events.extend(read);

    let copied = send_collect(&engine, Command::CopyReadToWrite, |event| {
        matches!(event, Event::BufferReset { .. })
    });
    all_events.extend(copied);

    let verify = send_collect(
        &engine,
        Command::Verify {
            range: ByteRange::new(0, 256),
            fast_verify: false,
        },
        |event| matches!(event, Event::OperationFinished(_)) || matches!(event, Event::Error(_)),
    );
    assert!(
        verify.iter().any(|event| matches!(
            event,
            Event::OperationFinished(result) if result.operation == omniprog_engine::OperationId::Verify && result.ok
        )),
        "verify should pass after copying read to write: {verify:#?}"
    );
    all_events.extend(verify);

    all_events.extend(send_collect(&engine, Command::VerifyChipId, |event| {
        matches!(event, Event::OperationFinished(_)) || matches!(event, Event::Error(_))
    }));
    all_events.extend(send_collect(
        &engine,
        Command::BlankCheck {
            range: ByteRange::new(0, 256),
        },
        |event| matches!(event, Event::OperationFinished(_)) || matches!(event, Event::Error(_)),
    ));
    let first_byte = ByteRange::new(0, 1);
    let pattern = omniprog_core::bus::MemoryPattern::Byte(0);
    all_events.extend(send_collect(
        &engine,
        pattern_check(first_byte, pattern),
        |event| matches!(event, Event::OperationFinished(_)) || matches!(event, Event::Error(_)),
    ));
    all_events.extend(send_collect(&engine, Command::ScanBadBlocks, |event| {
        matches!(event, Event::OperationFinished(_)) || matches!(event, Event::Error(_))
    }));

    let opcodes = shared.lock().unwrap().opcodes();
    assert!(opcodes.contains(&0x9F), "detect should issue JEDEC read");
    assert!(
        opcodes.contains(&0x03),
        "read/verify should issue read data"
    );
    assert!(
        !opcodes.iter().any(|opcode| is_mutating_opcode(*opcode)),
        "read-only flow must never emit mutating bus opcodes: {opcodes:02x?}"
    );
    assert!(
        !all_events.iter().any(|event| matches!(
            event,
            Event::OperationFinished(result) if result.operation == omniprog_engine::OperationId::Write
        )),
        "read-only flow must not run write operations"
    );
    assert_logs_are_semantic(&all_events);
}

// ---------------------------------------------------------------------------
// Revisioned / incremental buffers
// ---------------------------------------------------------------------------

#[test]
fn buffer_edits_emit_revisioned_patches_instead_of_full_snapshots() {
    let db = ChipDatabase::bundled().unwrap();
    let engine = spawn(TestProvider::default_mock());
    connect_mock(&engine);
    let chip_id = select_small_chip(&engine, &db);
    let chip = db.get(chip_id).unwrap();
    let size = chip.size_bytes;

    let snapshot_events = send_collect(&engine, Command::RequestBufferSnapshot, |event| {
        matches!(event, Event::BufferSnapshot { .. })
    });
    let initial = snapshot_events
        .iter()
        .find_map(|event| match event {
            Event::BufferSnapshot { snapshot } => Some(snapshot),
            _ => None,
        })
        .expect("snapshot");
    let initial_revision = initial.revision;
    assert_eq!(initial.layout.main_size, size);
    assert_eq!(initial.read.data.len() as u64, size);

    // Small edit: only a patch is emitted, with the new revision.
    let edit = send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 8,
            data: vec![1, 2, 3, 4],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    assert!(
        !edit
            .iter()
            .any(|event| matches!(event, Event::BufferReset { .. }))
    );
    let update = edit
        .iter()
        .find_map(|event| match event {
            Event::BufferUpdated { update } => Some(update),
            _ => None,
        })
        .unwrap();
    assert_eq!(update.revision, initial_revision + 1);
    assert_eq!(update.patches.len(), 1);
    match &update.patches[0] {
        BufferPatch::Data {
            side,
            plane,
            offset,
            data,
        } => {
            assert_eq!(*side, BufferSide::Write);
            assert_eq!(*plane, BufferPlane::Main);
            assert_eq!(*offset, 8);
            assert_eq!(&**data, &[1, 2, 3, 4]);
        }
        other => panic!("expected data patch, got {other:?}"),
    }
    assert_eq!(update.written_ranges, vec![ByteRange::new(8, 4)]);

    // Fill emits a compact Fill patch.
    let fill = send_collect(
        &engine,
        Command::FillBuffer {
            plane: BufferPlane::Main,
            range: ByteRange::new(0x20, 32),
            pattern: omniprog_core::image::FillPattern::Byte(0xAA),
            seed: 0,
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let update = fill
        .iter()
        .find_map(|event| match event {
            Event::BufferUpdated { update } => Some(update),
            _ => None,
        })
        .unwrap();
    assert_eq!(update.revision, initial_revision + 2);
    assert!(matches!(
        &update.patches[0],
        BufferPatch::Fill {
            offset: 0x20,
            len: 32,
            value: 0xAA,
            ..
        }
    ));

    // Word fill aligns an odd start down to an even offset and emits the
    // concrete byte patch so the UI does not need pattern logic.
    let word_fill = send_collect(
        &engine,
        Command::FillBuffer {
            plane: BufferPlane::Main,
            range: ByteRange::new(0x41, 4),
            pattern: omniprog_core::image::FillPattern::Word(0x1234),
            seed: 0,
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let update = word_fill
        .iter()
        .find_map(|event| match event {
            Event::BufferUpdated { update } => Some(update),
            _ => None,
        })
        .unwrap();
    match &update.patches[0] {
        BufferPatch::Data { offset, data, .. } => {
            assert_eq!(*offset, 0x40);
            assert_eq!(&**data, &[0x34, 0x12, 0x34, 0x12]);
        }
        other => panic!("expected data patch, got {other:?}"),
    }
    assert_eq!(
        update.write_source,
        omniprog_engine::WriteBufferSource::Fill {
            pattern: omniprog_core::image::FillPattern::Word(0x1234),
        }
    );

    // Random fill never produces 0xFF.
    let random_fill = send_collect(
        &engine,
        Command::FillBuffer {
            plane: BufferPlane::Main,
            range: ByteRange::new(0x60, 24),
            pattern: omniprog_core::image::FillPattern::Random,
            seed: 0x1234_5678,
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let update = random_fill
        .iter()
        .find_map(|event| match event {
            Event::BufferUpdated { update } => Some(update),
            _ => None,
        })
        .unwrap();
    match &update.patches[0] {
        BufferPatch::Data { offset, data, .. } => {
            assert_eq!(*offset, 0x60);
            assert_eq!(data.len(), 24);
            assert!(data.iter().all(|byte| *byte != 0xFF));
        }
        other => panic!("expected data patch, got {other:?}"),
    }

    // Edit at the end clips without overflowing.
    let clip = send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: size - 2,
            data: vec![9, 9, 9, 9],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let update = clip
        .iter()
        .find_map(|event| match event {
            Event::BufferUpdated { update } => Some(update),
            _ => None,
        })
        .unwrap();
    match &update.patches[0] {
        BufferPatch::Data { data, .. } => assert_eq!(&**data, &[9, 9]),
        other => panic!("expected clipped data patch, got {other:?}"),
    }

    // Whole-buffer copy emits a full reset snapshot with a new revision.
    let copy = send_collect(&engine, Command::CopyReadToWrite, |event| {
        matches!(event, Event::BufferReset { .. })
    });
    let reset = copy
        .iter()
        .find_map(|event| match event {
            Event::BufferReset {
                reason, snapshot, ..
            } => Some((*reason, snapshot)),
            _ => None,
        })
        .unwrap();
    assert_eq!(reset.0, BufferResetReason::CopiedReadToWrite);
    assert_eq!(reset.1.revision, initial_revision + 6);
}

// ---------------------------------------------------------------------------
// Semantic classification and typed messages
// ---------------------------------------------------------------------------

#[test]
fn semantic_classification_marks_all_mutation_paths() {
    assert_eq!(
        classify_operation(OperationKind::Write),
        OperationClass::Mutation(MutationKind::Write)
    );
    assert_eq!(
        classify_operation(OperationKind::Erase),
        OperationClass::Mutation(MutationKind::Erase)
    );
    assert_eq!(
        classify_operation(OperationKind::Copy),
        OperationClass::Mutation(MutationKind::CopyToSecondChip)
    );
    for read_only in [
        OperationKind::Read,
        OperationKind::Verify,
        OperationKind::BlankCheck,
        OperationKind::PatternCheck,
    ] {
        assert_eq!(classify_operation(read_only), OperationClass::ReadOnly);
    }
    assert_eq!(
        classify_raw_spi(&[0x02, 0, 0, 0, 0xAA], 0),
        OperationClass::Mutation(MutationKind::RawSpi)
    );
    assert_eq!(
        classify_raw_spi(&[0x03, 0, 0, 0], 16),
        OperationClass::Mutation(MutationKind::RawSpi)
    );
    assert_eq!(classify_raw_spi(&[], 4), OperationClass::ReadOnly);

    let requests = [
        write_request(ByteRange::new(0, 4)),
        MutationRequest::Erase(omniprog_engine::EraseRequest {
            range: ByteRange::new(0, 4),
            verify: false,
            preserve_outside: true,
        }),
        MutationRequest::WriteSecurityRegister {
            index: 0,
            data: vec![0; 4],
        },
        MutationRequest::EraseSecurityRegister { index: 0 },
        MutationRequest::CopyToSecondChip {
            source_channel: 0,
            destination_channel: 1,
            verify: false,
        },
        MutationRequest::RawSpi {
            write: vec![0x02],
            read_len: 0,
        },
        MutationRequest::OtpProgram {
            range: ByteRange::new(0, 4),
            data: vec![0; 4],
        },
    ];
    let kinds: Vec<MutationKind> = requests.iter().map(MutationRequest::kind).collect();
    assert_eq!(kinds.len(), MutationKind::ALL.len());
    for kind in MutationKind::ALL {
        assert!(kinds.contains(&kind), "missing request for {kind:?}");
    }
    for request in &requests {
        assert!(request.class().is_mutation());
        assert!(request.kind().is_chip_mutation());
    }
    assert!(MutationKind::SecurityRegisterWrite.is_otp());
    assert!(MutationKind::SecurityRegisterErase.is_otp());
    assert!(MutationKind::OtpProgram.is_otp());
    assert!(!MutationKind::Write.is_otp());

    assert!(
        !Command::Prepare {
            request: write_request(ByteRange::new(0, 4))
        }
        .can_mutate_chip()
    );
    assert!(
        Command::Read {
            range: ByteRange::new(0, 4)
        }
        .is_read_only()
    );
    assert!(
        Command::Verify {
            range: ByteRange::new(0, 4),
            fast_verify: false
        }
        .is_read_only()
    );
    assert!(Command::DetectChip.is_read_only());
    assert!(
        Command::PreviewPlan {
            request: write_request(ByteRange::new(0, 4))
        }
        .is_read_only()
    );
    assert!(
        !Command::FlashFirmware {
            path: std::path::PathBuf::from("firmware.iap")
        }
        .is_read_only()
    );
    assert!(
        !Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![1]
        }
        .is_read_only()
    );
    assert!(
        !Command::Prepare {
            request: write_request(ByteRange::new(0, 4))
        }
        .is_read_only()
    );
}

#[test]
fn typed_message_ids_and_log_params_are_stable_and_locale_free() {
    use omniprog_engine::MessageId;
    assert_eq!(
        MessageId::MockConnected.as_str(),
        "omniprog.session.mock_connected"
    );
    assert_eq!(
        MessageId::MutationBlockedReadOnly.as_str(),
        "omniprog.safety.blocked_read_only"
    );
    assert_eq!(
        MessageId::MutationBlockedTokenInvalid.as_str(),
        "omniprog.safety.blocked_token_invalid"
    );
    assert_eq!(
        MessageId::ChipDetectionUniqueMatch.as_str(),
        "omniprog.chip.detection_unique_match"
    );
    assert_eq!(
        omniprog_engine::OperationId::FirmwareUpdate.as_str(),
        "firmware_update"
    );
    assert_eq!(
        MessageId::FirmwareUpdateFailed.as_str(),
        "omniprog.device.firmware_update_failed"
    );

    let db = ChipDatabase::bundled().unwrap();
    let engine = spawn(TestProvider::default_mock());
    let connect = connect_mock(&engine);
    assert_logs_are_semantic(&connect);
    let select = send_collect(
        &engine,
        Command::SelectChip {
            id: small_chip_id(&db),
        },
        |event| matches!(event, Event::BufferReset { .. }),
    );
    assert_logs_are_semantic(&select);
    let search = send_collect(
        &engine,
        Command::SearchChips {
            query: "25Q".into(),
            family: None,
            limit: 5,
        },
        |event| matches!(event, Event::ChipSearchResults { .. }),
    );
    assert_logs_are_semantic(&search);
    let detect = send_collect(&engine, Command::DetectChip, |event| {
        matches!(event, Event::Detection { .. } | Event::Error(_))
    });
    assert_logs_are_semantic(&detect);
    if let Some(detection) = detect.iter().find_map(|event| match event {
        Event::Detection { summary, .. } => Some(summary),
        _ => None,
    }) {
        assert!(matches!(
            detection.outcome,
            DetectionOutcome::UniqueMatch
                | DetectionOutcome::MultipleCandidates
                | DetectionOutcome::NoMatch
                | DetectionOutcome::NoChip
        ));
    }
}

// ---------------------------------------------------------------------------
// Explicit simulator profiles and buffer clearing
// ---------------------------------------------------------------------------

#[test]
fn mock_profiles_report_model_identity_and_allow_mutation() {
    let db = ChipDatabase::bundled().unwrap();
    let engine = spawn(TestProvider::default_mock());
    let events = send_collect(
        &engine,
        Command::ConnectMockProfile {
            profile: MockProfile::Xtw5f,
            profile_id: None,
            seed_pattern: true,
        },
        |event| matches!(event, Event::BufferReset { .. }),
    );
    let connected = events
        .iter()
        .find_map(|event| match event {
            Event::Connected { session, .. } => Some(session.as_ref()),
            _ => None,
        })
        .expect("mock profile connect emits Connected");
    assert!(connected.identity.simulator);
    assert_eq!(connected.identity.model.as_deref(), Some("XTW-5F"));
    assert_eq!(connected.identity.firmware.as_deref(), Some("XTW5F-1.2.3"));
    assert!(connected.policy.mutation_allowed());
    assert!(connected.policy.read_only_reason().is_none());
    assert_logs_are_semantic(&events);
    select_small_chip(&engine, &db);
    let events = prepare(&engine, write_request(ByteRange::new(0, 16)));
    assert!(
        prepared_operation_opt(&events).is_some(),
        "XTW-5F mock profile must prepare a write: {events:#?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| is_error(event, MessageId::MutationBlockedReadOnly))
    );

    // The write-capable CH341A simulator profile allows a token-gated write.
    let events = send_collect(
        &engine,
        Command::ConnectMockProfile {
            profile: MockProfile::Ch341a,
            profile_id: None,
            seed_pattern: true,
        },
        |event| {
            matches!(
                event,
                Event::BufferReset { .. } | Event::BufferSnapshot { .. }
            )
        },
    );
    let connected = events
        .iter()
        .find_map(|event| match event {
            Event::Connected { session, .. } => Some(session.as_ref()),
            _ => None,
        })
        .expect("ch341a mock connect emits Connected");
    assert!(connected.identity.simulator);
    assert_eq!(connected.identity.name, "CH341A 3.3V");
    assert!(connected.policy.mutation_allowed());
    let chip_id = select_small_chip(&engine, &db);
    let chip = db.get(chip_id).unwrap();
    let range = ByteRange::new(0, 16);
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![0x00; 16],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    assert!(range.len <= chip.size_bytes);
    let events = prepare(&engine, write_request(range));
    let token = prepared_operation(&events).token;
    let events = execute(&engine, token);
    let finished = events
        .iter()
        .find_map(|event| match event {
            Event::OperationFinished(result) => Some(result),
            _ => None,
        })
        .expect("write finishes");
    assert!(
        finished.ok,
        "write on CH341A mock should succeed: {finished:?}"
    );
    assert!(finished.simulator);
}

fn prepared_operation_opt(events: &[Event]) -> Option<&PreparedOperation> {
    events.iter().find_map(|event| match event {
        Event::Prepared(prepared) => Some(prepared.as_ref()),
        _ => None,
    })
}

#[test]
fn clear_buffer_resets_sides_without_losing_the_other_side() {
    let db = ChipDatabase::bundled().unwrap();
    let engine = spawn(TestProvider::default_mock());
    connect_mock(&engine);
    select_small_chip(&engine, &db);
    // Fill some read coverage and edit the write buffer.
    send_collect(
        &engine,
        Command::Read {
            range: ByteRange::new(0, 16),
        },
        |event| matches!(event, Event::OperationFinished(_)),
    );
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![0x11, 0x22, 0x33, 0x44],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );

    // Clearing the read side keeps the pending write data and its ranges.
    let events = send_collect(
        &engine,
        Command::ClearBuffer {
            side: Some(BufferSide::Read),
        },
        |event| matches!(event, Event::BufferReset { .. }),
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Event::BufferReset {
            reason: BufferResetReason::Cleared,
            snapshot,
            ..
        } if snapshot.read.segments.is_empty()
            && snapshot.write.data[..4] == [0x11, 0x22, 0x33, 0x44]
            && !snapshot.write.written_ranges.is_empty()
    )));
    assert!(events.iter().any(|event| event.as_log().is_some_and(|log| {
        log.message_id == MessageId::BufferCleared
            && log.params.get("side") == Some(&ParamValue::Text("read".into()))
    })));

    // Clearing the write side resets it to the erased state.
    let events = send_collect(
        &engine,
        Command::ClearBuffer {
            side: Some(BufferSide::Write),
        },
        |event| matches!(event, Event::BufferReset { .. }),
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Event::BufferReset {
            reason: BufferResetReason::Cleared,
            snapshot,
            ..
        } if snapshot.write.data.iter().all(|byte| *byte == 0xFF)
            && snapshot.write.written_ranges.is_empty()
            && snapshot.read.segments.is_empty()
    )));

    // Clearing both sides resets everything in one command.
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 8,
            data: vec![0xAA, 0xBB],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    let events = send_collect(&engine, Command::ClearBuffer { side: None }, |event| {
        matches!(event, Event::BufferReset { .. })
    });
    assert!(events.iter().any(|event| matches!(
        event,
        Event::BufferReset {
            reason: BufferResetReason::Cleared,
            snapshot,
            ..
        } if snapshot.write.data.iter().all(|byte| *byte == 0xFF)
            && snapshot.write.data[8..10] == [0xFF, 0xFF]
    )));
    assert!(events.iter().any(|event| event.as_log().is_some_and(|log| {
        log.message_id == MessageId::BufferCleared
            && log.params.get("side") == Some(&ParamValue::Text("all".into()))
    })));
}

// ---------------------------------------------------------------------------
// Production copy (copy to second chip)
// ---------------------------------------------------------------------------

fn channel_mock_provider(shared: Arc<Mutex<HarnessShared>>) -> TestProvider {
    let open_shared = Arc::clone(&shared);
    TestProvider::new(
        || {
            Err(EngineError::new(
                ErrorCode::DeviceNotFound,
                MessageId::ConnectionFailed,
            ))
        },
        move |chip, seed| {
            let info = HarnessProgrammer::mock_info(chip);
            Ok(Box::new(HarnessProgrammer::new(
                chip,
                info,
                seed,
                Arc::clone(&open_shared),
            )))
        },
    )
}

fn channel_shared(available: [bool; 2]) -> Arc<Mutex<HarnessShared>> {
    Arc::new(Mutex::new(HarnessShared {
        channel: Some(ChannelHarness {
            available,
            ..ChannelHarness::default()
        }),
        ..HarnessShared::default()
    }))
}

#[test]
fn production_copy_validates_channels_and_chip_slots() {
    let db = ChipDatabase::bundled().unwrap();
    let shared = channel_shared([true, true]);
    let engine = spawn(channel_mock_provider(Arc::clone(&shared)));
    connect_mock(&engine);
    let small_id = select_small_chip(&engine, &db);
    let small_chip = db.get(small_id).unwrap().clone();

    for (source, destination) in [(2u8, 1u8), (0, 0)] {
        let events = prepare(
            &engine,
            MutationRequest::CopyToSecondChip {
                source_channel: source,
                destination_channel: destination,
                verify: false,
            },
        );
        let error = first_error(&events).expect("invalid channels must be refused");
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        assert_eq!(
            error.message_id,
            MessageId::MutationBlockedUnsupportedChannel
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Prepared(_)))
        );
    }

    // Switch to channel 1 without selecting a chip there.
    send_collect(
        &engine,
        Command::SetSpiChannel {
            setting: SpiChannelSetting::Fixed(1),
        },
        |event| matches!(event, Event::SpiChannelApplied { .. }),
    );
    let events = prepare(
        &engine,
        MutationRequest::CopyToSecondChip {
            source_channel: 1,
            destination_channel: 0,
            verify: false,
        },
    );
    assert_eq!(
        first_error(&events).unwrap().message_id,
        MessageId::MutationBlockedCopySource
    );
    let events = prepare(
        &engine,
        MutationRequest::CopyToSecondChip {
            source_channel: 0,
            destination_channel: 1,
            verify: false,
        },
    );
    assert_eq!(
        first_error(&events).unwrap().message_id,
        MessageId::MutationBlockedCopyDestination
    );

    // Non-SPI-NOR destination is rejected.
    let non_nor_id = db
        .chips()
        .iter()
        .find(|chip| chip.is_supported() && chip.family != ChipFamily::SpiNor)
        .map(|chip| chip.id)
        .expect("bundled database has a supported non-SPI-NOR chip");
    send_collect(&engine, Command::SelectChip { id: non_nor_id }, |event| {
        matches!(event, Event::BufferReset { .. })
    });
    let events = prepare(
        &engine,
        MutationRequest::CopyToSecondChip {
            source_channel: 0,
            destination_channel: 1,
            verify: false,
        },
    );
    let error = first_error(&events).unwrap();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert_eq!(error.message_id, MessageId::MutationBlockedCopyGeometry);

    // Capacity mismatch is rejected before any bus access.
    let other_nor_id = db
        .chips()
        .iter()
        .find(|chip| {
            chip.family == ChipFamily::SpiNor
                && chip.writable
                && chip.is_supported()
                && chip.jedec_id.is_some()
                && chip.size_bytes != small_chip.size_bytes
        })
        .map(|chip| chip.id)
        .expect("bundled database has another SPI NOR chip size");
    send_collect(&engine, Command::SelectChip { id: other_nor_id }, |event| {
        matches!(event, Event::BufferReset { .. })
    });
    let events = prepare(
        &engine,
        MutationRequest::CopyToSecondChip {
            source_channel: 0,
            destination_channel: 1,
            verify: false,
        },
    );
    let error = first_error(&events).unwrap();
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    assert_eq!(error.message_id, MessageId::MutationBlockedCopySizeMismatch);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Prepared(_)))
    );
    assert_logs_are_semantic(&events);
}

#[test]
fn production_copy_prepares_executes_and_restores_channel() {
    let db = ChipDatabase::bundled().unwrap();
    let shared = channel_shared([true, true]);
    let engine = spawn(channel_mock_provider(Arc::clone(&shared)));
    connect_mock(&engine);
    let chip_id = select_small_chip(&engine, &db);
    let chip = db.get(chip_id).unwrap().clone();
    send_collect(
        &engine,
        Command::SetSpiChannel {
            setting: SpiChannelSetting::Fixed(1),
        },
        |event| matches!(event, Event::SpiChannelApplied { ok: true, .. }),
    );
    send_collect(&engine, Command::SelectChip { id: chip_id }, |event| {
        matches!(event, Event::BufferReset { .. })
    });

    let events = prepare(
        &engine,
        MutationRequest::CopyToSecondChip {
            source_channel: 0,
            destination_channel: 1,
            verify: true,
        },
    );
    let prepared = prepared_operation(&events);
    assert_eq!(prepared.mutation, MutationKind::CopyToSecondChip);
    assert_eq!(prepared.chip.name, chip.name);
    assert_eq!(
        prepared
            .source_chip
            .as_ref()
            .map(|source| source.name.as_str()),
        Some(chip.name.as_str())
    );
    assert_eq!(prepared.range, Some(ByteRange::new(0, chip.size_bytes)));
    assert!(prepared.plan.is_some());
    assert!(prepared.buffer_diff.is_none());
    let token = prepared.token;

    let (before_setting, before_active) = {
        let guard = shared.lock().unwrap();
        let channel = guard.channel.as_ref().unwrap();
        (channel.setting, channel.active)
    };
    let exec = send_collect(&engine, Command::Execute { token }, |event| {
        matches!(event, Event::OperationFinished(_)) || matches!(event, Event::Error(_))
    });
    assert!(exec.iter().any(|event| matches!(
        event,
        Event::OperationStarted {
            operation: omniprog_engine::OperationId::CopyToSecondChip,
            ..
        }
    )));
    assert!(exec.iter().any(|event| matches!(
        event,
        Event::Progress(progress)
            if progress.operation == omniprog_engine::OperationId::CopyToSecondChip
                && progress.done == chip.size_bytes
                && progress.total == chip.size_bytes
                && progress.chip_size == chip.size_bytes
    )));
    let finished = exec
        .iter()
        .find_map(|event| match event {
            Event::OperationFinished(result) => Some(result),
            _ => None,
        })
        .expect("copy finishes");
    assert!(
        finished.ok,
        "copy should succeed on channel-capable mock: {finished:?}"
    );
    assert_eq!(
        finished.operation,
        omniprog_engine::OperationId::CopyToSecondChip
    );
    assert!(finished.simulator);
    assert!(exec.iter().any(|event| event.as_log().is_some_and(|log| {
        log.message_id == MessageId::CopyCompleted && log.level == LogLevel::Info
    })));
    assert!(exec.iter().any(|event| matches!(
        event,
        Event::BufferReset {
            channel: 1,
            reason: BufferResetReason::AfterMutation,
            ..
        }
    )));
    let (after_setting, after_active) = {
        let guard = shared.lock().unwrap();
        let channel = guard.channel.as_ref().unwrap();
        (channel.setting, channel.active)
    };
    assert_eq!(
        (after_setting, after_active),
        (before_setting, before_active),
        "hardware channel selection must be restored after copy"
    );
    assert_logs_are_semantic(&exec);

    let second = send_collect(&engine, Command::Execute { token }, |event| {
        matches!(event, Event::Error(_))
    });
    assert_eq!(
        first_error(&second).unwrap().message_id,
        MessageId::MutationBlockedTokenInvalid,
        "copy token must be single-use"
    );
}

// ---------------------------------------------------------------------------
// Plan preview
// ---------------------------------------------------------------------------

fn preview_events(engine: &Engine, request: MutationRequest) -> Vec<Event> {
    send_collect(engine, Command::PreviewPlan { request }, |event| {
        matches!(event, Event::PlanPreview(_)) || matches!(event, Event::Error(_))
    })
}

#[test]
fn preview_plan_returns_structured_data_without_issuing_tokens() {
    let db = ChipDatabase::bundled().unwrap();
    let shared = Arc::new(Mutex::new(HarnessShared::default()));
    let open_shared = Arc::clone(&shared);
    let provider = TestProvider::new(
        || {
            Err(EngineError::new(
                ErrorCode::DeviceNotFound,
                MessageId::ConnectionFailed,
            ))
        },
        move |chip, seed| {
            let info = HarnessProgrammer::mock_info(chip);
            Ok(Box::new(HarnessProgrammer::new(
                chip,
                info,
                seed,
                Arc::clone(&open_shared),
            )))
        },
    );
    let engine = spawn(provider);
    connect_mock(&engine);
    select_small_chip(&engine, &db);
    send_collect(
        &engine,
        Command::EditBuffer {
            plane: BufferPlane::Main,
            offset: 0,
            data: vec![0x00; 8],
        },
        |event| matches!(event, Event::BufferUpdated { .. }),
    );
    shared.lock().unwrap().clear_transfers();

    let request = write_request(ByteRange::new(0, 16));
    let events = preview_events(&engine, request.clone());
    assert!(!events.iter().any(|event| matches!(event, Event::Error(_))));
    let preview = events
        .iter()
        .find_map(|event| match event {
            Event::PlanPreview(preview) => Some(preview),
            _ => None,
        })
        .expect("preview event");
    assert_eq!(preview.kind, MutationKind::Write);
    assert_eq!(preview.request, request);
    assert_eq!(preview.range, Some(ByteRange::new(0, 16)));
    assert!(preview.preserve_outside);
    assert!(preview.verify);
    assert!(!preview.differential);
    assert!(!preview.skip_blank);
    let plan = preview.plan.as_ref().expect("write plan");
    assert_eq!(plan.mode, PlanMode::Write);
    assert_eq!(plan.target, ByteRange::new(0, 16));
    let diff = preview.buffer_diff.as_ref().expect("write buffer diff");
    assert_eq!(diff.changed_bytes, 8);
    assert!(!diff.changed_ranges.is_empty());
    assert_eq!(diff.differential_mode, None);
    assert!(!diff.skip_blank);
    assert_eq!(diff.non_ff_bytes, None);
    assert!(
        shared.lock().unwrap().opcodes().is_empty(),
        "preview must not touch the bus"
    );
    assert!(
        !events.iter().any(|event| event.as_log().is_some_and(|log| {
            log.message_id == MessageId::TokenIssued
                || log.message_id == MessageId::MutationPrepared
        }))
    );
    let state = send_collect(&engine, Command::GetState, |event| {
        matches!(event, Event::State(_))
    });
    let state = state
        .iter()
        .find_map(|event| match event {
            Event::State(state) => Some(state.as_ref()),
            _ => None,
        })
        .unwrap();
    assert_eq!(state.pending_tokens, 0);

    let erase = MutationRequest::Erase(omniprog_engine::EraseRequest {
        range: ByteRange::new(0, 32),
        verify: true,
        preserve_outside: false,
    });
    let events = preview_events(&engine, erase.clone());
    let preview = events
        .iter()
        .find_map(|event| match event {
            Event::PlanPreview(preview) => Some(preview),
            _ => None,
        })
        .expect("erase preview");
    assert_eq!(preview.kind, MutationKind::Erase);
    assert_eq!(preview.request, erase);
    assert_eq!(preview.range, Some(ByteRange::new(0, 32)));
    assert!(!preview.preserve_outside);
    assert!(preview.verify);
    assert!(!preview.differential);
    assert!(!preview.skip_blank);
    assert_eq!(
        preview.plan.as_ref().map(|plan| plan.mode),
        Some(PlanMode::Erase)
    );
    assert!(preview.buffer_diff.is_none());

    let skip_blank = MutationRequest::Write(WriteRequest {
        range: ByteRange::new(0, 16),
        verify: false,
        differential: false,
        skip_blank: true,
        fast_verify: false,
    });
    let events = preview_events(&engine, skip_blank);
    let preview = events
        .iter()
        .find_map(|event| match event {
            Event::PlanPreview(preview) => Some(preview),
            _ => None,
        })
        .expect("skip-blank preview");
    assert!(!preview.verify);
    assert!(preview.skip_blank);
    let diff = preview.buffer_diff.as_ref().expect("skip-blank diff");
    assert!(diff.skip_blank);
    assert_eq!(diff.non_ff_bytes, Some(8));
    assert_eq!(diff.changed_bytes, 8);
    assert_logs_are_semantic(&events);

    let state = send_collect(&engine, Command::GetState, |event| {
        matches!(event, Event::State(_))
    });
    let state = state
        .iter()
        .find_map(|event| match event {
            Event::State(state) => Some(state.as_ref()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        state.pending_tokens, 0,
        "preview must never issue an operation token"
    );
}

#[test]
fn preview_plan_requires_selected_chip() {
    let engine = spawn(TestProvider::default_mock());
    let events = preview_events(&engine, write_request(ByteRange::new(0, 4)));
    let error = first_error(&events).expect("preview without chip must fail");
    assert_eq!(error.message_id, MessageId::MutationBlockedNoChip);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::PlanPreview(_)))
    );
}

// ---------------------------------------------------------------------------
// XTW-5 firmware update
// ---------------------------------------------------------------------------

#[test]
fn firmware_flash_is_rejected_without_real_xtw5_session() {
    let engine = spawn(TestProvider::default_mock());
    let path = std::env::temp_dir().join("omniprog-missing-firmware-test.iap");
    let events = send_collect(
        &engine,
        Command::FlashFirmware { path: path.clone() },
        |event| matches!(event, Event::FirmwareUpdated { .. }),
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::OperationStarted { .. }))
    );
    assert!(!events.iter().any(|event| matches!(event, Event::Error(_))));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::OperationFinished(result)
            if result.operation == omniprog_engine::OperationId::FirmwareUpdate
                && !result.ok
                && result
                    .error
                    .as_ref()
                    .is_some_and(|error| error.message_id == MessageId::FirmwareUpdateFailed)
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::FirmwareUpdated {
            ok: false,
            firmware: None,
            error: Some(error),
            ..
        } if error.message_id == MessageId::FirmwareUpdateFailed
    )));
    assert!(events.iter().any(|event| event.as_log().is_some_and(|log| {
        log.message_id == MessageId::FirmwareUpdateFailed && log.level == LogLevel::Error
    })));
    assert_logs_are_semantic(&events);

    // A mock session is also rejected without disturbing the simulator.
    connect_mock(&engine);
    let events = send_collect(&engine, Command::FlashFirmware { path }, |event| {
        matches!(event, Event::FirmwareUpdated { .. })
    });
    assert!(events.iter().any(|event| matches!(
        event,
        Event::OperationFinished(result)
            if result.operation == omniprog_engine::OperationId::FirmwareUpdate && !result.ok
    )));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::FirmwareUpdated { ok: false, .. }))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::OperationStarted { .. }))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Disconnected { .. }))
    );
    let state = send_collect(&engine, Command::GetState, |event| {
        matches!(event, Event::State(_))
    });
    let state = state
        .iter()
        .find_map(|event| match event {
            Event::State(state) => Some(state.as_ref()),
            _ => None,
        })
        .unwrap();
    assert!(
        state
            .session
            .as_ref()
            .is_some_and(|session| session.identity.simulator)
    );
}

#[test]
fn firmware_flash_failure_clears_session_and_reports_disconnected() {
    let db = ChipDatabase::bundled().unwrap();
    let chip = db.get(small_chip_id(&db)).unwrap().clone();
    let shared = Arc::new(Mutex::new(HarnessShared::default()));
    let provider = xtw5f_provider(Arc::clone(&shared), chip);
    let real_calls = Arc::clone(&provider.real_calls);
    let engine = spawn(provider);
    let connect = send_collect(
        &engine,
        Command::ConnectReal {
            backend: DriverBackend::Xtw5,
            profile_id: "xtw5".into(),
            device: None,
        },
        |event| matches!(event, Event::Connected { .. }),
    );
    assert!(
        connect
            .iter()
            .any(|event| matches!(event, Event::Connected { .. }))
    );
    assert_eq!(real_calls.load(Ordering::SeqCst), 1);
    shared.lock().unwrap().clear_transfers();

    let path = std::env::temp_dir().join(format!(
        "omniprog-missing-firmware-{}.iap",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let events = send_collect(&engine, Command::FlashFirmware { path }, |event| {
        matches!(event, Event::FirmwareUpdated { .. })
    });
    assert!(events.iter().any(|event| matches!(
        event,
        Event::OperationStarted {
            operation: omniprog_engine::OperationId::FirmwareUpdate,
            channel: 0,
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::Disconnected {
            reason: DisconnectReason::ConnectionFailed
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::OperationFinished(result)
            if result.operation == omniprog_engine::OperationId::FirmwareUpdate
                && !result.ok
                && result
                    .error
                    .as_ref()
                    .is_some_and(|error| error.message_id == MessageId::FirmwareUpdateFailed)
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::FirmwareUpdated {
            ok: false,
            firmware: None,
            error: Some(error),
            ..
        } if error.message_id == MessageId::FirmwareUpdateFailed
    )));
    assert!(!events.iter().any(|event| matches!(event, Event::Error(_))));
    assert_eq!(
        real_calls.load(Ordering::SeqCst),
        1,
        "failed flash must not attempt reconnect"
    );
    assert_logs_are_semantic(&events);
    let state = send_collect(&engine, Command::GetState, |event| {
        matches!(event, Event::State(_))
    });
    let state = state
        .iter()
        .find_map(|event| match event {
            Event::State(state) => Some(state.as_ref()),
            _ => None,
        })
        .unwrap();
    assert!(state.session.is_none());
}

#[test]
fn firmware_flash_boot_accepts_valid_profile_only_without_session() {
    // With no session, a valid XTW-5 profile enters the BOOT recovery flow even
    // when the package path is missing (the flash itself then fails normally).
    let engine = spawn(TestProvider::default_mock());
    let path = std::env::temp_dir().join(format!(
        "omniprog-missing-boot-firmware-{}.iap",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let accepted = send_collect(
        &engine,
        Command::FlashFirmwareBoot {
            path: path.clone(),
            profile_id: "xtw5".into(),
        },
        |event| matches!(event, Event::FirmwareUpdated { .. }),
    );
    assert!(accepted.iter().any(|event| matches!(
        event,
        Event::OperationStarted {
            operation: omniprog_engine::OperationId::FirmwareUpdate,
            ..
        }
    )));
    assert!(
        accepted
            .iter()
            .any(|event| matches!(event, Event::FirmwareUpdated { ok: false, .. }))
    );
    assert!(accepted.iter().any(|event| matches!(
        event,
        Event::OperationFinished(result)
            if result.operation == omniprog_engine::OperationId::FirmwareUpdate && !result.ok
    )));
    assert_logs_are_semantic(&accepted);

    // Invalid profile ids are rejected up front without starting an operation.
    let rejected = send_collect(
        &engine,
        Command::FlashFirmwareBoot {
            path: path.clone(),
            profile_id: "not-an-xtw5-profile".into(),
        },
        |event| matches!(event, Event::FirmwareUpdated { .. }),
    );
    assert!(
        !rejected
            .iter()
            .any(|event| matches!(event, Event::OperationStarted { .. }))
    );
    assert!(rejected.iter().any(|event| matches!(
        event,
        Event::FirmwareUpdated {
            ok: false,
            firmware: None,
            ..
        }
    )));
    assert!(
        !rejected
            .iter()
            .any(|event| matches!(event, Event::Disconnected { .. }))
    );
    assert_logs_are_semantic(&rejected);

    // A mock session is rejected without disturbing the simulator.
    connect_mock(&engine);
    let mock_rejected = send_collect(
        &engine,
        Command::FlashFirmwareBoot {
            path,
            profile_id: "xtw5".into(),
        },
        |event| matches!(event, Event::FirmwareUpdated { .. }),
    );
    assert!(
        !mock_rejected
            .iter()
            .any(|event| matches!(event, Event::OperationStarted { .. }))
    );
    assert!(
        mock_rejected
            .iter()
            .any(|event| matches!(event, Event::FirmwareUpdated { ok: false, .. }))
    );
    assert!(
        !mock_rejected
            .iter()
            .any(|event| matches!(event, Event::Disconnected { .. }))
    );
    assert_logs_are_semantic(&mock_rejected);
}

#[test]
fn security_register_errors_carry_legacy_reason_params() {
    let db = ChipDatabase::bundled().unwrap();
    let engine = spawn(TestProvider::default_mock());

    // Read without a session reports the security read failure and reason.
    let no_session = send_collect(
        &engine,
        Command::ReadSecurityRegister { index: 0 },
        |event| matches!(event, Event::Error(_)),
    );
    let err = first_error(&no_session).expect("read without session error");
    assert_eq!(err.message_id, MessageId::SecurityRegisterReadFailed);
    assert_eq!(
        err.params.get("security_action").and_then(|v| v.as_text()),
        Some("read")
    );
    assert_eq!(
        err.params.get("security_reason").and_then(|v| v.as_text()),
        Some("no_session")
    );
    assert_eq!(err.detail.as_deref(), Some("no programmer session is open"));

    connect_mock(&engine);
    let (chip_id, _chip, profile) = security_chip(&db);
    send_collect(&engine, Command::SelectChip { id: chip_id }, |event| {
        matches!(event, Event::BufferReset { .. })
    });

    // Out-of-range read index.
    let bad_index = send_collect(
        &engine,
        Command::ReadSecurityRegister {
            index: profile.registers.len(),
        },
        |event| matches!(event, Event::Error(_)),
    );
    let err = first_error(&bad_index).expect("bad read index error");
    assert_eq!(err.message_id, MessageId::SecurityRegisterReadFailed);
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert_eq!(
        err.params.get("security_action").and_then(|v| v.as_text()),
        Some("read")
    );
    assert_eq!(
        err.params.get("security_reason").and_then(|v| v.as_text()),
        Some("index_out_of_range")
    );
    assert_eq!(
        err.params.get("register_count").and_then(|v| v.as_u64()),
        Some(profile.registers.len() as u64)
    );
    assert_eq!(
        err.detail.as_deref(),
        Some(
            format!(
                "security register index {} out of range (chip has {})",
                profile.registers.len(),
                profile.registers.len()
            )
            .as_str()
        )
    );

    // Write data length mismatch in prepare.
    let register = profile.registers[0].clone();
    let prep = prepare(
        &engine,
        MutationRequest::WriteSecurityRegister {
            index: 0,
            data: vec![0u8; register.size - 1],
        },
    );
    let err = first_error(&prep).expect("length mismatch error");
    assert_eq!(err.message_id, MessageId::MutationBlockedRangeInvalid);
    assert_eq!(
        err.params.get("security_action").and_then(|v| v.as_text()),
        Some("write")
    );
    assert_eq!(
        err.params.get("security_reason").and_then(|v| v.as_text()),
        Some("data_length_mismatch")
    );
    assert_eq!(
        err.params.get("number").and_then(|v| v.as_u64()),
        Some(u64::from(register.number))
    );
    assert_eq!(
        err.params.get("actual_len").and_then(|v| v.as_u64()),
        Some((register.size - 1) as u64)
    );
    assert_eq!(
        err.params.get("expected_len").and_then(|v| v.as_u64()),
        Some(register.size as u64)
    );

    // Out-of-range erase index.
    let prep = prepare(
        &engine,
        MutationRequest::EraseSecurityRegister {
            index: profile.registers.len(),
        },
    );
    let err = first_error(&prep).expect("erase index error");
    assert_eq!(err.message_id, MessageId::MutationBlockedRangeInvalid);
    assert_eq!(
        err.params.get("security_action").and_then(|v| v.as_text()),
        Some("erase")
    );
    assert_eq!(
        err.params.get("security_reason").and_then(|v| v.as_text()),
        Some("index_out_of_range")
    );

    // Chip without a supported security-register profile.
    let plain_id = db
        .chips()
        .iter()
        .find(|chip| {
            chip.family == omniprog_core::model::ChipFamily::SpiNor
                && chip.writable
                && chip.is_supported()
                && omniprog_core::security::security_register_profile(chip).is_none()
        })
        .map(|chip| chip.id);
    if let Some(plain_id) = plain_id {
        send_collect(&engine, Command::SelectChip { id: plain_id }, |event| {
            matches!(event, Event::BufferReset { .. })
        });
        let missing = send_collect(
            &engine,
            Command::ReadSecurityRegister { index: 0 },
            |event| matches!(event, Event::Error(_)),
        );
        let err = first_error(&missing).expect("profile missing error");
        assert_eq!(err.message_id, MessageId::SecurityRegisterReadFailed);
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert_eq!(
            err.params.get("security_action").and_then(|v| v.as_text()),
            Some("read")
        );
        assert_eq!(
            err.params.get("security_reason").and_then(|v| v.as_text()),
            Some("profile_missing")
        );
        assert!(err.params.get("manufacturer").is_some());
        let prep = prepare(&engine, MutationRequest::EraseSecurityRegister { index: 0 });
        let err = first_error(&prep).expect("profile missing prepare error");
        assert_eq!(err.message_id, MessageId::MutationBlockedUnsupported);
        assert_eq!(
            err.params.get("security_reason").and_then(|v| v.as_text()),
            Some("profile_missing")
        );
    }
}

#[test]
fn i2c_and_microwire_mutations_work_with_manual_selection() {
    for family in [ChipFamily::I2cEeprom, ChipFamily::Microwire] {
        let db = ChipDatabase::bundled().unwrap();
        let chip = db
            .chips()
            .iter()
            .filter(|chip| {
                chip.family == family
                    && chip.writable
                    && chip.is_supported()
                    && chip.size_bytes >= 16
            })
            .min_by_key(|chip| chip.size_bytes)
            .cloned()
            .unwrap_or_else(|| panic!("bundled database needs a writable {family:?} chip"));
        let engine = spawn(TestProvider::default_mock());
        connect_mock(&engine);
        send_collect(&engine, Command::SelectChip { id: chip.id }, |event| {
            matches!(event, Event::BufferReset { .. })
        });
        send_collect(
            &engine,
            Command::EditBuffer {
                plane: BufferPlane::Main,
                offset: 0,
                data: vec![0x5A; 16],
            },
            |event| matches!(event, Event::BufferUpdated { .. }),
        );
        let prep = prepare(&engine, write_request(ByteRange::new(0, 16)));
        let prepared = prepared_operation(&prep);
        assert_eq!(prepared.chip.family, family);
        assert_eq!(prepared.detected.family, family);
        assert!(prepared.detected.id.is_none());
        let exec = execute(&engine, prepared.token);
        assert!(
            exec.iter().any(|event| matches!(
                event,
                Event::OperationFinished(result)
                    if result.operation == omniprog_engine::OperationId::Write && result.ok
            )),
            "{family:?} write should finish ok: {exec:#?}"
        );
        assert_logs_are_semantic(&exec);
    }
}

#[test]
fn mock_connect_unsupported_chip_stays_attached_and_recovers_on_selection() {
    let db = ChipDatabase::bundled().unwrap();
    let unsupported = db
        .chips()
        .iter()
        .find(|chip| !chip.is_supported())
        .cloned()
        .expect("bundled database has unsupported geometry records");
    let supported = small_chip_id(&db);
    let provider = TestProvider::new(
        || {
            Err(EngineError::new(
                ErrorCode::DeviceNotFound,
                MessageId::ConnectionFailed,
            ))
        },
        |chip, seed| {
            let mut mock = MockProgrammer::for_chip(chip).map_err(|err| {
                EngineError::from_core(MessageId::MockConnected, Params::new(), &err)
            })?;
            if seed {
                mock.fill_pattern();
            }
            Ok(Box::new(mock))
        },
    );
    let mock_calls = Arc::clone(&provider.mock_calls);
    let engine = spawn(provider);

    let selected = send_collect(
        &engine,
        Command::SelectChip { id: unsupported.id },
        |event| matches!(event, Event::BufferReset { .. }),
    );
    assert!(selected.iter().any(|event| matches!(
        event,
        Event::ChipSelected { chip, .. } if chip.id == unsupported.id
    )));
    assert_eq!(mock_calls.load(Ordering::SeqCst), 0);

    let events = send_collect(
        &engine,
        Command::ConnectMockProfile {
            profile: MockProfile::Generic,
            profile_id: Some("ch341a_3v3".into()),
            seed_pattern: true,
        },
        |event| matches!(event, Event::BufferSnapshot { .. }),
    );
    assert_eq!(
        mock_calls.load(Ordering::SeqCst),
        0,
        "unsupported chip must not call open_mock"
    );
    let connected = events
        .iter()
        .find_map(|event| match event {
            Event::Connected { session, chip, .. } => Some((session.as_ref(), chip.as_ref())),
            _ => None,
        })
        .expect("legacy emits Connected before mock session creation");
    assert!(connected.0.identity.simulator);
    assert_eq!(connected.0.identity.profile_id, "ch341a_3v3");
    assert!(connected.1.is_none());
    assert!(events.iter().any(|event| event.as_log().is_some_and(|log| {
        log.message_id == MessageId::MockConnected
            && log.params.get("profile").and_then(|v| v.as_text()) == Some("ch341a_3v3")
    })));
    assert!(events.iter().any(|event| event.as_log().is_some_and(|log| {
        log.message_id == MessageId::MockChipNotCreated
            && log.params.get("chip").and_then(|v| v.as_text()) == Some(unsupported.name.as_str())
    })));
    let state_events = send_collect(&engine, Command::GetState, |event| {
        matches!(event, Event::State(_))
    });
    let state = state_events
        .iter()
        .find_map(|event| match event {
            Event::State(state) => Some(state.as_ref()),
            _ => None,
        })
        .expect("state snapshot");
    assert!(state.session.is_none());

    // Selecting a supported chip while still attached creates the simulator
    // session without emitting a disconnect/reconnect transition.
    let selected = send_collect(&engine, Command::SelectChip { id: supported }, |event| {
        matches!(event, Event::BufferReset { .. })
    });
    assert_eq!(mock_calls.load(Ordering::SeqCst), 1);
    assert!(selected.iter().any(|event| {
        event
            .as_log()
            .is_some_and(|log| log.message_id == MessageId::MockChipReady)
    }));
    assert!(
        !selected
            .iter()
            .any(|event| matches!(event, Event::Disconnected { .. } | Event::Connected { .. }))
    );
    let state_events = send_collect(&engine, Command::GetState, |event| {
        matches!(event, Event::State(_))
    });
    let state = state_events
        .iter()
        .find_map(|event| match event {
            Event::State(state) => Some(state.as_ref()),
            _ => None,
        })
        .expect("state snapshot");
    let session = state.session.as_ref().expect("mock session attached");
    assert!(session.identity.simulator);

    // Disconnect closes the attached mock state.
    let disconnected = send_collect(&engine, Command::Disconnect, |event| {
        matches!(event, Event::Disconnected { .. })
    });
    assert!(disconnected.iter().any(|event| matches!(
        event,
        Event::Disconnected {
            reason: DisconnectReason::Requested
        }
    )));
}
