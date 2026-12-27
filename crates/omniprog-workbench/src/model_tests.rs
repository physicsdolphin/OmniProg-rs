// SPDX-License-Identifier: GPL-3.0-or-later
//! Engine-driven workbench model tests.
//!
//! Most tests spawn a real `omniprog-engine` worker with the system provider
//! and drive the explicit mock profiles, so the same commands, safety gates,
//! buffer revisions and event paths used by the UI are exercised end to end.
//! Scripted providers cover connection failures and the "no silent fallback"
//! guarantee.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omniprog_core::bus::{Programmer, ProgrammerCapabilities, ProgrammerInfo};
use omniprog_core::error::ErrorCode;
use omniprog_core::model::ChipSpec;
use omniprog_core::range::ByteRange;
use omniprog_engine::{
    Command, Engine, EngineConfig, EngineError, MessageId, MockProfile, Params, ProgrammerProvider,
};
use omniprog_platform::{
    Diagnostic, DiagnosticId, FakeHotplugWatcher, HotplugDevice, HotplugEvent,
};
use omniprog_transport::{DeviceEntry, DriverBackend};

use crate::hex::{HexSide, Nibble, Selection};
use crate::i18n::{DetectionOutcomeKind, Lang, LogMsg, ResultMsg, Severity};
use crate::messages;
use crate::model::*;
use omniprog_core::image::FillPattern;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn mock_cfg(profile: MockProfile, empty: bool) -> Config {
    Config {
        lang: Lang::Zh,
        device: Some(DeviceChoice::Mock(profile)),
        empty,
        hotplug: false,
        ..Config::default()
    }
}

fn state_for(profile: MockProfile, empty: bool) -> WorkbenchState {
    WorkbenchState::with_engine(mock_cfg(profile, empty), Engine::spawn())
}

fn pump(state: &mut WorkbenchState, mut pred: impl FnMut(&WorkbenchState) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        state.tick();
        if pred(state) {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for state; connected={} connecting={} busy={:?} results={:?} logs={:?}",
                state.connected,
                state.connecting,
                state.op.kind,
                result_summary(state),
                log_texts(state)
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn settle(state: &mut WorkbenchState) {
    for _ in 0..6 {
        state.tick();
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn wait_connected(state: &mut WorkbenchState) {
    pump(state, |s| {
        s.connected && !s.connecting && s.buffers_ready && s.selected_chip.is_some()
    });
    settle(state);
}

fn log_texts(state: &WorkbenchState) -> Vec<String> {
    state
        .logs
        .iter()
        .map(|entry| entry.text(state.lang))
        .collect()
}

fn result_lines(state: &WorkbenchState) -> Vec<String> {
    state
        .results
        .iter()
        .flat_map(|entry| entry.lines(state.lang))
        .collect()
}

fn result_summary(state: &WorkbenchState) -> Vec<String> {
    state
        .results
        .iter()
        .map(|entry| format!("{:?}", entry.msg))
        .collect()
}

fn has_result(state: &WorkbenchState, pred: impl Fn(&ResultMsg) -> bool) -> bool {
    state.results.iter().any(|entry| pred(&entry.msg))
}

fn wait_for_result(state: &mut WorkbenchState, pred: impl Fn(&ResultMsg) -> bool + Copy) {
    pump(state, |s| has_result(s, pred));
    settle(state);
}

/// Wait for a specific engine log emitted after `mark` (a `state.logs.len()`
/// snapshot taken before the command was issued).
///
/// Completion logs are emitted by the engine *after* the result event and,
/// for read/write/erase, after the trailing buffer snapshot/patch. Waiting for
/// the completion log therefore guarantees both the typed result and the
/// buffer view have been applied, without relying on wall-clock sleeps.
fn wait_log_after(state: &mut WorkbenchState, mark: usize, id: MessageId) {
    pump(state, |s| {
        let start = mark.min(s.logs.len());
        s.logs[start..]
            .iter()
            .any(|entry| matches!(&entry.msg, LogMsg::Engine { id: got, .. } if *got == id))
    });
    settle(state);
}

fn wait_read_completed(state: &mut WorkbenchState, mark: usize) {
    wait_log_after(state, mark, MessageId::ReadCompleted);
    assert!(
        state.hex_has_data(HexSide::Read),
        "read buffer not populated after ReadCompleted"
    );
}

fn temp_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "omniprog-workbench-test-{}-{}-{tag}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ))
}

fn sample_bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(7) ^ 0x3C).collect()
}

fn load_bytes(state: &mut WorkbenchState, bytes: &[u8]) -> PathBuf {
    let path = temp_path("load.bin");
    std::fs::write(&path, bytes).expect("write temp image");
    let before_rev = state.buffer.revision;
    let mark = state.logs.len();
    assert!(state.request_load_file(path.clone()));
    pump(state, |s| {
        let start = mark.min(s.logs.len());
        s.hex_has_data(HexSide::Write)
            && s.buffer.revision > before_rev
            && s.logs[start..].iter().any(|entry| {
                matches!(
                    &entry.msg,
                    LogMsg::Engine {
                        id: MessageId::FileLoaded,
                        ..
                    }
                )
            })
    });
    settle(state);
    path
}

fn select_range(state: &mut WorkbenchState, side: HexSide, start: usize, end_inclusive: usize) {
    state.hex.selection[side.index()] = Some(Selection::new(start, end_inclusive));
    state.hex.cursor[side.index()] = Some(crate::hex::SideCursor {
        pos: start,
        nibble: Nibble::High,
    });
    state.sync_range_from_selection();
}

fn cleanup(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
    }
}

// ---------------------------------------------------------------------------
// Scripted providers
// ---------------------------------------------------------------------------

struct FailingRealProvider {
    mock_calls: Arc<AtomicUsize>,
    devices: bool,
}

impl ProgrammerProvider for FailingRealProvider {
    fn list_devices(&self, backend: DriverBackend) -> Result<Vec<DeviceEntry>, EngineError> {
        if backend == DriverBackend::Xtw5 && self.devices {
            Ok(vec![DeviceEntry {
                index: 0,
                id: "fake-xtw5".into(),
                name: "XTW-5F".into(),
                detail: "scripted real device".into(),
            }])
        } else {
            Ok(Vec::new())
        }
    }

    fn open_real(
        &self,
        backend: DriverBackend,
        _device: Option<usize>,
        _profile_id: &str,
    ) -> Result<Box<dyn Programmer>, EngineError> {
        Err(
            EngineError::new(ErrorCode::DeviceNotFound, MessageId::ConnectionFailed)
                .with_params(Params::new().with_text("backend", backend.id())),
        )
    }

    fn open_mock(
        &self,
        _chip: &ChipSpec,
        _seed_pattern: bool,
    ) -> Result<Box<dyn Programmer>, EngineError> {
        self.mock_calls.fetch_add(1, Ordering::SeqCst);
        Err(EngineError::new(
            ErrorCode::Unsupported,
            MessageId::MockConnected,
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeScript {
    NoDevices,
    ErrorsThenXtw5DeviceFails,
    WinUsbSuccess,
    FirstFailsSecondSucceeds,
    ConnectedMockThenWinUsb,
}

struct StubProgrammer {
    info: ProgrammerInfo,
    started: Instant,
}

impl StubProgrammer {
    fn new(backend: Option<DriverBackend>) -> Self {
        let (id, name, detail) = match backend {
            Some(backend) => (
                format!("stub-{}", backend.id()),
                "Scripted XTW-5F".into(),
                format!("scripted real device via {}", backend.id()),
            ),
            None => (
                "stub-mock".into(),
                "Scripted Mock".into(),
                "scripted simulator".into(),
            ),
        };
        Self {
            info: ProgrammerInfo {
                id,
                name,
                detail,
                capabilities: ProgrammerCapabilities::XTW5,
            },
            started: Instant::now(),
        }
    }
}

impl Programmer for StubProgrammer {
    fn info(&self) -> &ProgrammerInfo {
        &self.info
    }

    fn now(&mut self) -> Duration {
        self.started.elapsed()
    }

    fn delay(&mut self, _duration: Duration) {}
}

struct ProbeProvider {
    script: ProbeScript,
    calls: Arc<Mutex<Vec<String>>>,
    mock_calls: Arc<AtomicUsize>,
}

impl ProbeProvider {
    fn new(script: ProbeScript) -> Self {
        Self {
            script,
            calls: Arc::new(Mutex::new(Vec::new())),
            mock_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn record(&self, call: String) {
        self.calls.lock().expect("calls lock").push(call);
    }

    fn device(backend: DriverBackend) -> Vec<DeviceEntry> {
        vec![DeviceEntry {
            index: 0,
            id: format!("scripted-{}", backend.id()),
            name: "XTW-5F".into(),
            detail: format!("scripted {}", backend.id()),
        }]
    }

    fn list_error(backend: DriverBackend, code: ErrorCode) -> EngineError {
        EngineError::new(code, MessageId::DeviceListFailed)
            .with_params(Params::new().with_text("backend", backend.id()))
    }

    fn open_error(backend: DriverBackend, code: ErrorCode) -> EngineError {
        EngineError::new(code, MessageId::ConnectionFailed).with_params(
            Params::new()
                .with_text("backend", backend.id())
                .with_text("profile", "ch341a_3v3"),
        )
    }
}

impl ProgrammerProvider for ProbeProvider {
    fn list_devices(&self, backend: DriverBackend) -> Result<Vec<DeviceEntry>, EngineError> {
        self.record(format!("list:{}", backend.id()));
        match (self.script, backend) {
            (ProbeScript::ErrorsThenXtw5DeviceFails, DriverBackend::WinUsb) => {
                Err(Self::list_error(backend, ErrorCode::DriverUnavailable))
            }
            (ProbeScript::ErrorsThenXtw5DeviceFails, DriverBackend::Libusb) => {
                Err(Self::list_error(backend, ErrorCode::Usb))
            }
            (ProbeScript::ErrorsThenXtw5DeviceFails, DriverBackend::Wch) => Ok(Vec::new()),
            (
                ProbeScript::ErrorsThenXtw5DeviceFails
                | ProbeScript::WinUsbSuccess
                | ProbeScript::ConnectedMockThenWinUsb,
                DriverBackend::Xtw5,
            ) if matches!(self.script, ProbeScript::ErrorsThenXtw5DeviceFails) => {
                Ok(Self::device(backend))
            }
            (
                ProbeScript::WinUsbSuccess | ProbeScript::ConnectedMockThenWinUsb,
                DriverBackend::WinUsb,
            ) => Ok(Self::device(backend)),
            (
                ProbeScript::FirstFailsSecondSucceeds,
                DriverBackend::WinUsb | DriverBackend::Libusb | DriverBackend::Xtw5,
            ) => Ok(Self::device(backend)),
            _ => Ok(Vec::new()),
        }
    }

    fn open_real(
        &self,
        backend: DriverBackend,
        device: Option<usize>,
        profile_id: &str,
    ) -> Result<Box<dyn Programmer>, EngineError> {
        self.record(format!("open:{}:{:?}:{profile_id}", backend.id(), device));
        match (self.script, backend) {
            (
                ProbeScript::WinUsbSuccess | ProbeScript::ConnectedMockThenWinUsb,
                DriverBackend::WinUsb,
            ) => Ok(Box::new(StubProgrammer::new(Some(backend)))),
            (
                ProbeScript::FirstFailsSecondSucceeds,
                DriverBackend::Libusb | DriverBackend::Xtw5,
            ) => Ok(Box::new(StubProgrammer::new(Some(backend)))),
            (ProbeScript::FirstFailsSecondSucceeds, DriverBackend::WinUsb) => {
                Err(Self::open_error(backend, ErrorCode::DeviceNotFound))
            }
            (ProbeScript::ErrorsThenXtw5DeviceFails, DriverBackend::Xtw5) => {
                Err(Self::open_error(backend, ErrorCode::DeviceNotFound))
            }
            _ => Err(Self::open_error(backend, ErrorCode::DeviceNotFound)),
        }
    }

    fn open_mock(
        &self,
        _chip: &ChipSpec,
        _seed_pattern: bool,
    ) -> Result<Box<dyn Programmer>, EngineError> {
        self.mock_calls.fetch_add(1, Ordering::SeqCst);
        self.record("open:mock".into());
        match self.script {
            ProbeScript::ConnectedMockThenWinUsb => Ok(Box::new(StubProgrammer::new(None))),
            _ => Err(EngineError::new(
                ErrorCode::Unsupported,
                MessageId::MockConnected,
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests: connection, identity and policy
// ---------------------------------------------------------------------------

#[test]
fn mock_xtw5f_is_explicit_simulator_and_allows_writes() {
    let mut state = state_for(MockProfile::Xtw5f, true);
    wait_connected(&mut state);

    assert!(!state.is_read_only());
    assert!(state.device().simulated);
    assert_eq!(state.device().model, "XTW-5F");
    assert_eq!(state.device().firmware, "XTW5F-1.2.3");
    assert_eq!(state.notice(), None);
    assert_ne!(state.program_deny(), Some(WriteDeny::ReadOnlyDevice));
    assert_ne!(state.erase_deny(), Some(WriteDeny::ReadOnlyDevice));
    assert_ne!(state.write_policy().deny, Some(WriteDeny::ReadOnlyDevice));
    assert!(state.read_deny().is_none());
    assert!(state.tool_enabled(Tool::Read));

    // All XTW-5 models are treated as supported: loading a write image makes
    // program/erase/auto immediately available.
    let path = load_bytes(&mut state, &sample_bytes(128));
    assert_ne!(state.program_deny(), Some(WriteDeny::ReadOnlyDevice));
    assert!(state.tool_enabled(Tool::Program));
    assert!(state.tool_enabled(Tool::Erase));
    assert!(state.tool_enabled(Tool::Auto));

    let logs_zh = log_texts(&state);
    assert!(
        !logs_zh.iter().any(|line| line.contains("只读")),
        "unexpected read-only warning on XTW-5F simulator: {logs_zh:?}"
    );

    // Read operations remain allowed and the chip-readout buffer stays locked.
    state.set_length_text("0x100".into());
    let read_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Read));
    wait_read_completed(&mut state, read_mark);
    assert!(has_result(&state, |msg| matches!(
        msg,
        ResultMsg::ReadDone { .. }
    )));
    assert!(state.hex.buffer(HexSide::Read).read_only);
    assert!(state.hex.buffer(HexSide::Read).simulated);

    // Device details report the simulator without a read-only policy reason.
    assert!(state.device_details());
    let details = state
        .results
        .iter()
        .rev()
        .find_map(|entry| match &entry.msg {
            ResultMsg::DeviceDetails {
                read_only,
                simulated,
                ..
            } => Some((read_only.clone(), *simulated)),
            _ => None,
        })
        .expect("device details result");
    assert!(details.1);
    assert!(details.0.is_none());

    cleanup(&[path]);
}

#[test]
fn ch341a_mock_demo_loads_write_and_read_buffers_through_engine() {
    let mut state = state_for(MockProfile::Ch341a, false);
    wait_connected(&mut state);
    // Wait for the demo read to complete (DemoNote is pushed after ReadDone).
    pump(&mut state, |s| {
        s.hex_has_data(HexSide::Read)
            && s.hex_has_data(HexSide::Write)
            && s.hex.buffer(HexSide::Read).read_time.is_some()
    });
    settle(&mut state);

    assert!(state.connected);
    assert!(!state.is_read_only());
    assert_eq!(state.device().model, "CH341A 3.3V");
    assert!(state.device().simulated);
    assert_eq!(state.notice(), None);
    assert!(state.program_deny().is_none());
    assert_eq!(state.chip_source, Some(ChipSource::Detected));
    assert!(state.detected_chip.is_some());
    assert_eq!(state.detected_chip, state.selected_chip);

    let chip = state.selected_chip_info().expect("selected chip");
    assert!(chip.display_name().contains("W25Q64"));
    assert_eq!(chip.size_bytes, 8 * 1024 * 1024);

    let write = state.hex.buffer(HexSide::Write);
    assert!(
        write
            .file_name
            .as_deref()
            .unwrap_or("")
            .contains("omniprog-workbench-demo")
    );
    assert_eq!(&write.bytes[..4], b"OMNI");
    assert!(
        write.simulated,
        "mock session writes carry the simulator flag"
    );
    let read = state.hex.buffer(HexSide::Read);
    assert_eq!(
        read.bytes[0], 0x5A,
        "mock memory uses the engine seed pattern"
    );
    assert!(read.read_time.is_some());
    assert_eq!(state.offset_text, "0x0");
    assert_eq!(state.length_text, "0x800000");
    assert!(state.hex.diff_count() > 0);
    assert!(has_result(&state, |msg| matches!(
        msg,
        ResultMsg::DemoNote { .. }
    )));
    assert!(has_result(&state, |msg| matches!(
        msg,
        ResultMsg::ReadDone { .. }
    )));

    let logs = log_texts(&state);
    assert!(logs.iter().any(|line| line.contains("模拟器")));
    let results = result_lines(&state);
    assert!(results.iter().any(|line| line.contains("模拟")));
}

#[test]
fn explicit_real_connect_failure_never_falls_back_to_mock() {
    let mock_calls = Arc::new(AtomicUsize::new(0));
    let provider = FailingRealProvider {
        mock_calls: Arc::clone(&mock_calls),
        devices: true,
    };
    let engine = Engine::spawn_with(provider, EngineConfig::default());
    let cfg = Config {
        lang: Lang::Zh,
        device: Some(DeviceChoice::RealXtw5),
        empty: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, engine);
    pump(&mut state, |s| {
        !s.connecting
            && has_result(
                s,
                |msg| matches!(msg, ResultMsg::EngineError { id, .. } if *id == MessageId::ConnectionFailed),
            )
    });
    settle(&mut state);

    assert!(!state.connected);
    assert!(!state.connecting);
    assert_eq!(
        mock_calls.load(Ordering::SeqCst),
        0,
        "engine must never call open_mock"
    );
    assert!(state.connection_error.is_some());
    assert!(matches!(
        state.notice(),
        Some(NoticeKind::Diagnostic) | Some(NoticeKind::ConnectionFailed)
    ));
    let notice = state.notice_text(Lang::En).unwrap();
    assert!(!notice.trim().is_empty());
    assert!(!state.logs.iter().any(|entry| {
        matches!(
            &entry.msg,
            crate::i18n::LogMsg::Engine { id, .. } if *id == MessageId::MockConnected
        )
    }));
    let details = result_lines(&state).join("\n");
    assert!(
        details.to_ascii_lowercase().contains("connect") || details.contains("连接"),
        "missing connection failure details: {details}"
    );
}

#[test]
fn auto_connect_with_no_hardware_selects_simulator_explicitly_and_logs_it() {
    let mock_calls = Arc::new(AtomicUsize::new(0));
    let provider = FailingRealProvider {
        mock_calls: Arc::clone(&mock_calls),
        devices: false,
    };
    let engine = Engine::spawn_with(provider, EngineConfig::default());
    let cfg = Config {
        lang: Lang::En,
        device: None,
        empty: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, engine);
    assert!(!state.connected, "legacy startup stays disconnected");
    assert!(state.auto_probe());
    pump(&mut state, |s| {
        !s.connecting
            && s.logs
                .iter()
                .any(|entry| matches!(&entry.msg, crate::i18n::LogMsg::AutoProbeFallbackMock))
            && mock_calls.load(Ordering::SeqCst) > 0
    });
    settle(&mut state);

    assert_eq!(mock_calls.load(Ordering::SeqCst), 1);
    assert!(
        !state.connected,
        "mock provider intentionally refused open_mock"
    );
    assert!(matches!(
        state.device().target,
        DeviceTarget::Mock(MockProfile::Generic)
    ));
    assert!(state.device().simulated);
    let logs = log_texts(&state);
    assert!(
        logs.iter()
            .any(|line| line.contains("falling back") || line.contains("回退"))
    );
}

#[test]
fn auto_probe_walks_backends_sequentially_with_legacy_skip_lines() {
    let provider = ProbeProvider::new(ProbeScript::ErrorsThenXtw5DeviceFails);
    let calls = Arc::clone(&provider.calls);
    let mock_calls = Arc::clone(&provider.mock_calls);
    let engine = Engine::spawn_with(provider, EngineConfig::default());
    let cfg = Config {
        lang: Lang::Zh,
        device: None,
        empty: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, engine);
    assert!(state.auto_probe());
    assert!(state.connecting, "legacy start_busy keeps probe busy");
    assert!(!state.action_enabled(Action::AutoConnect));
    assert!(!state.action_enabled(Action::Connect));
    pump(&mut state, |s| {
        !s.connecting
            && s.logs
                .iter()
                .any(|entry| matches!(&entry.msg, LogMsg::AutoProbeFallbackMock))
            && mock_calls.load(Ordering::SeqCst) > 0
    });
    settle(&mut state);

    let mut expected_calls = vec!["list:winusb".to_string()];
    if cfg!(windows) {
        expected_calls.push("list:libusb".to_string());
        expected_calls.push("list:wch".to_string());
    }
    expected_calls.push("list:xtw5".to_string());
    expected_calls.push("open:xtw5:None:ch341a_3v3".to_string());
    if cfg!(windows) {
        expected_calls.extend(
            ["xtw100", "minproi", "ch347", "xtw3", "ezp2025"]
                .iter()
                .map(|id| format!("list:{id}")),
        );
    }
    // Fallback connects the explicitly selected Mock profile.
    expected_calls.push("open:mock".to_string());
    assert_eq!(*calls.lock().unwrap(), expected_calls);
    let logs = log_texts(&state);
    let start = logs
        .iter()
        .position(|line| line.starts_with("自动探测: 依次尝试"))
        .expect("probe start line");
    let fallback = logs
        .iter()
        .position(|line| line == "自动探测: 未找到可用实机设备，回退到 Mock 模拟器")
        .expect("fallback line");
    let stack = omniprog_transport::usb_stack_label();
    let expected_logs: Vec<String> = if cfg!(windows) {
        vec![
            "自动探测: 依次尝试 CH341A (WinUSB) / CH341A (libusb) / CH341A (WCH 驱动) / XTW-5 (WinUSB) / XTW100 (libusb-win32) / Minpro-I (libusb-win32) / CH347 (WCH 驱动) / XTW-3 (U盘模式) / EZP2025 (HID) 并连接一次".to_string(),
            "自动探测 CH341A (WinUSB): 跳过（驱动未就绪）".to_string(),
            "自动探测 CH341A (libusb): 跳过（USB 访问受阻）".to_string(),
            "自动探测 CH341A (WCH 驱动): 未找到设备".to_string(),
            "自动探测 XTW-5 (WinUSB): 跳过（未找到设备）".to_string(),
            "自动探测 XTW100 (libusb-win32): 未找到设备".to_string(),
            "自动探测 Minpro-I (libusb-win32): 未找到设备".to_string(),
            "自动探测 CH347 (WCH 驱动): 未找到设备".to_string(),
            "自动探测 XTW-3 (U盘模式): 未找到设备".to_string(),
            "自动探测 EZP2025 (HID): 未找到设备".to_string(),
            "自动探测: 未找到可用实机设备，回退到 Mock 模拟器".to_string(),
        ]
    } else {
        vec![
            format!("自动探测: 依次尝试 CH341A ({stack}) / XTW-5 ({stack}) 并连接一次"),
            format!("自动探测 CH341A ({stack}): 跳过（驱动未就绪）"),
            format!("自动探测 XTW-5 ({stack}): 跳过（未找到设备）"),
            "自动探测: 未找到可用实机设备，回退到 Mock 模拟器".to_string(),
        ]
    };
    assert_eq!(&logs[start..=fallback], expected_logs.as_slice());
    // Engine error lines for the failed backends are suppressed during the
    // probe; only the legacy per-backend skip lines remain.
    assert!(!state.logs.iter().any(|entry| matches!(
        &entry.msg,
        LogMsg::Engine {
            id: MessageId::ConnectionFailed | MessageId::DeviceListFailed,
            ..
        }
    )));
}

#[test]
fn auto_probe_all_empty_lists_report_no_device_and_fallback_english() {
    let provider = ProbeProvider::new(ProbeScript::NoDevices);
    let calls = Arc::clone(&provider.calls);
    let mock_calls = Arc::clone(&provider.mock_calls);
    let engine = Engine::spawn_with(provider, EngineConfig::default());
    let cfg = Config {
        lang: Lang::En,
        device: None,
        empty: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, engine);
    assert!(state.auto_probe());
    pump(&mut state, |s| {
        !s.connecting
            && s.logs
                .iter()
                .any(|entry| matches!(&entry.msg, LogMsg::AutoProbeFallbackMock))
            && mock_calls.load(Ordering::SeqCst) > 0
    });
    settle(&mut state);
    let mut expected_calls = vec!["list:winusb".to_string()];
    if cfg!(windows) {
        expected_calls.push("list:libusb".to_string());
        expected_calls.push("list:wch".to_string());
    }
    expected_calls.push("list:xtw5".to_string());
    if cfg!(windows) {
        expected_calls.extend(
            ["xtw100", "minproi", "ch347", "xtw3", "ezp2025"]
                .iter()
                .map(|id| format!("list:{id}")),
        );
    }
    expected_calls.push("open:mock".to_string());
    assert_eq!(*calls.lock().unwrap(), expected_calls);
    let logs = log_texts(&state);
    let start = logs
        .iter()
        .position(|line| line.starts_with("Auto detect: try"))
        .expect("probe start line");
    let fallback = logs
        .iter()
        .position(|line| {
            line == "Auto detect: no physical device found; falling back to Mock simulator"
        })
        .expect("fallback line");
    let stack = omniprog_transport::usb_stack_label();
    let expected_logs: Vec<String> = if cfg!(windows) {
        vec![
            "Auto detect: try CH341A (WinUSB) / CH341A (libusb) / CH341A (WCH) / XTW-5 (WinUSB) / XTW100 (libusb-win32) / Minpro-I (libusb-win32) / CH347 (WCH) / XTW-3 (USB drive) / EZP2025 (HID) once".to_string(),
            "Auto Detect CH341A (WinUSB): no device found".to_string(),
            "Auto Detect CH341A (libusb): no device found".to_string(),
            "Auto Detect CH341A (WCH): no device found".to_string(),
            "Auto Detect XTW-5 (WinUSB): no device found".to_string(),
            "Auto Detect XTW100 (libusb-win32): no device found".to_string(),
            "Auto Detect Minpro-I (libusb-win32): no device found".to_string(),
            "Auto Detect CH347 (WCH): no device found".to_string(),
            "Auto Detect XTW-3 (USB drive): no device found".to_string(),
            "Auto Detect EZP2025 (HID): no device found".to_string(),
            "Auto detect: no physical device found; falling back to Mock simulator".to_string(),
        ]
    } else {
        vec![
            format!("Auto detect: try CH341A ({stack}) / XTW-5 ({stack}) once"),
            format!("Auto Detect CH341A ({stack}): no device found"),
            format!("Auto Detect XTW-5 ({stack}): no device found"),
            "Auto detect: no physical device found; falling back to Mock simulator".to_string(),
        ]
    };
    assert_eq!(&logs[start..=fallback], expected_logs.as_slice());
}

#[test]
fn auto_probe_stops_at_first_success_without_touching_later_backends() {
    let provider = ProbeProvider::new(ProbeScript::WinUsbSuccess);
    let calls = Arc::clone(&provider.calls);
    let mock_calls = Arc::clone(&provider.mock_calls);
    let engine = Engine::spawn_with(provider, EngineConfig::default());
    let cfg = Config {
        lang: Lang::Zh,
        device: None,
        empty: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, engine);
    assert!(state.auto_probe());
    pump(&mut state, |s| {
        s.connected
            && !s.connecting
            && s.interface_index == TransportChoice::WinUsb.index()
            && matches!(
                s.device().target,
                DeviceTarget::Real {
                    backend: DriverBackend::WinUsb,
                    ..
                }
            )
    });
    settle(&mut state);

    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            "list:winusb".to_string(),
            "open:winusb:None:ch341a_3v3".to_string(),
        ]
    );
    assert_eq!(mock_calls.load(Ordering::SeqCst), 0);
    assert!(state.connected);
    assert_eq!(state.interface_index, TransportChoice::WinUsb.index());
    assert_eq!(state.profile_index, 0);
    assert!(state.device_auto_select);
    assert!(
        state
            .logs
            .iter()
            .any(|entry| matches!(&entry.msg, LogMsg::AutoProbeConnected { .. }))
    );
    assert!(!state.logs.iter().any(|entry| matches!(
        &entry.msg,
        LogMsg::AutoProbeNoDevice { .. }
            | LogMsg::AutoProbeSkip { .. }
            | LogMsg::AutoProbeFallbackMock
    )));
    // Legacy logs the successful backend line before `finish_real_connect`'s
    // connected line, even though the engine emits HardwareConnected first.
    let probe_idx = state
        .logs
        .iter()
        .position(|entry| matches!(&entry.msg, LogMsg::AutoProbeConnected { .. }))
        .unwrap();
    let connected_idx = state
        .logs
        .iter()
        .position(|entry| {
            matches!(
                &entry.msg,
                LogMsg::Engine {
                    id: MessageId::HardwareConnected,
                    ..
                }
            )
        })
        .unwrap();
    assert!(probe_idx < connected_idx);
    assert!(!state.results.iter().any(|entry| matches!(
        &entry.msg,
        ResultMsg::EngineError { .. } | ResultMsg::Diagnostic { .. }
    )));
    assert!(!matches!(
        state.footer_text,
        FooterText::Busy(FooterBusy::AutoProbe)
    ));
    assert!(state.probe_slots.is_empty());
    assert!(state.probe_waiting_list.is_none());
    assert!(state.probe_current.is_none());
    assert!(!state.probe_active);
}

#[test]
fn auto_probe_failed_open_skips_reason_and_connects_next_backend() {
    let provider = ProbeProvider::new(ProbeScript::FirstFailsSecondSucceeds);
    let calls = Arc::clone(&provider.calls);
    let engine = Engine::spawn_with(provider, EngineConfig::default());
    let cfg = Config {
        lang: Lang::Zh,
        device: None,
        empty: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, engine);
    assert!(state.auto_probe());
    let second_backend = if cfg!(windows) {
        DriverBackend::Libusb
    } else {
        DriverBackend::Xtw5
    };
    pump(&mut state, |s| {
        s.connected
            && !s.connecting
            && s.interface_index == TransportChoice::from_backend(second_backend).index()
            && matches!(
                s.device().target,
                DeviceTarget::Real { backend, .. } if backend == second_backend
            )
    });
    settle(&mut state);

    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            "list:winusb".to_string(),
            "open:winusb:None:ch341a_3v3".to_string(),
            format!("list:{}", second_backend.id()),
            format!("open:{}:None:ch341a_3v3", second_backend.id()),
        ]
    );
    let logs = log_texts(&state);
    let start = logs
        .iter()
        .position(|line| line.starts_with("自动探测: 依次尝试"))
        .unwrap();
    let stack = omniprog_transport::usb_stack_label();
    let expected: Vec<String> = if cfg!(windows) {
        vec![
            "自动探测: 依次尝试 CH341A (WinUSB) / CH341A (libusb) / CH341A (WCH 驱动) / XTW-5 (WinUSB) / XTW100 (libusb-win32) / Minpro-I (libusb-win32) / CH347 (WCH 驱动) / XTW-3 (U盘模式) / EZP2025 (HID) 并连接一次".to_string(),
            "自动探测 CH341A (WinUSB): 跳过（未找到设备）".to_string(),
            "自动探测 CH341A (libusb): 连接成功".to_string(),
        ]
    } else {
        vec![
            format!("自动探测: 依次尝试 CH341A ({stack}) / XTW-5 ({stack}) 并连接一次"),
            format!("自动探测 CH341A ({stack}): 跳过（未找到设备）"),
            format!("自动探测 XTW-5 ({stack}): 连接成功"),
        ]
    };
    assert_eq!(&logs[start..start + 3], expected.as_slice());
    assert!(!state.results.iter().any(|entry| matches!(
        &entry.msg,
        ResultMsg::EngineError { .. } | ResultMsg::Diagnostic { .. }
    )));
}

#[test]
fn auto_probe_from_connected_session_keeps_busy_without_disconnect_noise() {
    let provider = ProbeProvider::new(ProbeScript::ConnectedMockThenWinUsb);
    let calls = Arc::clone(&provider.calls);
    let mock_calls = Arc::clone(&provider.mock_calls);
    let engine = Engine::spawn_with(provider, EngineConfig::default());
    let cfg = Config {
        lang: Lang::Zh,
        device: Some(DeviceChoice::Mock(MockProfile::Generic)),
        empty: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, engine);
    pump(&mut state, |s| s.connected && !s.connecting);
    settle(&mut state);
    assert_eq!(mock_calls.load(Ordering::SeqCst), 1);
    assert!(matches!(state.device().target, DeviceTarget::Mock(_)));
    calls.lock().unwrap().clear();

    let before_rev = state.device_rev;
    let probe_mark = state.logs.len();
    assert!(state.auto_probe());
    assert!(
        state.connected,
        "legacy keeps prior UI connected state during probe"
    );
    assert!(state.connecting);
    assert!(matches!(
        state.footer_text,
        FooterText::Busy(FooterBusy::AutoProbe)
    ));
    assert!(!state.action_enabled(Action::Connect));
    assert!(!state.action_enabled(Action::Disconnect));
    pump(&mut state, |s| {
        s.connected
            && !s.connecting
            && s.interface_index == TransportChoice::WinUsb.index()
            && matches!(
                s.device().target,
                DeviceTarget::Real {
                    backend: DriverBackend::WinUsb,
                    ..
                }
            )
    });
    settle(&mut state);

    assert!(state.device_rev >= before_rev);
    assert_eq!(mock_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            "list:winusb".to_string(),
            "open:winusb:None:ch341a_3v3".to_string(),
        ]
    );
    let probe_logs = &state.logs[probe_mark..];
    assert!(!probe_logs.iter().any(|entry| matches!(
        &entry.msg,
        LogMsg::Engine {
            id: MessageId::DeviceDisconnected | MessageId::MockConnected,
            ..
        }
    )));
    assert!(!probe_logs.iter().any(|entry| matches!(
        &entry.msg,
        LogMsg::AutoProbeFallbackMock
            | LogMsg::AutoProbeSkip { .. }
            | LogMsg::AutoProbeNoDevice { .. }
    )));
}

#[test]
fn offline_start_selects_mock_without_connecting_and_connects_on_request() {
    let cfg = Config {
        lang: Lang::Zh,
        device: Some(DeviceChoice::Mock(MockProfile::Ch341a)),
        empty: true,
        offline: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, Engine::spawn());
    pump(&mut state, |s| s.listed[0] && s.listed[1]);
    settle(&mut state);
    assert!(!state.connected);
    assert_eq!(state.notice(), Some(NoticeKind::Offline));
    assert!(matches!(
        state.device().target,
        DeviceTarget::Mock(MockProfile::Ch341a)
    ));
    assert!(state.action_enabled(Action::Connect));

    // Switching between explicit mock targets is allowed while offline.
    let other = state
        .devices
        .iter()
        .position(|d| matches!(d.target, DeviceTarget::Mock(MockProfile::Xtw5f)))
        .unwrap();
    assert!(state.select_device(other));
    assert!(state.device().model.starts_with("XTW-5F"));
    let back = state
        .devices
        .iter()
        .position(|d| matches!(d.target, DeviceTarget::Mock(MockProfile::Ch341a)))
        .unwrap();
    assert!(state.select_device(back));

    assert!(state.connect());
    wait_connected(&mut state);
    assert_eq!(state.device().model, "CH341A 3.3V");
    assert!(!state.is_read_only());
}

// ---------------------------------------------------------------------------
// Tests: detection, manual selection, mismatch and search
// ---------------------------------------------------------------------------

#[test]
fn detect_select_manual_mismatch_blocks_program_until_redetect() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);

    assert!(state.detect_chip());
    wait_for_result(&mut state, |msg| {
        matches!(
            msg,
            ResultMsg::Detection {
                outcome: DetectionOutcomeKind::Unique,
                ..
            }
        )
    });
    pump(&mut state, |s| s.chip_source == Some(ChipSource::Detected));
    settle(&mut state);
    let detected = state.selected_chip.expect("detected chip");
    assert_eq!(state.detected_chip, Some(detected));
    assert!(!state.chip_mismatch());

    // Pick a different chip manually; writes are blocked by the mismatch.
    let other = state
        .candidates
        .iter()
        .copied()
        .find(|&idx| {
            state.chips[idx].engine_id != state.chips[detected].engine_id
                && state.chips[idx].writable
        })
        .expect("another writable chip");
    let other_engine_id = state.chips[other].engine_id;
    assert!(state.select_candidate_chip(other));
    pump(&mut state, |s| {
        s.selected_chip
            .is_some_and(|idx| s.chips[idx].engine_id == other_engine_id)
            && s.chip_source == Some(ChipSource::Manual)
    });
    settle(&mut state);
    assert!(state.chip_mismatch());
    assert_eq!(state.program_deny(), Some(WriteDeny::Mismatch));
    assert_eq!(state.notice(), Some(NoticeKind::Mismatch));
    assert!(!state.begin_operation(OpKind::Program));
    assert!(state.logs.iter().any(|entry| {
        matches!(
            &entry.msg,
            crate::i18n::LogMsg::Blocked(WriteDeny::Mismatch)
        )
    }));

    // Re-detecting resolves the mismatch and selects the real chip again.
    assert!(state.detect_chip());
    pump(&mut state, |s| {
        !s.chip_mismatch() && s.chip_source == Some(ChipSource::Detected)
    });
    settle(&mut state);
    assert_eq!(state.selected_chip, state.detected_chip);
    assert_eq!(state.notice(), None);
}

#[test]
fn engine_database_search_and_filters_populate_candidates() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    pump(&mut state, |s| !s.candidates.is_empty());
    let total = state.chips_total;
    assert!(total > 50, "expected bundled database rows, got {total}");
    assert!(state.candidates.len() <= crate::model::CHIP_PAGE_LIMIT);

    // Find/Enter flushes the search immediately and locates the result.
    assert!(state.set_search_query("w25q64".into()));
    let rev = state.candidates_rev;
    assert!(state.find_candidates());
    pump(&mut state, |s| s.candidates_rev != rev);
    assert!(!state.candidates.is_empty());
    for &idx in &state.candidates {
        let hay = state.chips[idx].display_name().to_ascii_lowercase();
        assert!(hay.contains("w25q64"), "unexpected candidate {hay}");
    }
    assert!(state.chips_total >= state.chips.len());

    assert!(state.set_search_query(String::new()));
    let rev = state.candidates_rev;
    assert!(state.set_family_index(4)); // SPI NAND, matching legacy order
    pump(&mut state, |s| s.candidates_rev != rev);
    assert!(!state.candidates.is_empty());
    assert!(
        state
            .candidates
            .iter()
            .all(|&idx| state.chips[idx].family == ChipFamily::SpiNand)
    );
    let rev = state.candidates_rev;
    assert!(state.set_family_index(0));
    pump(&mut state, |s| s.candidates_rev != rev);

    let rev = state.candidates_rev;
    assert!(state.find_candidates());
    pump(&mut state, |s| s.candidates_rev != rev);
}

#[test]
fn chip_search_filters_live_with_debounce_and_family_overlay() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    pump(&mut state, |s| !s.candidates.is_empty());
    settle(&mut state);

    let initial_rev = state.candidates_rev;
    let initial_total = state.chips_total;
    assert!(state.set_search_query(" w25q64 ".into()));
    // Typing alone schedules a short debounce; no search has run yet.
    state.tick();
    assert_eq!(state.candidates_rev, initial_rev);
    pump(&mut state, |s| {
        s.candidates_rev != initial_rev && !s.candidates.is_empty()
    });
    for &idx in &state.candidates {
        let name = state.chips[idx].display_name().to_ascii_lowercase();
        assert!(name.contains("w25q64"), "unexpected live-search row {name}");
    }
    assert!(state.chips_total >= state.candidates.len());

    // Family filter combines with the active query.
    let rev = state.candidates_rev;
    assert!(state.set_family_index(4)); // SPI NAND
    pump(&mut state, |s| s.candidates_rev != rev);
    assert!(state.candidates.is_empty());
    assert_eq!(state.chips_total, 0);

    let rev = state.candidates_rev;
    assert!(state.set_family_index(1)); // SPI NOR
    pump(&mut state, |s| {
        s.candidates_rev != rev && !s.candidates.is_empty()
    });
    assert!(
        state
            .candidates
            .iter()
            .all(|&idx| state.chips[idx].family == ChipFamily::SpiNor)
    );
    let w25q_total = state.chips_total;
    assert!(w25q_total > 0 && w25q_total < initial_total);

    // Clearing the query restores the selected family immediately after debounce.
    let rev = state.candidates_rev;
    assert!(state.set_search_query(String::new()));
    pump(&mut state, |s| {
        s.candidates_rev != rev && s.chips_total > w25q_total
    });
    assert!(
        state
            .candidates
            .iter()
            .all(|&idx| state.chips[idx].family == ChipFamily::SpiNor)
    );
    assert!(state.candidates.len() <= CHIP_PAGE_LIMIT);
}

#[test]
fn stale_chip_search_responses_do_not_overwrite_newer_query() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    settle(&mut state);

    // Flush an older query to the worker, then replace it before draining.
    assert!(state.set_search_query("W25Q".into()));
    std::thread::sleep(SEARCH_DEBOUNCE + Duration::from_millis(10));
    state.tick();
    assert!(state.set_search_query("MX25".into()));
    assert!(state.find_candidates());
    pump(&mut state, |s| {
        !s.candidates.is_empty()
            && s.candidates.iter().all(|&idx| {
                s.chips
                    .get(idx)
                    .is_some_and(|chip| chip.display_name().to_ascii_lowercase().contains("mx25"))
            })
    });
    assert!(state.candidates.iter().all(|&idx| {
        !state.chips[idx]
            .display_name()
            .to_ascii_lowercase()
            .contains("w25q")
    }));
}

// ---------------------------------------------------------------------------
// Tests: read / verify / blank / program / erase / auto
// ---------------------------------------------------------------------------

#[test]
fn read_verify_blank_report_domain_results_and_jump_target() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);

    // Read the first 256 bytes of the seeded mock chip.
    state.set_offset_text("0x0".into());
    state.set_length_text("0x100".into());
    let read_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Read));
    wait_read_completed(&mut state, read_mark);
    assert!(state.hex.buffer(HexSide::Read).read_time.is_some());
    assert_eq!(state.hex.buffer(HexSide::Read).bytes[0], 0x5A);

    // Blank check fails on the seeded pattern and reports the first address.
    assert!(state.begin_operation(OpKind::Blank));
    wait_for_result(&mut state, |msg| {
        matches!(msg, ResultMsg::BlankFailed { .. })
    });
    let first = state
        .results
        .iter()
        .rev()
        .find_map(|entry| match &entry.msg {
            ResultMsg::BlankFailed { first, simulated } => Some((*first, *simulated)),
            _ => None,
        });
    assert_eq!(first, Some((Some(0), true)));
    assert!(state.op.kind.is_none());

    // Load a file that differs from the chip pattern; verify reports the
    // mismatch and sets the jump target to the first differing offset.
    let bytes = sample_bytes(256);
    let path = load_bytes(&mut state, &bytes);
    state.set_length_text("0x100".into());
    assert!(state.begin_operation(OpKind::Verify));
    wait_for_result(&mut state, |msg| {
        matches!(msg, ResultMsg::VerifyFail { .. })
    });
    let (count, first, simulated) = state
        .results
        .iter()
        .rev()
        .find_map(|entry| match &entry.msg {
            ResultMsg::VerifyFail {
                count,
                first,
                simulated,
            } => Some((*count, *first, *simulated)),
            _ => None,
        })
        .unwrap();
    assert!(count > 0);
    assert_eq!(first, 0);
    assert!(simulated);
    assert_eq!(state.jump_target, Some(0));
    assert!(state.apply_ui_action(UiAction::JumpFirstMismatch));
    cleanup(&[path]);
}

#[test]
fn program_read_verify_erase_round_trip_through_engine() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);

    let bytes = sample_bytes(1024);
    let path = load_bytes(&mut state, &bytes);
    state.set_length_text("0x400".into());
    let write_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Program));
    wait_log_after(&mut state, write_mark, MessageId::WriteCompleted);
    let written = state
        .results
        .iter()
        .rev()
        .find_map(|entry| match &entry.msg {
            ResultMsg::WriteDone {
                bytes_written,
                verified,
                simulated,
                ..
            } => Some((*bytes_written, *verified, *simulated)),
            _ => None,
        });
    assert_eq!(
        written.map(|(b, v, s)| (b > 0, v, s)),
        Some((true, true, true))
    );
    assert!(state.op.kind.is_none());
    assert!(!state.hex_has_data(HexSide::Read));

    // Verify compares chip readback with the write buffer (no prior read needed).
    assert!(state.begin_operation(OpKind::Verify));
    wait_for_result(&mut state, |msg| {
        matches!(msg, ResultMsg::VerifyPass { .. })
    });
    assert!(state.jump_target.is_none());

    // Read back and compare bytes.
    let read_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Read));
    wait_read_completed(&mut state, read_mark);
    assert_eq!(&state.hex.buffer(HexSide::Read).bytes[..1024], &bytes[..]);

    // Erase the range and confirm a blank readback.
    let erase_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Erase));
    wait_log_after(&mut state, erase_mark, MessageId::EraseCompleted);
    assert!(has_result(&state, |msg| matches!(
        msg,
        ResultMsg::EraseDone { .. }
    )));
    let read_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Read));
    wait_read_completed(&mut state, read_mark);
    assert!(
        state.hex.buffer(HexSide::Read).bytes[..1024]
            .iter()
            .all(|b| *b == 0xFF)
    );

    let logs = log_texts(&state);
    assert!(
        logs.iter()
            .any(|line| line.contains("写入完成") || line.contains("Write complete"))
    );
    assert!(
        logs.iter()
            .any(|line| line.contains("擦除完成") || line.contains("Erase complete"))
    );
    cleanup(&[path]);
}

#[test]
fn i2c_and_microwire_manual_selection_program_through_workbench() {
    for (filter_index, family) in [
        (2usize, ChipFamily::I2cEeprom),
        (3usize, ChipFamily::Microwire),
    ] {
        let mut state = state_for(MockProfile::Ch341a, true);
        wait_connected(&mut state);
        let rev = state.candidates_rev;
        assert!(state.set_family_index(filter_index));
        pump(&mut state, |s| s.candidates_rev != rev);
        let candidate = state
            .candidates
            .iter()
            .copied()
            .find(|&idx| state.chips[idx].family == family && state.chips[idx].writable)
            .unwrap_or_else(|| panic!("no writable {family:?} candidate"));
        let engine_id = state.chips[candidate].engine_id;
        assert!(state.select_candidate_chip(candidate));
        pump(&mut state, |s| {
            s.selected_chip
                .is_some_and(|idx| s.chips[idx].engine_id == engine_id)
                && s.buffers_ready
                && s.chip_source == Some(ChipSource::Manual)
        });
        settle(&mut state);

        let bytes = sample_bytes(32);
        let path = load_bytes(&mut state, &bytes);
        state.set_length_text("0x20".into());
        let mark = state.logs.len();
        assert!(state.begin_operation(OpKind::Program));
        wait_log_after(&mut state, mark, MessageId::WriteCompleted);
        assert!(state.selected_chip.is_some_and(|idx| {
            state.chips[idx].family == family && state.chips[idx].engine_id == engine_id
        }));
        cleanup(&[path]);
    }
}

#[test]
fn auto_program_runs_blank_erase_write_and_reports_completion() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);

    let bytes = sample_bytes(512);
    let path = load_bytes(&mut state, &bytes);
    state.set_length_text("0x200".into());
    state.options.verify_after_write = true;
    state.options.skip_blank = false;
    state.options.differential_write = true;

    let auto_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Auto));
    pump(&mut state, |s| {
        let start = auto_mark.min(s.logs.len());
        s.logs[start..]
            .iter()
            .any(|entry| matches!(&entry.msg, LogMsg::AutoDone { .. }))
            && s.op.kind.is_none()
    });
    settle(&mut state);
    // Legacy keeps the last stage's result in the result pane and only logs
    // the sequence completion; it does not push an extra AutoDone entry.
    assert!(!has_result(&state, |msg| matches!(
        msg,
        ResultMsg::AutoDone { .. }
    )));
    let steps = state.logs[auto_mark..]
        .iter()
        .find_map(|entry| match &entry.msg {
            LogMsg::AutoStarted { steps, .. } => Some(*steps),
            _ => None,
        })
        .unwrap();
    let (bytes_written, simulated) = state.logs[auto_mark..]
        .iter()
        .find_map(|entry| match &entry.msg {
            LogMsg::AutoDone { bytes, simulated } => Some((*bytes, *simulated)),
            _ => None,
        })
        .unwrap();
    assert!(steps.blank && steps.verify);
    assert!(bytes_written > 0);
    assert!(simulated);
    assert!(state.op.kind.is_none());
    assert!(!has_result(&state, |msg| matches!(
        msg,
        ResultMsg::EngineError { id, .. } if *id == MessageId::BlankCheckFailed
    )));

    // Read back the programmed region.
    let read_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Read));
    wait_read_completed(&mut state, read_mark);
    assert_eq!(&state.hex.buffer(HexSide::Read).bytes[..512], &bytes[..]);
    let logs = log_texts(&state);
    assert!(logs.iter().any(|line| line.contains("自动操作开始")));
    cleanup(&[path]);
}

// ---------------------------------------------------------------------------
// Tests: editing, clipboard, copy and clear through engine buffers
// ---------------------------------------------------------------------------

#[test]
fn edit_paste_fill_copy_and_clear_sync_engine_buffers() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);

    let bytes = vec![0u8; 64];
    let rev_before_load = state.buffer.revision;
    let path = load_bytes(&mut state, &bytes);
    assert!(state.buffer.revision > rev_before_load);

    // Hex digit typing.
    let rev0 = state.buffer.revision;
    select_range(&mut state, HexSide::Write, 4, 4);
    assert!(state.type_hex_digit(0xA));
    assert!(state.type_hex_digit(0xB));
    pump(&mut state, |s| {
        s.buffer.revision > rev0 && s.hex.buffer(HexSide::Write).bytes[4] == 0xAB
    });
    settle(&mut state);
    assert_eq!(state.hex.buffer(HexSide::Write).bytes[4], 0xAB);
    assert!(state.hex.buffer(HexSide::Write).dirty);
    assert!(matches!(
        state.buffer.write_source,
        omniprog_engine::WriteBufferSource::ManualEdit
    ));

    // Paste.
    let rev1 = state.buffer.revision;
    select_range(&mut state, HexSide::Write, 8, 8);
    let outcome = state.paste(Some("DE AD BE EF"));
    assert!(matches!(
        outcome,
        crate::hex::PasteOutcome::Pasted {
            written: 4,
            addr: 8,
            ..
        }
    ));
    pump(&mut state, |s| s.buffer.revision > rev1);
    settle(&mut state);
    assert_eq!(
        &state.hex.buffer(HexSide::Write).bytes[8..12],
        &[0xDE, 0xAD, 0xBE, 0xEF]
    );
    assert!(matches!(
        state.buffer.write_source,
        omniprog_engine::WriteBufferSource::Paste { insert: false }
    ));

    // Fill selection with 0xFF.
    let rev2 = state.buffer.revision;
    select_range(&mut state, HexSide::Write, 16, 19);
    assert!(state.fill_selection_ff());
    pump(&mut state, |s| s.buffer.revision > rev2);
    settle(&mut state);
    assert!(
        state.hex.buffer(HexSide::Write).bytes[16..20]
            .iter()
            .all(|b| *b == 0xFF)
    );
    assert!(matches!(
        state.buffer.write_source,
        omniprog_engine::WriteBufferSource::Fill {
            pattern: omniprog_core::image::FillPattern::Byte(0xFF)
        }
    ));

    // Read into the chip-readout buffer, then copy it into the write buffer.
    state.set_length_text("0x40".into());
    let read_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Read));
    wait_read_completed(&mut state, read_mark);
    let read_bytes = state.hex.buffer(HexSide::Read).bytes.clone();
    assert!(state.copy_read_to_write());
    pump(&mut state, |s| {
        matches!(
            s.buffer.write_source,
            omniprog_engine::WriteBufferSource::CopiedFromRead
        ) && s.hex.buffer(HexSide::Write).bytes == read_bytes
    });
    settle(&mut state);
    assert_eq!(
        state.hex.buffer(HexSide::Write).file_name.as_deref(),
        Some("chip-readout.bin")
    );
    assert!(state.hex.buffer(HexSide::Write).dirty);
    assert!(state.hex_has_data(HexSide::Read));

    // Clear only the read side: write data survives.
    let write_bytes = state.hex.buffer(HexSide::Write).bytes.clone();
    let clear_mark = state.logs.len();
    assert!(state.clear_read_buffer());
    wait_log_after(&mut state, clear_mark, MessageId::BufferCleared);
    assert!(!state.hex_has_data(HexSide::Read));
    assert!(state.hex_has_data(HexSide::Write));
    assert_eq!(state.hex.buffer(HexSide::Write).bytes, write_bytes);
    assert!(state.hex.buffer(HexSide::Read).read_time.is_none());
    assert!(state.logs.iter().any(|entry| matches!(
        &entry.msg,
        crate::i18n::LogMsg::Engine { id: MessageId::BufferCleared, params, .. }
            if params.get("side").and_then(|v| v.as_text()) == Some("read")
    )));

    // Clear the write side too.
    let clear_mark = state.logs.len();
    assert!(state.close_write_buffer());
    wait_log_after(&mut state, clear_mark, MessageId::BufferCleared);
    assert!(!state.hex_has_data(HexSide::Write));
    assert!(state.hex.buffer(HexSide::Write).file_name.is_none());
    assert!(!state.hex.buffer(HexSide::Write).dirty);
    cleanup(&[path]);
}

// ---------------------------------------------------------------------------
// Tests: file dialogs are delegated to engine SaveFile/LoadFile
// ---------------------------------------------------------------------------

#[test]
fn load_save_selection_and_backup_use_engine_file_commands() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);

    let original = sample_bytes(256);
    let load_path = load_bytes(&mut state, &original);
    assert_eq!(
        &state.hex.buffer(HexSide::Write).bytes[..256],
        &original[..]
    );

    // Save full write buffer.
    let save_path = temp_path("saved.bin");
    assert!(state.request_save_buffer(save_path.clone()));
    pump(&mut state, |s| {
        s.logs.iter().any(|entry| {
            matches!(
                &entry.msg,
                crate::i18n::LogMsg::Engine { id: MessageId::FileSaved, params, .. }
                    if params.get("source").and_then(|v| v.as_text()) == Some("write")
            )
        })
    });
    settle(&mut state);
    assert_eq!(std::fs::read(&save_path).unwrap(), original);
    assert!(!state.hex.buffer(HexSide::Write).dirty);
    assert_eq!(
        state.hex.buffer(HexSide::Write).file_name.as_deref(),
        save_path.file_name().and_then(|n| n.to_str())
    );

    // Save selection.
    select_range(&mut state, HexSide::Write, 4, 11);
    let sel_path = temp_path("selection.bin");
    assert!(state.request_save_selection(sel_path.clone()));
    pump(&mut state, |_| sel_path.exists());
    settle(&mut state);
    assert_eq!(std::fs::read(&sel_path).unwrap(), &original[4..12]);

    // Read then export backup.
    state.set_offset_text("0x0".into());
    state.set_length_text("0x100".into());
    let read_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Read));
    wait_read_completed(&mut state, read_mark);
    let backup_path = temp_path("backup.bin");
    assert!(state.request_export_backup(backup_path.clone()));
    pump(&mut state, |_| backup_path.exists());
    settle(&mut state);
    assert_eq!(
        std::fs::read(&backup_path).unwrap(),
        state.hex.buffer(HexSide::Read).bytes[..256]
    );

    // Missing input file surfaces an engine error result.
    let missing = temp_path("missing.bin");
    let _ = std::fs::remove_file(&missing);
    assert!(state.request_load_file(missing));
    wait_for_result(
        &mut state,
        |msg| matches!(msg, ResultMsg::EngineError { id, .. } if *id == MessageId::FileLoadFailed),
    );

    cleanup(&[load_path, save_path, sel_path, backup_path]);
}

// ---------------------------------------------------------------------------
// Tests: session lifecycle, details, stubs, hotplug and notices
// ---------------------------------------------------------------------------

#[test]
fn disconnect_keeps_buffers_blocks_operations_and_allows_offline_editing() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    let bytes = sample_bytes(128);
    let path = load_bytes(&mut state, &bytes);

    // Switching the device combo while connected is refused.
    let other = state
        .devices
        .iter()
        .position(|d| matches!(d.target, DeviceTarget::Mock(MockProfile::Xtw5f)))
        .unwrap();
    let before = state.selected_device;
    assert!(state.select_device(other));
    assert_eq!(state.selected_device, before);
    assert!(
        state
            .logs
            .iter()
            .any(|entry| matches!(&entry.msg, crate::i18n::LogMsg::DisconnectFirst))
    );

    assert!(state.disconnect());
    pump(&mut state, |s| !s.connected && s.session.is_none());
    settle(&mut state);
    assert!(!state.connected);
    assert_eq!(state.notice(), Some(NoticeKind::Offline));
    assert_eq!(state.program_deny(), Some(WriteDeny::Offline));
    assert_eq!(state.read_deny(), Some(WriteDeny::Offline));
    // Legacy keeps the selected chip, detection and buffers across a disconnect;
    // only the live session and cached security-register contents clear.
    assert!(state.selected_chip.is_some());
    assert!(state.hex_has_data(HexSide::Write));
    assert_eq!(&state.hex.buffer(HexSide::Write).bytes[..128], &bytes[..]);

    // Offline edits still travel through the buffer command even without a
    // session; the engine keeps buffers across a requested disconnect.
    let rev = state.buffer.revision;
    select_range(&mut state, HexSide::Write, 0, 0);
    assert!(state.type_hex_digit(0x5));
    assert!(state.type_hex_digit(0xA));
    pump(&mut state, |s| {
        s.buffer.revision > rev && s.hex.buffer(HexSide::Write).bytes[0] == 0x5A
    });
    settle(&mut state);
    assert_eq!(state.hex.buffer(HexSide::Write).bytes[0], 0x5A);

    // Like legacy, reconnecting the simulator keeps the already selected
    // channel chip and its read/write buffers intact.
    assert!(state.connect());
    wait_connected(&mut state);
    assert!(state.selected_chip.is_some());
    assert_eq!(state.hex.buffer(HexSide::Write).bytes[0], 0x5A);
    assert_eq!(&state.hex.buffer(HexSide::Write).bytes[1..128], &bytes[1..]);
    assert!(state.hex_has_data(HexSide::Write));
    cleanup(&[path]);
}

#[test]
fn swap_buffers_routes_to_read_to_write_and_notice_priority_is_localized() {
    let mut state = state_for(MockProfile::Ch341a, false);
    wait_connected(&mut state);
    pump(&mut state, |s| {
        s.hex_has_data(HexSide::Read) && s.hex_has_data(HexSide::Write)
    });
    settle(&mut state);
    let read_bytes = state.hex.buffer(HexSide::Read).bytes.clone();
    assert!(!read_bytes.is_empty());
    let rev = state.buffer.revision;
    assert!(state.action_enabled(Action::SwapBuffers));
    assert!(state.apply_action(Action::SwapBuffers));
    pump(&mut state, |s| {
        s.hex.buffer(HexSide::Write).bytes == read_bytes && s.buffer.revision > rev
    });
    settle(&mut state);
    assert_eq!(state.hex.buffer(HexSide::Write).bytes, read_bytes);
    assert!(
        !state
            .logs
            .iter()
            .any(|entry| matches!(&entry.msg, crate::i18n::LogMsg::ActionStub { .. }))
    );
    assert!(!has_result(&state, |msg| matches!(
        msg,
        ResultMsg::Stub { .. }
    )));

    // Indeterminate overrides every other notice and is localized.
    state.uncertain = true;
    assert_eq!(state.notice(), Some(NoticeKind::Uncertain));
    assert_eq!(state.program_deny(), Some(WriteDeny::Uncertain));
    let zh = state.notice_text(Lang::Zh).unwrap();
    assert!(zh.contains("重新检测"));
    state.toggle_lang();
    let en = state.notice_text(Lang::En).unwrap();
    assert!(
        en.contains("re-detect")
            || en.contains("Re-detect")
            || en.to_lowercase().contains("detect")
    );
}

#[test]
fn hotplug_events_trigger_device_refresh_through_fake_watcher() {
    let engine = Engine::spawn();
    let cfg = Config {
        lang: Lang::Zh,
        device: Some(DeviceChoice::Mock(MockProfile::Ch341a)),
        empty: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine_inner(cfg, engine, None);
    wait_connected(&mut state);
    // Inject the fake watcher after connect so the queued rescan cannot be
    // consumed by an earlier periodic poll. Force the poll interval to elapse;
    // the rescan must trigger a device-list refresh command to the engine.
    let mut watcher = FakeHotplugWatcher::new();
    watcher.push_rescan();
    assert_eq!(watcher.pending_len(), 1);
    state.hotplug = Some(Box::new(watcher));
    state.last_hotplug_poll =
        omniprog_platform::monotonic_now() - std::time::Duration::from_secs(1);
    let before_logs = state.logs.len();
    assert!(state.tick());
    pump(&mut state, |s| {
        s.logs[before_logs.min(s.logs.len())..].iter().any(|entry| {
            matches!(
                &entry.msg,
                crate::i18n::LogMsg::Engine {
                    id: MessageId::DevicesListed,
                    ..
                }
            )
        })
    });
    assert!(state.connected);
}

#[test]
fn pure_model_helpers_range_modes_selection_info_and_ui_toggles() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);

    state.set_offset_text("0x100".into());
    state.set_length_text("0x40".into());
    assert_eq!(state.effective_range(), Ok((0x100, 0x40)));
    assert!(state.toggle_range_mode());
    assert_eq!(state.range_mode, RangeMode::StartEnd);
    assert_eq!(state.length_text, "0x140");
    assert_eq!(state.effective_range(), Ok((0x100, 0x40)));
    assert!(state.toggle_range_mode());
    assert_eq!(state.length_text, "0x40");

    // Fill-all uses the selected chip size.
    assert!(state.apply_ui_action(UiAction::FillAll));
    let chip_len = state.selected_chip_info().unwrap().size_bytes;
    assert_eq!(state.parse_offset(), Ok(0));
    assert_eq!(state.parse_second(), Ok(chip_len));

    // Jump + selection info + copy.
    state.set_offset_text("0x20".into());
    state.set_length_text("0x10".into());
    let bytes = sample_bytes(128);
    let path = load_bytes(&mut state, &bytes);
    assert!(state.apply_ui_action(UiAction::Jump));
    select_range(&mut state, HexSide::Write, 0x20, 0x2F);
    let info = state.selection_info().expect("selection info");
    assert_eq!(info.start, 0x20);
    assert_eq!(info.end_inclusive, 0x2F);
    assert_eq!(info.len, 16);
    assert_eq!(info.crc32, omniprog_core::crc32(&bytes[0x20..0x30]));
    assert!(state.copy_selection().is_some());

    // Tab switching, single view and split toggles. A chip without a spare
    // plane matches the legacy behavior: the spare tab is unavailable.
    if state.tab_allowed(RegionTab::Spare) {
        assert!(state.apply_ui_action(UiAction::SelectTab(RegionTab::Spare)));
        assert_eq!(state.tab, RegionTab::Spare);
        assert!(!state.type_hex_digit(1));
        assert!(state.apply_ui_action(UiAction::SelectTab(RegionTab::Main)));
    } else {
        assert!(!state.apply_ui_action(UiAction::SelectTab(RegionTab::Spare)));
        assert_eq!(state.tab, RegionTab::Main);
    }
    assert!(state.apply_ui_action(UiAction::ToggleView));
    assert_eq!(state.hex.active, HexSide::Read);
    assert!(state.toggle_sync_scroll());
    assert!(state.apply_action(Action::ToggleSingleView));
    assert!(state.force_single);

    // SFDP / bad-block gating follows chip family.
    assert!(state.sfdp_deny().is_none());
    assert_eq!(state.badblock_deny(), None);
    cleanup(&[path]);
}

#[test]
fn message_and_diagnostic_catalogs_are_complete_in_both_languages() {
    let params = Params::new();
    for id in MessageId::ALL {
        let zh = messages::engine_message_text(Lang::Zh, *id, &params);
        let en = messages::engine_message_text(Lang::En, *id, &params);
        assert!(!zh.trim().is_empty(), "missing zh text for {}", id.as_str());
        assert!(!en.trim().is_empty(), "missing en text for {}", id.as_str());
        assert!(
            !zh.contains(id.as_str()) && !en.contains(id.as_str()),
            "engine message {} leaked raw id in catalog text: zh={zh:?} en={en:?}",
            id.as_str()
        );
    }
    let diagnostic_ids = [
        DiagnosticId::UsbMissing,
        DiagnosticId::UsbPermissionDenied,
        DiagnosticId::UsbBusy,
        DiagnosticId::UsbKernelDriverBound,
        DiagnosticId::UsbEndpointMismatch,
        DiagnosticId::UsbReady,
        DiagnosticId::UsbNodeMissing,
        DiagnosticId::UsbUnsupportedInterface,
        DiagnosticId::UsbOpenFailed,
        DiagnosticId::UsbInspectionFailed,
    ];
    for id in diagnostic_ids {
        let diagnostic = Diagnostic::new(id);
        let zh = messages::diagnostic_notice_text(Lang::Zh, &diagnostic);
        let en = messages::diagnostic_notice_text(Lang::En, &diagnostic);
        assert!(
            !zh.trim().is_empty(),
            "missing zh diagnostic for {}",
            id.as_str()
        );
        assert!(
            !en.trim().is_empty(),
            "missing en diagnostic for {}",
            id.as_str()
        );
        assert!(!messages::diagnostic_lines(Lang::Zh, &diagnostic).is_empty());
        assert!(!messages::diagnostic_lines(Lang::En, &diagnostic).is_empty());
    }
    let ro_zh = messages::read_only_reason_text(
        Lang::Zh,
        MessageId::ReadOnlyUnvalidatedFirmware,
        Some("XTW-5F"),
        Some("XTW5F-1.2.3"),
    );
    let ro_en = messages::read_only_reason_text(
        Lang::En,
        MessageId::ReadOnlyUnvalidatedFirmware,
        Some("XTW-5F"),
        Some("XTW5F-1.2.3"),
    );
    assert!(ro_zh.contains("只读") && ro_zh.contains("XTW5F-1.2.3"));
    assert!(ro_en.contains("Read-only") && ro_en.contains("XTW5F-1.2.3"));

    // Severity helper is used by result styling.
    assert_eq!(Severity::Error as u8, 3);
}

// ---------------------------------------------------------------------------
// XTW-5 control parity: offline preselect, auto-train, 36 MHz risk flow
// ---------------------------------------------------------------------------

fn offline_xtw_state() -> WorkbenchState {
    let cfg = Config {
        lang: Lang::Zh,
        device: Some(DeviceChoice::RealXtw5),
        empty: true,
        offline: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, Engine::spawn());
    settle(&mut state);
    assert!(state.is_xtw5_interface());
    assert!(!state.connected);
    state
}

fn test_chip(family: ChipFamily) -> ChipInfo {
    ChipInfo {
        engine_id: 424242,
        manufacturer: "Test".into(),
        model: "TEST-CHIP".into(),
        aliases: Vec::new(),
        family,
        family_label: match family {
            ChipFamily::SpiNor => "SPI NOR",
            ChipFamily::SpiNand => "SPI NAND",
            ChipFamily::I2cEeprom => "I2C EEPROM",
            ChipFamily::Microwire => "Microwire EEPROM",
            ChipFamily::Other => "Other",
        }
        .into(),
        geometry: omniprog_core::model::ChipGeometry::Unsupported {
            reason: "test".into(),
        },
        size_bytes: 0x10000,
        voltage: "3.3 V".into(),
        jedec: None,
        page_size: 256,
        sector_size: 4096,
        writable: true,
        supported: true,
        source_labels: Vec::new(),
        source_details: Vec::new(),
        security_registers: Vec::new(),
        security_erase_supported: false,
    }
}

#[test]
fn xtw_offline_controls_preselect_and_log_legacy_messages() {
    let mut state = offline_xtw_state();
    assert_eq!(state.channel_labels().len(), 3);
    assert_eq!(state.speed_labels().len(), 6);
    assert_eq!(state.speed_labels()[0], "Auto train");
    assert!(state.can_edit_channel());
    assert!(state.can_edit_speed());
    assert!(state.can_train_spi());
    assert!(state.can_edit_vcc());
    assert!(state.can_edit_read_boost());
    assert!(state.can_edit_write_boost());

    // Channel, VCC, boost and speed preselect offline without engine commands.
    assert!(state.set_channel_index(1));
    assert!(
        log_texts(&state)
            .iter()
            .any(|t| t == "已选择 XTW-5 SPI 通道 通道 0 (SPI1)，连接后应用")
    );
    assert!(state.set_vcc_index(1));
    assert!(
        log_texts(&state)
            .iter()
            .any(|t| t == "已选择 XTW-5 SPI VCC 覆盖: 1.8 V，连接后应用")
    );
    assert!(state.set_vcc_index(0));
    assert!(
        log_texts(&state)
            .iter()
            .any(|t| t == "已选择 XTW-5 SPI VCC 自动（跟随芯片元数据），连接后应用")
    );
    assert!(state.set_write_boost(true));
    assert!(state.write_boost_enabled);
    assert!(
        log_texts(&state)
            .iter()
            .any(|t| t == "已选择 XTW-5 写入翻倍开启，连接后应用")
    );
    assert!(state.set_read_boost(true));
    // Default speed is 18 MHz, so enabling read boost opens the risk dialog.
    assert!(matches!(
        state.overlay,
        Overlay::ReadBoostRisk(ReadBoostRiskAction::EnableReadBoost)
    ));
    assert!(!state.read_boost_enabled);
    assert!(state.read_boost_risk_accept());
    assert!(state.read_boost_enabled);
    assert!(
        log_texts(&state)
            .iter()
            .any(|t| t == "已接受 36 MHz 读取风险；读取时自动校准/补偿")
    );

    // Channel 1 (SPI2) blocks both boost toggles with the legacy warning.
    assert!(state.set_channel_index(2));
    assert!(!state.xtw_channel_allows_boost());
    assert!(state.set_read_boost(true));
    assert!(!state.read_boost_enabled);
    assert!(
        log_texts(&state)
            .iter()
            .any(|t| t.contains("当前为 XTW-5 通道 1（SPI2）"))
    );
    assert!(state.set_write_boost(true));
    assert!(!state.write_boost_enabled);
    assert!(
        log_texts(&state)
            .iter()
            .any(|t| t.contains("写入翻倍（仅通道 0/SPI1 支持）"))
    );
    assert!(state.set_channel_index(1));
    assert!(state.xtw_channel_allows_boost());

    // Offline speed selection logs and preserves the base speed index.
    assert!(state.set_speed_selector_index(2)); // 9 MHz
    assert_eq!(state.speed_index, 1);
    assert!(!state.speed_auto_train);
    assert!(
        log_texts(&state)
            .iter()
            .any(|t| t == "已选择 XTW-5 SPI 速率 9 MHz，连接后应用")
    );

    // Enable read boost at 9 MHz, then switch back to 18 MHz: the risk dialog
    // asks first; cancelling keeps the previous 9 MHz selection.
    assert!(state.set_read_boost(true));
    assert!(state.read_boost_enabled);
    assert!(state.set_speed_selector_index(1));
    assert!(matches!(
        state.overlay,
        Overlay::ReadBoostRisk(ReadBoostRiskAction::SelectSpeed(SpeedOption::Mhz18))
    ));
    assert!(state.read_boost_risk_cancel());
    assert_eq!(state.speed_index, 1);
    assert!(
        log_texts(&state)
            .iter()
            .any(|t| t == "已取消切换到 18 MHz，保持原速率")
    );

    // Auto train offline logs pending and clears manual boosts.
    assert!(state.set_read_boost(false));
    assert!(state.set_speed_selector_index(0));
    assert!(state.speed_auto_train);
    assert!(!state.read_boost_enabled);
    assert!(!state.write_boost_enabled);
    assert!(
        log_texts(&state)
            .iter()
            .any(|t| t == "已切至 Auto Train；连接并选择 SPI NOR 后自动训练")
    );
}

#[test]
fn xtw_auto_train_rejects_non_nor_selection_offline() {
    let mut state = offline_xtw_state();
    state.chips.clear();
    state.candidates.clear();
    state.chips.push(test_chip(ChipFamily::SpiNand));
    state.selected_chip = Some(0);
    state.chip_source = Some(ChipSource::Database);
    assert!(state.select_auto_train());
    assert!(!state.speed_auto_train);
    assert!(
        log_texts(&state)
            .iter()
            .any(|t| t == "XTW-5 Auto Train 仅支持 SPI NOR")
    );
}

#[test]
fn xtw_disconnect_preserves_chip_selection_and_closes_only_risk_dialog() {
    let mut state = state_for(MockProfile::Xtw5f, true);
    wait_connected(&mut state);
    let selected = state.selected_chip;
    assert!(selected.is_some());
    state.overlay = Overlay::ReadBoostRisk(ReadBoostRiskAction::EnableReadBoost);
    assert!(state.disconnect());
    pump(&mut state, |s| !s.connected && s.session.is_none());
    settle(&mut state);
    assert_eq!(state.selected_chip, selected);
    assert!(!matches!(state.overlay, Overlay::ReadBoostRisk(_)));
}

// ---------------------------------------------------------------------------
// Fill and pattern-check dialog parity (legacy validation and messages)
// ---------------------------------------------------------------------------

#[test]
fn fill_dialog_matches_legacy_validation_messages_and_apply() {
    let mut state = state_for(MockProfile::Xtw5f, true);
    wait_connected(&mut state);
    let path = load_bytes(&mut state, &[0u8; 64]);
    let chip_size = state
        .selected_chip_info()
        .expect("selected chip")
        .size_bytes;
    let layout_main = state.buffer.layout.expect("buffer layout").main_size;

    // Invalid range syntax reports the legacy title/detail pair.
    state.range_mode = RangeMode::OffsetLength;
    state.set_offset_text("zz".into());
    state.set_length_text("0x10".into());
    assert!(state.open_fill_dialog());
    assert!(!matches!(state.overlay, Overlay::Fill(_)));
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("填充失败: 当前范围无效: 无效数值: zz")
    );
    assert!(
        result_lines(&state)
            .iter()
            .any(|line| line == "填充失败: 当前范围无效: 无效数值: zz")
    );

    // Range beyond the selected chip size is rejected by the same wrapped
    // validation message.
    let end = chip_size + 1;
    state.set_offset_text("0x0".into());
    state.set_length_text(format!("0x{end:X}"));
    assert!(state.open_fill_dialog());
    assert!(!matches!(state.overlay, Overlay::Fill(_)));
    let expected_chip_limit = format!(
        "填充失败: 当前范围无效: invalid argument: 范围: range 0x0..0x{end:x} exceeds size 0x{chip_size:x}"
    );
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some(expected_chip_limit.as_str())
    );

    // Range beyond the buffer geometry uses the FillRange validation message
    // when the chip itself is large enough.
    if layout_main < chip_size {
        let end = layout_main + 1;
        state.set_offset_text("0x0".into());
        state.set_length_text(format!("0x{end:X}"));
        assert!(state.open_fill_dialog());
        assert!(!matches!(state.overlay, Overlay::Fill(_)));
        let expected_buffer_limit =
            format!("填充失败: 填充范围: range 0x0..0x{end:x} exceeds size 0x{layout_main:x}");
        assert_eq!(
            log_texts(&state).last().map(String::as_str),
            Some(expected_buffer_limit.as_str())
        );
    }

    // A read-only view reports the legacy read-only detail.
    state.set_offset_text("0x10".into());
    state.set_length_text("0x10".into());
    state.hex.set_active(HexSide::Read);
    assert!(state.open_fill_dialog());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("填充失败: 读出缓冲为只读；请切换到写入缓冲或点击右侧写入缓冲列后再编辑")
    );
    state.hex.set_active(HexSide::Write);

    // Busy state reports the legacy busy detail.
    state.op.kind = Some(OpKind::Verify);
    assert!(state.open_fill_dialog());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("填充失败: 后台操作进行中，暂时无法编辑缓冲区")
    );
    state.op = OperationState::idle();

    // Valid dialog defaults: FF byte, both range representations populated.
    assert!(state.open_fill_dialog());
    let Overlay::Fill(dialog) = &state.overlay else {
        panic!("fill dialog did not open");
    };
    assert_eq!(dialog.target, FillTarget::MAIN);
    assert_eq!(dialog.mode, RangeMode::OffsetLength);
    assert_eq!(dialog.offset_text, "0x10");
    assert_eq!(dialog.length_text, "0x10");
    assert_eq!(dialog.start_text, "0x10");
    assert_eq!(dialog.end_text, "0x20");
    assert_eq!(dialog.value_text, "FF");

    // Cancel logs the legacy cancellation line and leaves the buffer alone.
    assert!(state.fill_dialog_cancel());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("已取消填充")
    );

    // Invalid confirmation closes the dialog and logs the legacy failure.
    assert!(state.open_fill_dialog());
    assert!(state.fill_dialog_set_field(FillField::Value, "ZZ".into()));
    assert!(state.fill_dialog_apply());
    assert!(!matches!(state.overlay, Overlay::Fill(_)));
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("填充失败: 范围或字节输入无效")
    );

    // Valid confirmation sends the fill to the engine, selects the range and
    // syncs the range fields.
    state.set_offset_text("0x0".into());
    state.set_length_text("0x40".into());
    assert!(state.open_fill_dialog());
    assert!(state.fill_dialog_set_field(FillField::Value, "0A".into()));
    let rev = state.buffer.revision;
    assert!(state.fill_dialog_apply());
    pump(&mut state, |s| s.buffer.revision > rev);
    settle(&mut state);
    assert!(
        state.hex.buffer(HexSide::Write).bytes[0x10..0x20]
            .iter()
            .all(|b| *b == 0x0A)
    );

    // Word fill aligns an odd range start down and writes little-endian words.
    state.hex.selection = [None, None];
    state.hex.cursor = [None, None];
    state.range_mode = RangeMode::OffsetLength;
    state.set_offset_text("0x21".into());
    state.set_length_text("0x4".into());
    assert!(state.open_fill_dialog());
    assert!(state.fill_dialog_toggle_fill_mode());
    let Overlay::Fill(dialog) = &state.overlay else {
        panic!("fill dialog did not open");
    };
    assert_eq!(dialog.fill_mode, FillMode::Word);
    assert!(state.fill_dialog_set_field(FillField::Value, "1234".into()));
    assert_eq!(
        state.fill_dialog_target(),
        Some((
            FillTarget::MAIN,
            ByteRange::new(0x20, 4),
            FillPattern::Word(0x1234)
        ))
    );
    let rev = state.buffer.revision;
    assert!(state.fill_dialog_apply());
    pump(&mut state, |s| s.buffer.revision > rev);
    settle(&mut state);
    assert_eq!(
        &state.hex.buffer(HexSide::Write).bytes[0x20..0x24],
        &[0x34, 0x12, 0x34, 0x12]
    );
    assert!(matches!(
        state.buffer.write_source,
        omniprog_engine::WriteBufferSource::Fill {
            pattern: FillPattern::Word(0x1234)
        }
    ));

    // Random fill writes no 0xFF bytes and is selected by the third mode.
    state.hex.selection = [None, None];
    state.hex.cursor = [None, None];
    state.set_offset_text("0x30".into());
    state.set_length_text("0x10".into());
    assert!(state.open_fill_dialog());
    assert!(state.fill_dialog_toggle_fill_mode());
    assert!(state.fill_dialog_toggle_fill_mode());
    let Overlay::Fill(dialog) = &state.overlay else {
        panic!("fill dialog did not open");
    };
    assert_eq!(dialog.fill_mode, FillMode::Random);
    assert_eq!(
        state
            .fill_dialog_target()
            .map(|(_, range, pattern)| (range, pattern)),
        Some((ByteRange::new(0x30, 0x10), FillPattern::Random))
    );
    let rev = state.buffer.revision;
    assert!(state.fill_dialog_apply());
    pump(&mut state, |s| s.buffer.revision > rev);
    settle(&mut state);
    assert!(
        state.hex.buffer(HexSide::Write).bytes[0x30..0x40]
            .iter()
            .all(|b| *b != 0xFF)
    );
    assert!(matches!(
        state.buffer.write_source,
        omniprog_engine::WriteBufferSource::Fill {
            pattern: FillPattern::Random
        }
    ));

    cleanup(&[path]);
}

#[test]
fn fill_dialog_security_and_spare_errors_match_legacy() {
    let mut state = state_for(MockProfile::Xtw5f, true);
    wait_connected(&mut state);

    // Security register not read yet.
    state.security_regs.push(SecurityRegView {
        index: 0,
        number: 1,
        address: 0x0010,
        size: 16,
        data: None,
        elapsed_ms: 0,
        modified: false,
        loading: false,
    });
    state.security_index = 0;
    state.tab = RegionTab::Security;
    state.sync_security_hex();
    assert!(state.open_fill_dialog());
    assert!(!matches!(state.overlay, Overlay::Fill(_)));
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("填充失败: 安全寄存器尚未读取，无法编辑")
    );

    // Loaded security register fills locally and updates the edited bytes.
    state.security_regs[0].data = Some(vec![0x11; 16]);
    state.sync_security_hex();
    state.set_offset_text("0x0".into());
    state.set_length_text("0x10".into());
    assert!(state.open_fill_dialog());
    let Overlay::Fill(dialog) = &state.overlay else {
        panic!("security fill dialog did not open");
    };
    assert_eq!(dialog.target, FillTarget::security(0));
    assert!(state.fill_dialog_set_field(FillField::Offset, "0x4".into()));
    assert!(state.fill_dialog_set_field(FillField::Length, "0x4".into()));
    assert!(state.fill_dialog_set_field(FillField::Value, "AA".into()));
    assert!(state.fill_dialog_apply());
    assert_eq!(
        state.security_regs[0].data.as_deref(),
        Some(
            &[
                0x11, 0x11, 0x11, 0x11, 0xAA, 0xAA, 0xAA, 0xAA, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11,
                0x11, 0x11
            ][..]
        )
    );
    assert!(state.security_regs[0].modified);
    // Security register selections do not overwrite the main range fields.
    assert_eq!(state.offset_text, "0x0");
    assert_eq!(state.length_text, "0x10");

    // Spare tab without a spare area reports "current buffer not editable".
    state.tab = RegionTab::Spare;
    state.spare_hex.buffers[0].bytes.clear();
    state.spare_hex.set_active(HexSide::Write);
    assert!(state.open_fill_dialog());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("填充失败: 当前缓冲区不可编辑")
    );
}

#[test]
fn pattern_dialog_matches_legacy_validation_messages_and_actions() {
    let mut state = state_for(MockProfile::Xtw5f, true);
    wait_connected(&mut state);
    let chip_size = state
        .selected_chip_info()
        .expect("selected chip")
        .size_bytes;

    // Legacy silent no-op when disconnected.
    let mut offline = offline_xtw_state();
    let log_count = offline.logs.len();
    assert!(offline.open_pattern_dialog());
    assert_eq!(offline.logs.len(), log_count);
    assert!(!matches!(offline.overlay, Overlay::Pattern(_)));

    // Invalid number syntax is reported directly as the failure detail.
    state.range_mode = RangeMode::OffsetLength;
    state.set_offset_text("zz".into());
    state.set_length_text("0x10".into());
    assert!(state.open_pattern_dialog());
    assert!(!matches!(state.overlay, Overlay::Pattern(_)));
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("图案检查失败: 无效数值: zz")
    );
    assert!(
        result_lines(&state)
            .iter()
            .any(|line| line == "图案检查失败: 无效数值: zz")
    );

    // Zero length uses the parser's legacy message.
    state.set_offset_text("0x10".into());
    state.set_length_text("0x0".into());
    assert!(state.open_pattern_dialog());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("图案检查失败: 长度不能为 0")
    );

    // Out-of-bounds range uses the chip-size validation message.
    let end = chip_size + 1;
    state.set_offset_text("0x0".into());
    state.set_length_text(format!("0x{end:X}"));
    assert!(state.open_pattern_dialog());
    let expected_limit = format!(
        "图案检查失败: invalid argument: 范围: range 0x0..0x{end:x} exceeds size 0x{chip_size:x}"
    );
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some(expected_limit.as_str())
    );

    // Valid dialog defaults.
    state.set_offset_text("0x10".into());
    state.set_length_text("0x10".into());
    assert!(state.open_pattern_dialog());
    let Overlay::Pattern(dialog) = &state.overlay else {
        panic!("pattern dialog did not open");
    };
    assert_eq!(
        dialog.range,
        omniprog_core::range::ByteRange::new(0x10, 0x10)
    );
    assert!(!dialog.dword);
    assert_eq!(dialog.value_text, "FF");

    // Cancel logs the legacy cancellation line.
    assert!(state.pattern_dialog_cancel());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("已取消图案检查")
    );

    // Invalid value on confirmation closes and logs the legacy failure.
    assert!(state.open_pattern_dialog());
    assert!(state.pattern_dialog_set_value("ZZ".into()));
    assert!(state.pattern_dialog_apply());
    assert!(!matches!(state.overlay, Overlay::Pattern(_)));
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("图案检查失败: 范围或图案输入无效")
    );

    // DWORD mode with a non-multiple-of-4 range reports the same failure.
    state.set_length_text("0x11".into());
    assert!(state.open_pattern_dialog());
    assert!(state.pattern_dialog_set_dword(true));
    assert!(state.pattern_dialog_target().is_none());
    assert!(state.pattern_dialog_apply());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("图案检查失败: 范围或图案输入无效")
    );
}

// ---------------------------------------------------------------------------
// Tests: security register workflow parity
// ---------------------------------------------------------------------------

fn wait_log_text(state: &mut WorkbenchState, needle: &str) {
    pump(state, |s| {
        log_texts(s).iter().any(|line| line.contains(needle))
    });
    settle(state);
}

#[test]
fn security_register_read_edit_write_erase_and_reconnect_match_legacy() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    assert!(
        !state.security_regs.is_empty(),
        "default mock chip should expose security registers"
    );
    let size = state.security_regs[0].size;
    let number = state.security_regs[0].number;
    let address = state.security_regs[0].address;
    assert_eq!(state.offset_text, "0x0");
    assert_eq!(state.length_text, format!("0x{:X}", 0x800000));

    // Selecting the Security tab auto-reads an unloaded register (legacy
    // select_hex_tab behavior).
    let mark = state.logs.len();
    assert!(state.select_tab(RegionTab::Security));
    wait_log_after(&mut state, mark, MessageId::SecurityRegisterRead);
    let reg = state.security_regs[0].clone();
    assert_eq!(reg.data.as_ref().map(Vec::len), Some(size));
    assert!(!reg.modified && !reg.loading);
    assert_eq!(reg.number, number);
    assert_eq!(reg.address, address);
    assert!(state.tab == RegionTab::Security);

    let logs = log_texts(&state);
    let expected_log = format!(
        "安全寄存器 {number} 读取完成: 地址 0x{address:04X}, {size} B, CRC32=0x{:08X},",
        omniprog_core::crc32(reg.data.as_ref().unwrap())
    );
    assert!(
        logs.iter().any(|line| line.starts_with(&expected_log)),
        "missing read completion log: {logs:?}"
    );
    let last_result = state.results.last().expect("result entry");
    let lines = last_result.lines(Lang::Zh);
    assert_eq!(lines[0], format!("安全寄存器 {number} 已读取"));
    assert_eq!(lines[1], format!("地址: 0x{address:04X}"));
    assert_eq!(lines[2], format!("大小: {size} B"));
    assert!(lines[3].starts_with("耗时: "));
    assert_eq!(
        lines[4],
        format!("安全寄存器 {number} 已读取，数据已显示在 HEX 预览的“安全寄存器 {number}”页签。")
    );
    assert!(state.security_hex.selection[0].is_none());
    assert_eq!(state.security_hex.cursor[0], None);
    assert_eq!(state.security_hex.scroll_rows, [0, 0]);
    // Main range inputs are untouched by security selections.
    assert_eq!(state.offset_text, "0x0");

    // Completed nibble entry edits the register, advances the selection and
    // marks it modified without rewriting the main range fields.
    let before_type = state.security_regs[0].data.clone().unwrap();
    state.security_hex.selection[0] = Some(Selection::single(8));
    assert!(state.type_hex_digit(0x9));
    assert_eq!(
        state.security_regs[0].data.as_ref().unwrap()[8],
        before_type[8]
    );
    assert!(!state.security_regs[0].modified);
    assert!(state.type_hex_digit(0xE));
    assert_eq!(state.security_regs[0].data.as_ref().unwrap()[8], 0x9E);
    assert!(state.security_regs[0].modified);
    assert_eq!(state.security_hex.selection[0], Some(Selection::single(9)));
    assert_eq!(state.offset_text, "0x0");

    // Overwrite paste and insert paste follow the legacy in-place semantics.
    state.security_hex.selection[0] = Some(Selection::new(0, 3));
    let outcome = state.paste(Some("A1 B2 C3 D4"));
    assert!(matches!(
        outcome,
        crate::hex::PasteOutcome::Pasted {
            written: 4,
            addr: 0,
            ..
        }
    ));
    assert_eq!(
        &state.security_regs[0].data.as_ref().unwrap()[..4],
        &[0xA1, 0xB2, 0xC3, 0xD4]
    );
    assert_eq!(state.security_hex.selection[0], Some(Selection::new(0, 3)));
    state.security_hex.selection[0] = Some(Selection::single(0));
    let outcome = state.insert_paste(Some("EE FF"));
    assert!(matches!(
        outcome,
        crate::hex::PasteOutcome::Pasted {
            written: 2,
            addr: 0,
            ..
        }
    ));
    let data = state.security_regs[0].data.as_ref().unwrap();
    assert_eq!(data.len(), size);
    assert_eq!(&data[..4], &[0xEE, 0xFF, 0xA1, 0xB2]);
    assert_eq!(data[size - 1], before_type[size - 3]);

    // Write uses the edited cached bytes and clears the modified flag.
    let mark = state.logs.len();
    assert!(state.request_security_write());
    wait_log_after(&mut state, mark, MessageId::SecurityRegisterWritten);
    let reg = state.security_regs[0].clone();
    assert!(!reg.modified && !reg.loading);
    assert_eq!(reg.data.as_ref().unwrap()[..4], [0xEE, 0xFF, 0xA1, 0xB2]);
    let logs = log_texts(&state);
    assert!(
        logs.iter().any(|line| line.starts_with(&format!(
            "安全寄存器 {number} 写入完成: 地址 0x{address:04X}, {size} B, CRC32="
        ))),
        "missing write completion log: {logs:?}"
    );
    let lines = state.results.last().unwrap().lines(Lang::Zh);
    assert_eq!(lines[0], format!("安全寄存器 {number} 已写入"));
    assert_eq!(
        lines[4],
        format!("安全寄存器 {number} 已写入，数据已显示在 HEX 预览的“安全寄存器 {number}”页签。")
    );

    // English rendering of the same result lines and completion log.
    assert!(state.toggle_lang());
    let lines = state.results.last().unwrap().lines(Lang::En);
    assert_eq!(lines[0], format!("Security Register {number} Written"));
    assert_eq!(lines[1], format!("Address: 0x{address:04X}"));
    assert_eq!(lines[2], format!("Size: {size} B"));
    assert!(lines[3].starts_with("Time: "));
    assert_eq!(
        lines[4],
        format!(
            "Security Register {number} Written; data is shown in the Security Register {number} tab."
        )
    );
    let logs = log_texts(&state);
    assert!(
        logs.iter().any(|line| line.starts_with(&format!(
            "Security Register {number} write complete: address 0x{address:04X}, {size} B, CRC32="
        ))),
        "missing English write completion log: {logs:?}"
    );
    assert!(state.toggle_lang());

    // Erase clears the register to 0xFF and resets modified.
    let mark = state.logs.len();
    assert!(state.request_security_erase());
    wait_log_after(&mut state, mark, MessageId::SecurityRegisterErased);
    let reg = state.security_regs[0].clone();
    assert!(!reg.modified && !reg.loading);
    assert!(reg.data.as_ref().unwrap().iter().all(|b| *b == 0xFF));
    let logs = log_texts(&state);
    assert!(
        logs.iter().any(|line| line.starts_with(&format!(
            "安全寄存器 {number} 擦除完成: 地址 0x{address:04X},"
        ))),
        "missing erase completion log: {logs:?}"
    );
    let lines = state.results.last().unwrap().lines(Lang::Zh);
    assert_eq!(lines[0], format!("安全寄存器 {number} 已擦除"));
    assert_eq!(
        lines[4],
        format!("安全寄存器 {number} 已擦除，数据已显示在 HEX 预览的“安全寄存器 {number}”页签。")
    );

    // Reconnect clears cached register contents even for the same selection.
    assert!(state.disconnect());
    pump(&mut state, |s| !s.connected && s.session.is_none());
    settle(&mut state);
    assert!(state.security_regs[0].data.is_none());
    assert!(state.connect());
    wait_connected(&mut state);
    if let Some(reg) = state.security_regs.first() {
        assert!(reg.data.is_none());
        assert!(!reg.modified && !reg.loading);
    }
}

#[test]
fn security_register_local_errors_and_silent_guards_match_legacy() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    let number = state.security_regs[0].number;
    let size = state.security_regs[0].size;

    // Write before the register has been read reports the legacy local error.
    state.tab = RegionTab::Security;
    state.security_regs[0].data = None;
    state.security_regs[0].modified = false;
    state.sync_security_hex();
    let mark = state.logs.len();
    assert!(state.request_security_write());
    assert_eq!(state.logs.len(), mark + 1);
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("写入安全寄存器失败: 安全寄存器尚未读取")
    );
    let lines = result_lines(&state);
    assert!(
        lines
            .iter()
            .any(|line| line == "写入安全寄存器失败: 安全寄存器尚未读取")
    );
    assert!(state.op.kind.is_none());

    // Unsupported erase profile reports the legacy local error once loaded.
    state.security_regs[0].data = Some(vec![0x00; size]);
    state.sync_security_hex();
    let idx = state.selected_chip.expect("selected chip");
    state.chips[idx].security_erase_supported = false;
    let mark = state.logs.len();
    assert!(state.request_security_erase());
    assert_eq!(state.logs.len(), mark + 1);
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("擦除安全寄存器失败: 当前芯片的安全寄存器配置不支持擦除命令")
    );
    assert!(result_lines(&state).iter().any(|line| {
        line == "擦除安全寄存器失败: 当前芯片的安全寄存器配置不支持擦除命令"
    }));
    assert!(state.op.kind.is_none());

    // Busy/no-session guards are silent no-ops.
    state.tab = RegionTab::Security;
    let mark = state.logs.len();
    assert!(state.disconnect());
    pump(&mut state, |s| !s.connected);
    settle(&mut state);
    let after_disconnect = state.logs.len();
    assert!(!state.request_security_read());
    assert!(!state.request_security_write());
    assert!(!state.request_security_erase());
    assert_eq!(state.logs.len(), after_disconnect);
    assert!(after_disconnect >= mark);
    assert_eq!(state.op.kind, None);
    let _ = number;
}

#[test]
fn security_edit_paste_copy_and_fill_errors_match_legacy() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    let number = state.security_regs[0].number;
    let size = state.security_regs[0].size;

    // Unread register: paste/type/fill diagnostics use the exact legacy
    // titles and details instead of the old generic key.
    state.tab = RegionTab::Security;
    state.security_regs[0].data = None;
    state.sync_security_hex();
    let mark = state.logs.len();
    let outcome = state.paste(Some("AA BB"));
    assert!(matches!(outcome, crate::hex::PasteOutcome::Invalid));
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("粘贴失败: 安全寄存器尚未读取，无法编辑")
    );
    let outcome = state.insert_paste(Some("AA"));
    assert!(matches!(outcome, crate::hex::PasteOutcome::Invalid));
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("插入粘贴失败: 安全寄存器尚未读取，无法编辑")
    );
    assert_eq!(
        result_lines(&state).last().map(String::as_str),
        Some("插入粘贴失败: 安全寄存器尚未读取，无法编辑")
    );
    assert!(state.logs.len() >= mark + 2);

    // Loaded register: empty clipboard, end-of-buffer, copy and copy errors.
    state.security_regs[0].data = Some(vec![0x11; size]);
    state.sync_security_hex();
    let outcome = state.paste(Some("   "));
    assert!(matches!(outcome, crate::hex::PasteOutcome::Invalid));
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("粘贴失败: 剪贴板内容为空")
    );
    // A paste starting at the last byte is clipped to the available space.
    state.security_hex.selection[0] = Some(Selection::single(size - 1));
    let outcome = state.paste(Some("AA BB"));
    assert!(matches!(
        outcome,
        crate::hex::PasteOutcome::Pasted {
            written: 1,
            addr,
            ..
        } if addr == size - 1
    ));
    assert_eq!(
        state.security_regs[0].data.as_ref().unwrap()[size - 1],
        0xAA
    );
    assert!(state.security_regs[0].modified);

    // Copy without a selection reports the legacy copy failure and logs the
    // legacy success line with the selection range.
    state.security_hex.selection[0] = None;
    state.security_hex.cursor[0] = None;
    assert!(state.copy_selection().is_none());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("复制失败: 当前没有选区")
    );
    state.security_hex.selection[0] = Some(Selection::new(0, 3));
    let copied = state.copy_selection().expect("copy selection");
    assert_eq!(copied.bytes, vec![0x11; 4]);
    state.confirm_copied(&copied);
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("已复制选区 0x0..0x4（4 字节）到剪贴板")
    );
    assert!(state.toggle_lang());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("Copied selection 0x0..0x4 (4 bytes) to clipboard")
    );
    assert!(state.toggle_lang());

    // Buffer paste uses clipboard text fallback for non-hex strings and
    // reports the legacy empty-clipboard error.
    assert!(state.select_tab(RegionTab::Main));
    let bytes = vec![0u8; 32];
    let path = load_bytes(&mut state, &bytes);
    let outcome = state.paste(Some("   "));
    assert!(matches!(outcome, crate::hex::PasteOutcome::Invalid));
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("粘贴失败: 剪贴板内容为空")
    );
    state.hex.selection[0] = Some(Selection::single(4));
    let outcome = state.paste(Some("Hi!"));
    assert!(matches!(
        outcome,
        crate::hex::PasteOutcome::Pasted {
            written: 3,
            addr: 4,
            ..
        }
    ));
    pump(&mut state, |s| {
        s.buffer.revision > 0 && {
            let b = &s.hex.buffer(HexSide::Write).bytes;
            b.len() >= 7 && &b[4..7] == b"Hi!"
        }
    });
    settle(&mut state);
    assert_eq!(&state.hex.buffer(HexSide::Write).bytes[4..7], b"Hi!");
    let _ = number;
    cleanup(&[path]);
}

#[test]
fn security_error_and_info_formatting_match_legacy_bilingual() {
    use crate::i18n::UiError;

    // Prepare-gate and read error mappings.
    let mismatch = Params::new()
        .with_text("mutation", "security_register_write")
        .with_text("security_reason", "data_length_mismatch")
        .with_u64("number", 2)
        .with_u64("actual_len", 10)
        .with_u64("expected_len", 256);
    assert_eq!(
        messages::security_failure_parts(
            Lang::Zh,
            MessageId::SecurityRegisterWriteFailed,
            &mismatch,
            None
        ),
        Some((
            "写入安全寄存器失败".into(),
            "安全寄存器 2 数据长度 10 与寄存器大小 256 不一致".into()
        ))
    );
    assert_eq!(
        messages::security_failure_parts(
            Lang::En,
            MessageId::SecurityRegisterWriteFailed,
            &mismatch,
            None
        ),
        Some((
            "Write security register failed".into(),
            "Security Register 2 data length 10 does not match register size 256".into()
        ))
    );
    assert_eq!(
        messages::security_failure_parts(
            Lang::Zh,
            MessageId::MutationBlockedRangeInvalid,
            &mismatch,
            Some("ignored")
        ),
        Some((
            "写入安全寄存器失败".into(),
            "安全寄存器 2 数据长度 10 与寄存器大小 256 不一致".into()
        ))
    );

    let index = Params::new()
        .with_text("mutation", "security_register_erase")
        .with_text("security_reason", "index_out_of_range")
        .with_u64("index", 7);
    assert_eq!(
        messages::security_failure_parts(
            Lang::Zh,
            MessageId::MutationBlockedRangeInvalid,
            &index,
            None
        ),
        Some((
            "擦除安全寄存器失败".into(),
            "安全寄存器索引 7 超出范围".into()
        ))
    );
    assert_eq!(
        messages::security_failure_parts(
            Lang::En,
            MessageId::MutationBlockedRangeInvalid,
            &index,
            None
        ),
        Some((
            "Erase security register failed".into(),
            "Security register index 7 out of range".into()
        ))
    );

    let read_profile = Params::new()
        .with_text("security_action", "read")
        .with_text("security_reason", "profile_missing")
        .with_text("chip", "CHIP");
    assert_eq!(
        messages::security_failure_parts(
            Lang::Zh,
            MessageId::SecurityRegisterReadFailed,
            &read_profile,
            Some("chip has no supported security-register profile")
        ),
        Some((
            "读取安全寄存器失败".into(),
            "当前芯片没有受支持的安全寄存器配置".into()
        ))
    );
    assert_eq!(
        messages::security_failure_parts(
            Lang::En,
            MessageId::SecurityRegisterReadFailed,
            &read_profile,
            None
        ),
        Some((
            "Security register read failed".into(),
            "No supported security-register profile for this chip".into()
        ))
    );

    let no_session = Params::new()
        .with_text("mutation", "security_register_write")
        .with_text("security_reason", "no_session");
    assert_eq!(
        messages::security_failure_parts(
            Lang::Zh,
            MessageId::MutationBlockedNoSession,
            &no_session,
            None
        ),
        Some(("写入安全寄存器失败".into(), "尚未连接编程器".into()))
    );
    let no_chip = Params::new()
        .with_text("mutation", "security_register_erase")
        .with_text("security_reason", "no_chip");
    assert_eq!(
        messages::security_failure_parts(
            Lang::En,
            MessageId::MutationBlockedNoChip,
            &no_chip,
            None
        ),
        Some((
            "Erase security register failed".into(),
            "No chip selected".into()
        ))
    );

    let no_write = Params::new()
        .with_text("mutation", "security_register_write")
        .with_text("security_reason", "no_write_opcode")
        .with_text("chip", "AT25SF")
        .with_text("manufacturer", "Adesto");
    assert_eq!(
        messages::security_failure_parts(
            Lang::Zh,
            MessageId::MutationBlockedUnsupported,
            &no_write,
            None
        ),
        Some((
            "写入安全寄存器失败".into(),
            "unsupported: AT25SF (Adesto) security-register profile has no program command".into()
        ))
    );

    let no_erase = Params::new()
        .with_text("mutation", "security_register_erase")
        .with_text("security_reason", "no_erase_opcode");
    assert_eq!(
        messages::security_failure_parts(
            Lang::En,
            MessageId::MutationBlockedUnsupported,
            &no_erase,
            None
        ),
        Some((
            "Erase security register failed".into(),
            "This chip's security-register profile does not support erase".into()
        ))
    );

    // Generic safety-gate errors keep the engine wording rather than being
    // rewritten as security-specific failures.
    let generic = Params::new()
        .with_text("mutation", "write")
        .with_text("security_reason", "profile_missing");
    assert_eq!(
        messages::security_failure_parts(
            Lang::Zh,
            MessageId::MutationBlockedUnsupported,
            &generic,
            None
        ),
        None
    );

    // UiError titles/details.
    assert_eq!(
        UiError::edit(
            crate::i18n::HexEditAction::InsertPaste,
            crate::i18n::BufferEditError::EndOfBuffer
        )
        .text(Lang::Zh),
        "插入粘贴失败: 选区位于缓冲区末尾，没有可写入空间"
    );
    assert_eq!(
        UiError::edit(
            crate::i18n::HexEditAction::InsertPaste,
            crate::i18n::BufferEditError::EndOfBuffer
        )
        .text(Lang::En),
        "Paste Insert failed: Selection is at the end of the buffer; no space to write"
    );

    // Security info-bar lines, including modified suffix and window rows.
    let data = vec![0xAAu8; 256];
    let crc = omniprog_core::crc32(&data);
    assert_eq!(
        messages::security_hex_info_line(Lang::Zh, 1, 0x0010, 256, &data, 7, false, 0, 16, 16),
        format!(
            "安全寄存器 1，地址 0x0010，256 B，CRC32=0x{crc:08X}，耗时 7 ms，窗口行 0x0..0x10 / 0x10"
        )
    );
    assert_eq!(
        messages::security_hex_info_line(Lang::En, 1, 0x0010, 256, &data, 7, true, 0, 16, 16),
        format!(
            "Security Register 1, Address 0x0010, 256 B, CRC32=0x{crc:08X}, 7 ms, Modified (not written), Rows 0x0..0x10 / 0x10"
        )
    );
    assert_eq!(
        messages::security_hex_not_read_line(Lang::Zh, 2, 0x0040, 256),
        "安全寄存器 2，地址 0x0040，256 B，尚未读取"
    );
    assert_eq!(
        messages::security_hex_not_read_line(Lang::En, 2, 0x0040, 256),
        "Security Register 2, Address 0x0040, 256 B, Not read yet"
    );
}

#[test]
fn security_register_prepare_failure_logs_and_results_match_legacy() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    let size = state.security_regs[0].size;
    let number = state.security_regs[0].number;
    state.tab = RegionTab::Security;
    state.security_regs[0].data = Some(vec![0x00; size.saturating_sub(1)]);
    state.sync_security_hex();
    let mark = state.logs.len();
    assert!(state.request_security_write());
    let detail = format!(
        "安全寄存器 {number} 数据长度 {} 与寄存器大小 {size} 不一致",
        size - 1
    );
    let expected = format!("写入安全寄存器失败: {detail}");
    wait_log_text(&mut state, &expected);
    assert!(
        state.logs[mark..]
            .iter()
            .any(|entry| entry.text(Lang::Zh) == expected)
    );
    let lines = result_lines(&state);
    assert!(lines.iter().any(|line| line == "写入安全寄存器失败"));
    assert!(lines.iter().any(|line| line == &detail));
    assert_eq!(state.op.kind, None);
    assert!(!state.security_regs[0].loading);
}

// ---------------------------------------------------------------------------
// Parity regressions: auto guards, copy local errors, jump, channel cache, scroll
// ---------------------------------------------------------------------------

#[test]
fn auto_start_silent_guards_and_local_errors_match_legacy() {
    // Offline start is silent (legacy `run_auto` returns early).
    let mut offline = offline_xtw_state();
    let logs_before = offline.logs.len();
    let results_before = offline.results.len();
    assert!(offline.start_auto());
    assert_eq!(offline.logs.len(), logs_before);
    assert_eq!(offline.results.len(), results_before);

    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    let path = load_bytes(&mut state, &sample_bytes(512));

    for step in [
        AutoStepChoice::IdCheck,
        AutoStepChoice::Erase,
        AutoStepChoice::Blank,
        AutoStepChoice::Write,
        AutoStepChoice::Verify,
    ] {
        assert!(state.toggle_auto_step(step, false));
    }
    assert!(state.start_auto());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("自动操作: 至少选择一项自动步骤")
    );
    assert!(
        result_lines(&state)
            .iter()
            .any(|line| line == "自动操作: 至少选择一项自动步骤")
    );

    // Read-only chip with erase/write selected.
    assert!(state.toggle_auto_step(AutoStepChoice::Write, true));
    let selected = state.selected_chip.expect("selected chip");
    state.chips[selected].writable = false;
    assert!(state.start_auto());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("自动操作: 只读/不支持协议：擦除、写入禁用")
    );
    state.chips[selected].writable = true;

    // Invalid range parse error keeps title and detail.
    state.range_mode = RangeMode::OffsetLength;
    state.set_offset_text("zz".into());
    state.set_length_text("0x10".into());
    assert!(state.start_auto());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("范围无效: 无效数值: zz")
    );

    // Range beyond the selected chip capacity uses the legacy core text.
    let size = state.selected_chip_info().expect("chip").size_bytes;
    state.set_offset_text("0x0".into());
    state.set_length_text("0xFFFFFF".into());
    assert!(state.start_auto());
    let last = log_texts(&state).last().cloned().unwrap_or_default();
    assert!(
        last.starts_with("范围无效: invalid argument: 范围: range 0x0..0xffffff exceeds size 0x"),
        "{last}"
    );
    assert!(last.ends_with(&format!("0x{size:x}")), "{last}");
    cleanup(&[path]);
}

#[test]
fn copy_direction_label_and_local_copy_errors_match_legacy() {
    let mut offline = offline_xtw_state();
    assert_eq!(offline.copy_direction_label(), "SPI1→SPI2 ⇄");
    assert!(offline.toggle_copy_direction());
    assert_eq!(offline.copy_direction_label(), "SPI2→SPI1 ⇄");
    assert!(
        log_texts(&offline)
            .iter()
            .any(|line| line == "量产复制方向已切换为: SPI2（通道 1） → SPI1（通道 0）")
    );

    let mut state = state_for(MockProfile::Xtw5f, true);
    wait_connected(&mut state);
    state.interface_index = TransportChoice::Xtw5.index();
    if let Some(session) = state.session.as_mut() {
        session.channel_capable = true;
    }
    state.selected_chip = None;
    assert!(state.request_production_copy());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("量产（片内复制）: 尚未选择芯片")
    );

    state.selected_chip = Some(0);
    if let Some(chip) = state.chips.get_mut(0) {
        chip.writable = false;
        chip.family = ChipFamily::SpiNor;
    }
    assert!(state.request_production_copy());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("量产（片内复制）: 当前芯片不可写")
    );

    if let Some(chip) = state.chips.get_mut(0) {
        chip.writable = true;
        chip.family = ChipFamily::SpiNand;
    }
    assert!(state.request_production_copy());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("量产（片内复制）: 量产（片内复制）目前仅支持 SPI NOR 芯片")
    );
}

#[test]
fn jump_local_errors_and_quiet_success_match_legacy() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    let path = load_bytes(&mut state, &sample_bytes(128));
    let mark = state.logs.len();

    state.range_mode = RangeMode::OffsetLength;
    state.set_offset_text("zz".into());
    assert!(state.jump_to_offset());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("跳转失败: 偏移格式无效")
    );

    state.range_mode = RangeMode::StartEnd;
    state.set_offset_text("zz".into());
    assert!(state.jump_to_offset());
    assert_eq!(
        log_texts(&state).last().map(String::as_str),
        Some("跳转失败: 起点格式无效")
    );

    state.set_offset_text("0x20".into());
    let mark2 = state.logs.len();
    assert!(state.jump_to_offset());
    let sel = state.hex.selection[HexSide::Write.index()].expect("selection");
    assert_eq!(sel.start(), 0x20);
    assert_eq!(state.logs.len(), mark2, "legacy jump does not log success");
    assert!(state.logs.len() > mark);
    cleanup(&[path]);
}

#[test]
fn channel_ui_cache_preserves_chip_source_pending_nibble_and_ranges() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    let first_chip = state.selected_chip.expect("selected chip");

    state.ui_channel = 0;
    state.hex.pending[HexSide::Write.index()] = Some((0x10, 0xA));
    state.hex.selection[HexSide::Write.index()] = Some(Selection::new(4, 8));
    state.chip_source = Some(ChipSource::Detected);
    state.range_mode = RangeMode::StartEnd;
    state.offset_text = "0x100".into();
    state.length_text = "0x200".into();
    state.save_channel_ui();

    // Loading an uninitialized channel 1 resets to a clean Main view.
    state.load_channel_ui(1);
    assert_eq!(state.ui_channel, 1);
    assert_eq!(state.selected_chip, None);
    assert_eq!(state.chip_source, None);
    assert_eq!(state.hex.pending[HexSide::Write.index()], None);
    assert_eq!(state.range_mode, RangeMode::OffsetLength);

    // Populate channel 1, then switch back via ensure_ui_channel.
    state.selected_chip = Some(first_chip);
    state.chip_source = Some(ChipSource::Manual);
    state.hex.pending[HexSide::Write.index()] = Some((0x22, 0x5));
    state.ensure_ui_channel(0);
    assert_eq!(state.ui_channel, 0);
    assert_eq!(state.selected_chip, Some(first_chip));
    assert_eq!(state.chip_source, Some(ChipSource::Detected));
    assert_eq!(state.hex.pending[HexSide::Write.index()], Some((0x10, 0xA)));
    assert_eq!(
        state.hex.selection[HexSide::Write.index()],
        Some(Selection::new(4, 8))
    );
    assert_eq!(state.range_mode, RangeMode::StartEnd);
    assert_eq!(state.offset_text, "0x100");
    assert_eq!(state.length_text, "0x200");

    // Channel 1 cache keeps its own manual source and nibble.
    state.ensure_ui_channel(1);
    assert_eq!(state.chip_source, Some(ChipSource::Manual));
    assert_eq!(state.hex.pending[HexSide::Write.index()], Some((0x22, 0x5)));
}

#[test]
fn overlay_scroll_clamps_to_painted_max() {
    let mut state = offline_xtw_state();
    state.overlay_scroll_max.set(5);
    state.overlay_scroll = 3;
    assert!(state.scroll_overlay_lines(10));
    assert_eq!(state.overlay_scroll, 5);
    assert!(!state.scroll_overlay_lines(1));
    assert!(state.scroll_overlay_lines(-2));
    assert_eq!(state.overlay_scroll, 3);
    assert!(state.scroll_overlay_lines(5));
    assert!(!state.scroll_overlay_lines(1));

    // Closing an overlay resets its shared scroll position.
    state.overlay_scroll = 7;
    state.overlay = Overlay::More;
    assert!(state.close_overlay());
    assert_eq!(state.overlay_scroll, 0);
}

#[test]
fn confirm_summary_is_compact_and_details_live_behind_info_toggle() {
    let mut state = offline_xtw_state();
    let range = ByteRange::new(0x100, 0x1000);
    let view = PlanView {
        action: ConfirmActionKind::Write,
        range,
        preserve_outside: true,
        verify: true,
        differential: true,
        skip_blank: false,
        fast_verify: true,
        plan: Some(omniprog_engine::PlanSummary {
            mode: omniprog_core::plan::PlanMode::Write,
            target: range,
            affected_units: 2,
            unit_bytes: 0x2000,
            backup_bytes: 0x2000,
            program_bytes_estimate: 0x1000,
            verify_bytes_estimate: 0x1000,
            preserve_outside: true,
            notes: vec![
                "写操作未对齐到擦除单元：如果出现 0→1 位变化，需要擦除并回写整个受影响单元，范围外数据会自动保留。"
                    .into(),
            ],
        }),
        diff: Some(omniprog_engine::BufferDiffSummary {
            range,
            changed_bytes: 128,
            changed_ranges: vec![ByteRange::new(0x100, 128)],
            differential_mode: Some(omniprog_core::operation::DifferentialMode::FullRange),
            skip_blank: false,
            non_ff_bytes: None,
            segment_count: None,
        }),
    };

    let zh = view.lines(Lang::Zh);
    assert!(zh.iter().any(|line| line.contains("全量差分")));
    assert!(zh.iter().any(|line| line.starts_with("差异")));
    assert!(
        !zh.iter().any(|line| line.contains("提示:")
            || line.contains("读出基线")
            || line.contains("擦除并回写整个")),
        "summary should stay dense: {zh:?}"
    );
    let en = view.lines(Lang::En);
    assert!(en.iter().any(|line| line.contains("Full-range diff")));
    assert!(!en.iter().any(|line| line.contains("Note:")));

    // Technical rationale and geometry notes are available behind the info icon.
    let details_zh = view.detail_lines(Lang::Zh);
    assert!(
        details_zh
            .iter()
            .any(|line| line.contains("复用完整读出基线"))
    );
    assert!(details_zh.iter().any(|line| line.contains("写操作未对齐")));
    let details_en = view.detail_lines(Lang::En);
    assert!(
        details_en
            .iter()
            .any(|line| line.contains("reuses the complete read baseline"))
    );

    state.overlay = Overlay::Confirm(view);
    state.overlay_scroll = 4;
    assert!(state.toggle_confirm_details());
    assert!(state.confirm_details);
    assert_eq!(state.overlay_scroll, 0);
    assert!(state.toggle_confirm_details());
    assert!(!state.confirm_details);

    state.confirm_details = true;
    assert!(state.close_overlay());
    assert!(!state.confirm_details);
}

#[test]
fn shared_hex_selection_mirrors_panes_and_view_toggle_resets_like_legacy() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    let path = load_bytes(&mut state, &sample_bytes(256));
    assert!(state.hex.buffer(HexSide::Read).len() > 0x20);

    // Dragging in the write pane mirrors selection/cursor to the read pane.
    state.hex.begin_click(HexSide::Write, 0x10, Nibble::High);
    assert!(state.hex.drag_to(HexSide::Write, 0x1F));
    assert_eq!(
        state.hex.selection[HexSide::Write.index()],
        Some(Selection::new(0x10, 0x1F))
    );
    assert_eq!(
        state.hex.selection[HexSide::Write.index()],
        state.hex.selection[HexSide::Read.index()]
    );
    assert_eq!(
        state.hex.cursor[HexSide::Write.index()],
        state.hex.cursor[HexSide::Read.index()]
    );
    assert_eq!(state.selection_info().expect("selection info").start, 0x10);
    state.hex.end_drag();

    // Clicking inside the read-only pane updates the same shared selection.
    state.hex.begin_click(HexSide::Read, 0x20, Nibble::Low);
    assert_eq!(
        state.hex.selection[HexSide::Write.index()],
        Some(Selection::single(0x20))
    );
    assert_eq!(
        state.hex.selection[HexSide::Read.index()],
        Some(Selection::single(0x20))
    );
    // Legacy clicks select a whole byte and typing always starts with the
    // high nibble regardless of which half of the cell was clicked.
    assert_eq!(
        state.hex.cursor[HexSide::Read.index()].map(|c| c.nibble),
        Some(Nibble::High)
    );
    state.hex.end_drag();

    // A staged high nibble is shared and cancelled when the view switches.
    state.hex.begin_click(HexSide::Write, 0x40, Nibble::High);
    state.hex.end_drag();
    assert!(state.type_hex_digit(0xA));
    assert_eq!(state.hex.pending[HexSide::Write.index()], Some((0x40, 0xA)));
    assert_eq!(
        state.hex.pending[HexSide::Write.index()],
        state.hex.pending[HexSide::Read.index()]
    );
    state.hex.scroll_rows = [2, 2];
    assert!(state.apply_ui_action(UiAction::ToggleView));
    assert_eq!(state.hex.active, HexSide::Read);
    assert_eq!(state.hex.selection, [None, None]);
    assert_eq!(state.hex.cursor, [None, None]);
    assert_eq!(state.hex.pending, [None, None]);
    assert_eq!(state.hex.scroll_rows, [0, 0]);

    // focus_buffer_view preserves selection/scroll unless the tab falls back.
    state.hex.begin_click(HexSide::Write, 0x18, Nibble::High);
    state.hex.end_drag();
    state.hex.scroll_rows = [1, 1];
    assert!(state.focus_read_view());
    assert_eq!(state.hex.active, HexSide::Read);
    assert_eq!(
        state.hex.selection[HexSide::Read.index()],
        Some(Selection::single(0x18))
    );
    assert_eq!(state.hex.scroll_rows, [1, 1]);
    state.tab = RegionTab::Security;
    assert!(state.focus_write_view());
    assert_eq!(state.tab, RegionTab::Main);
    assert_eq!(state.hex.selection, [None, None]);
    assert_eq!(state.hex.scroll_rows, [0, 0]);

    // The toggle is disabled while an operation runs.
    state.op.kind = Some(OpKind::Read);
    assert!(!state.view_toggle_enabled());
    assert!(!state.apply_ui_action(UiAction::ToggleView));
    assert_eq!(state.hex.active, HexSide::Write);
    state.op = OperationState::idle();
    cleanup(&[path]);
}

#[test]
fn plan_preview_failures_match_legacy_bilingual_titles_and_results() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    let chip_size = state.selected_chip_info().expect("chip").size_bytes;
    let bad_range = ByteRange::new(chip_size.saturating_add(0x100), 0x40);
    for build in [false, true] {
        let view = PlanView {
            action: ConfirmActionKind::Write,
            range: bad_range,
            preserve_outside: true,
            verify: false,
            differential: false,
            skip_blank: false,
            fast_verify: false,
            plan: None,
            diff: None,
        };
        state.pending_preview = Some(PreviewIntent {
            view: view.clone(),
            open_confirm: build,
        });
        assert!(state.send(Command::PreviewPlan {
            request: view.request()
        }));
        pump(&mut state, |s| {
            has_result(
                s,
                |msg| matches!(msg, ResultMsg::PlanFailure(f) if f.build == build),
            )
        });
        settle(&mut state);
        let failure = match state.error_notice.as_ref() {
            Some(ErrorNotice::PlanFailure(f)) => f,
            other => panic!("expected PlanFailure notice, got {other:?}"),
        };
        assert_eq!(failure.build, build);
        assert_eq!(
            failure.title(Lang::Zh),
            if build {
                "生成操作计划失败"
            } else {
                "计划预览失败"
            }
        );
        assert_eq!(
            failure.title(Lang::En),
            if build {
                "Failed to build operation plan"
            } else {
                "Plan preview failed"
            }
        );
        assert!(failure.message(Lang::Zh).contains("plan preview"));
        assert!(failure.message(Lang::En).contains("plan preview"));
        assert!(state.logs.iter().any(|entry| matches!(
            &entry.msg,
            LogMsg::PlanFailure(f) if f.build == build
        )));
        assert!(matches!(
            &state.footer_text,
            FooterText::Result(result)
                if matches!(result.as_ref(), ResultMsg::PlanFailure(f) if f.build == build)
        ));
    }
}

#[test]
fn default_startup_selects_mock_disconnected_without_enumeration() {
    let mut state = WorkbenchState::with_engine(Config::default(), Engine::spawn());
    assert!(!state.connected);
    assert!(!state.connecting);
    assert_eq!(state.interface_index, TransportChoice::Mock.index());
    assert_eq!(state.device_combo_selection(), 0);
    pump(&mut state, |s| s.chips_total > 0 || !s.chips.is_empty());
    settle(&mut state);
    assert!(!state.connected);
    assert!(!state.connecting);
    assert!(state.selected_chip.is_none());
    assert!(!state.logs.iter().any(|entry| matches!(
        &entry.msg,
        LogMsg::Engine {
            id: MessageId::DevicesListed,
            ..
        }
    )));
}

#[test]
fn platform_interface_menu_hides_unsupported_backends_and_labels_usb_stack() {
    let mut state = WorkbenchState::with_engine(Config::default(), Engine::spawn());
    let labels = state.interface_labels();
    let stack = omniprog_transport::usb_stack_label();
    if cfg!(windows) {
        assert_eq!(
            labels,
            vec![
                "Mock 模拟器".to_string(),
                "CH341A (WinUSB)".to_string(),
                "CH341A (libusb)".to_string(),
                "CH341A (WCH 驱动)".to_string(),
                "XTW-5 (WinUSB)".to_string(),
                "XTW100 (libusb-win32)".to_string(),
                "Minpro-I (libusb-win32)".to_string(),
                "CH347 (WCH 驱动)".to_string(),
                "XTW-3 (U盘模式)".to_string(),
                "EZP2025 (HID)".to_string(),
            ]
        );
    } else {
        assert_eq!(
            labels,
            vec![
                "Mock 模拟器".to_string(),
                format!("CH341A ({stack})"),
                format!("XTW-5 ({stack})"),
            ]
        );
        assert!(!labels.iter().any(|label| label.contains("WinUSB")));
        assert_eq!(
            TransportChoice::available(),
            &[
                TransportChoice::Mock,
                TransportChoice::WinUsb,
                TransportChoice::Xtw5
            ]
        );
        assert_eq!(
            TransportChoice::from_combo_index(2),
            Some(TransportChoice::Xtw5)
        );
        assert_eq!(TransportChoice::from_combo_index(3), None);
        assert!(!state.set_interface_index(TransportChoice::Libusb.index()));
        assert!(!state.set_interface_index(TransportChoice::Wch.index()));
        assert_eq!(state.interface_index, TransportChoice::Mock.index());
    }
    assert_eq!(state.interface_selection(), 0);

    // Selecting the XTW-5 entry maps back to its internal slot and menu row.
    assert!(state.set_interface_index(TransportChoice::Xtw5.index()));
    assert_eq!(
        state.interface_selection(),
        TransportChoice::Xtw5.combo_index()
    );

    let detail = mock_device_info(MockProfile::Xtw5f).detail;
    assert!(detail.contains(&format!("XTW-5 via {stack}")), "{detail}");
    if !cfg!(windows) {
        assert!(!detail.contains("WinUSB"), "{detail}");
    }
    assert_eq!(
        state.lang,
        Lang::Zh,
        "default configuration stays in Chinese"
    );
}

#[test]
fn startup_enumeration_skips_backends_unavailable_on_this_platform() {
    let provider = ProbeProvider::new(ProbeScript::NoDevices);
    let calls = Arc::clone(&provider.calls);
    let engine = Engine::spawn_with(provider, EngineConfig::default());
    let cfg = Config {
        lang: Lang::Zh,
        device: Some(DeviceChoice::RealXtw5),
        empty: true,
        offline: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, engine);
    pump(&mut state, |s| s.lists_ready());
    settle(&mut state);
    let mut expected = vec!["list:winusb".to_string()];
    if cfg!(windows) {
        expected.push("list:libusb".to_string());
        expected.push("list:wch".to_string());
    }
    expected.push("list:xtw5".to_string());
    if cfg!(windows) {
        expected.extend(
            ["xtw100", "minproi", "ch347", "xtw3", "ezp2025"]
                .iter()
                .map(|id| format!("list:{id}")),
        );
    }
    assert_eq!(*calls.lock().unwrap(), expected);
    assert_eq!(state.interface_index, TransportChoice::Xtw5.index());
}

#[test]
fn hotplug_filters_unrelated_devices_and_defers_matching_refresh() {
    let provider = FailingRealProvider {
        mock_calls: Arc::new(AtomicUsize::new(0)),
        devices: false,
    };
    let engine = Engine::spawn_with(provider, EngineConfig::default());
    let cfg = Config {
        lang: Lang::Zh,
        device: None,
        empty: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, engine);
    state.interface_index = TransportChoice::Xtw5.index();
    let mut watcher = FakeHotplugWatcher::new();
    watcher.push_connected(HotplugDevice {
        vendor_id: 0x1A86,
        product_id: 0x5512,
        serial: None,
        bus: None,
        address: None,
    });
    state.hotplug = Some(Box::new(watcher));
    state.last_hotplug_poll = omniprog_platform::monotonic_now() - Duration::from_secs(1);
    let before = state.logs.len();
    let _ = state.tick();
    assert!(state.pending_hotplug_refresh.is_none());
    assert!(
        !state.logs[before.min(state.logs.len())..]
            .iter()
            .any(|entry| {
                matches!(
                    &entry.msg,
                    LogMsg::Engine {
                        id: MessageId::DevicesListed,
                        ..
                    }
                )
            })
    );

    // A matching XTW-5 arrival schedules a deferred refresh instead of an
    // immediate enumeration; the rescan runs once the debounce expires.
    let mut watcher = FakeHotplugWatcher::new();
    watcher.push_connected(HotplugDevice {
        vendor_id: 0x1A86,
        product_id: 0x1001,
        serial: Some("xtw".into()),
        bus: Some("1".into()),
        address: Some(2),
    });
    state.hotplug = Some(Box::new(watcher));
    state.last_hotplug_poll = omniprog_platform::monotonic_now() - Duration::from_secs(1);
    let before = state.logs.len();
    assert!(state.tick());
    assert!(matches!(
        state.pending_hotplug_refresh,
        Some((DriverBackend::Xtw5, _))
    ));
    assert!(
        !state.logs[before.min(state.logs.len())..]
            .iter()
            .any(|entry| {
                matches!(
                    &entry.msg,
                    LogMsg::Engine {
                        id: MessageId::DevicesListed,
                        ..
                    }
                )
            })
    );
    state.last_hotplug_poll = omniprog_platform::monotonic_now();
    state.pending_hotplug_refresh = Some((
        DriverBackend::Xtw5,
        omniprog_platform::monotonic_now() - Duration::from_millis(1),
    ));
    let before = state.logs.len();
    assert!(state.tick());
    pump(&mut state, |s| {
        s.logs[before.min(s.logs.len())..].iter().any(|entry| {
            matches!(
                &entry.msg,
                LogMsg::Engine {
                    id: MessageId::DevicesListed,
                    ..
                }
            )
        })
    });

    // Removal notifications must not disturb a simulated session.
    let mut mock_state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut mock_state);
    mock_state.interface_index = TransportChoice::Xtw5.index();
    let mut watcher = FakeHotplugWatcher::new();
    watcher.push_disconnected(Some(HotplugDevice {
        vendor_id: 0x1A86,
        product_id: 0x1001,
        serial: Some("xtw".into()),
        bus: Some("1".into()),
        address: Some(2),
    }));
    watcher.push(HotplugEvent::Rescan);
    mock_state.hotplug = Some(Box::new(watcher));
    mock_state.last_hotplug_poll = omniprog_platform::monotonic_now() - Duration::from_secs(1);
    assert!(mock_state.tick());
    assert!(mock_state.connected);
}

#[test]
fn mock_connect_reports_selected_legacy_board_profile() {
    let mut state = WorkbenchState::with_engine(Config::default(), Engine::spawn());
    assert_eq!(state.interface_index, TransportChoice::Mock.index());
    assert_eq!(state.profile_labels().len(), 3);
    assert_eq!(state.profile_labels()[0], "CH341A 3.3V 配置");
    assert!(state.set_profile_index(1));
    assert_eq!(state.profile_id_current(), "ch341a_5v");
    assert!(state.connect());
    wait_connected(&mut state);
    assert_eq!(
        state.connection_summary(Lang::Zh).as_deref(),
        Some("Mock 模拟器已连接，板型 ch341a_5v")
    );
    assert!(state.logs.iter().any(|entry| match &entry.msg {
        LogMsg::Engine { id, params, .. } if *id == MessageId::MockConnected => {
            params.get("profile").and_then(|v| v.as_text()) == Some("ch341a_5v")
        }
        _ => false,
    }));
}

// ---------------------------------------------------------------------------
// Audit follow-up: legacy edge cases and navigation parity
// ---------------------------------------------------------------------------

fn inject_spare_bytes(state: &mut WorkbenchState) {
    state.hex.dual = false;
    state.spare_hex.buffers[0].bytes = vec![0xFF; 0x20];
    state.spare_hex.buffers[1].bytes = vec![0xFF; 0x20];
}

#[test]
fn mock_connect_with_unsupported_chip_stays_connected_and_recovers() {
    let mut state = state_for(MockProfile::Generic, true);
    wait_connected(&mut state);
    assert!(state.disconnect());
    pump(&mut state, |s| !s.connected && s.session.is_none());
    settle(&mut state);

    // AT90S1200 is a searchable bundled record with unsupported geometry.
    assert!(state.set_search_query("AT90S1200".into()));
    let rev = state.candidates_rev;
    assert!(state.find_candidates());
    pump(&mut state, |s| {
        s.candidates_rev != rev && s.candidates.iter().any(|&idx| !s.chips[idx].supported)
    });
    settle(&mut state);
    let unsupported = state
        .candidates
        .iter()
        .copied()
        .find(|&idx| !state.chips[idx].supported)
        .expect("unsupported candidate");
    if state.selected_chip != Some(unsupported) {
        assert!(state.select_candidate_chip(unsupported));
    }
    pump(&mut state, |s| {
        s.selected_chip
            .and_then(|idx| s.chips.get(idx))
            .is_some_and(|chip| !chip.supported)
            && !s.connecting
    });
    settle(&mut state);
    assert!(!state.connected);

    assert!(state.connect());
    pump(&mut state, |s| s.connected && !s.connecting);
    settle(&mut state);
    assert!(state.connected);
    assert!(!state.connecting);
    assert!(state.buffers_ready);
    assert!(state.logs.iter().any(|entry| matches!(
        &entry.msg,
        LogMsg::Engine {
            id: MessageId::MockChipNotCreated,
            ..
        }
    )));
    assert!(state.action_enabled(Action::Disconnect));
    assert!(!state.action_enabled(Action::Connect));

    // Selecting a supported chip while attached creates the simulator session
    // and makes normal operations usable without reconnecting.
    assert!(state.set_search_query("W25Q64".into()));
    let rev = state.candidates_rev;
    assert!(state.find_candidates());
    pump(&mut state, |s| {
        s.candidates_rev != rev && s.candidates.iter().any(|&idx| s.chips[idx].supported)
    });
    settle(&mut state);
    let supported = state
        .candidates
        .iter()
        .copied()
        .find(|&idx| state.chips[idx].supported)
        .expect("supported candidate");
    assert!(state.select_candidate_chip(supported));
    pump(&mut state, |s| {
        s.selected_chip
            .and_then(|idx| s.chips.get(idx))
            .is_some_and(|chip| chip.supported)
            && s.buffers_ready
            && s.logs.iter().any(|entry| {
                matches!(
                    &entry.msg,
                    LogMsg::Engine {
                        id: MessageId::MockChipReady,
                        ..
                    }
                )
            })
    });
    settle(&mut state);
    state.set_offset_text("0x0".into());
    state.set_length_text("0x100".into());
    let read_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Read));
    wait_read_completed(&mut state, read_mark);
    assert!(state.hex_has_data(HexSide::Read));

    assert!(state.disconnect());
    pump(&mut state, |s| !s.connected && s.session.is_none());
    settle(&mut state);
    assert!(!state.connected);
}

#[test]
fn operations_preserve_legacy_hex_tab_focus_rules() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    let path = load_bytes(&mut state, &sample_bytes(256));
    state.set_offset_text("0x0".into());
    state.set_length_text("0x100".into());

    // Read focuses the read buffer but keeps a spare tab when spare data exists.
    inject_spare_bytes(&mut state);
    state.tab = RegionTab::Spare;
    let read_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Read));
    assert_eq!(state.tab, RegionTab::Spare);
    wait_read_completed(&mut state, read_mark);
    settle(&mut state);

    // Blank and Verify do not reset the tab at all (including Security).
    inject_spare_bytes(&mut state);
    state.tab = RegionTab::Spare;
    assert!(state.begin_operation(OpKind::Blank));
    assert_eq!(state.tab, RegionTab::Spare);
    pump(&mut state, |s| s.op.kind.is_none());
    settle(&mut state);

    state.tab = RegionTab::Security;
    assert!(state.begin_operation(OpKind::Verify));
    assert_eq!(state.tab, RegionTab::Security);
    pump(&mut state, |s| s.op.kind.is_none());
    settle(&mut state);
    assert_eq!(state.tab, RegionTab::Security);

    // Read on the Security tab falls back to Main at focus time like legacy.
    state.tab = RegionTab::Security;
    let read_mark = state.logs.len();
    assert!(state.begin_operation(OpKind::Read));
    assert_eq!(state.tab, RegionTab::Main);
    wait_read_completed(&mut state, read_mark);
    settle(&mut state);

    // Write focuses the write buffer before confirmation but preserves Spare.
    inject_spare_bytes(&mut state);
    state.tab = RegionTab::Spare;
    let write_mark = state.logs.len();
    assert!(state.request_confirm(ConfirmActionKind::Write));
    pump(&mut state, |s| matches!(s.overlay, Overlay::Confirm(_)));
    settle(&mut state);
    assert_eq!(state.tab, RegionTab::Spare);
    assert!(state.confirm_accept());
    assert_eq!(state.tab, RegionTab::Spare);
    wait_log_after(&mut state, write_mark, MessageId::WriteCompleted);
    settle(&mut state);

    // Erase keeps the Security tab through confirmation and execution.
    state.tab = RegionTab::Security;
    let erase_mark = state.logs.len();
    assert!(state.request_confirm(ConfirmActionKind::Erase));
    pump(&mut state, |s| matches!(s.overlay, Overlay::Confirm(_)));
    settle(&mut state);
    assert_eq!(state.tab, RegionTab::Security);
    assert!(state.confirm_accept());
    assert_eq!(state.tab, RegionTab::Security);
    wait_log_after(&mut state, erase_mark, MessageId::EraseCompleted);
    settle(&mut state);
    assert_eq!(state.tab, RegionTab::Security);

    cleanup(&[path]);
}

#[test]
fn log_and_results_scroll_anchor_when_reading_history() {
    let mut state = WorkbenchState::with_engine(Config::default(), Engine::spawn());
    state.logs.clear();
    state.results.clear();
    for _ in 0..10 {
        state.push_log(
            Severity::Info,
            LogMsg::Ui {
                key: crate::i18n::Key::UiConfirmCancelled,
            },
        );
    }
    state.set_pane_view_lines(5, 4);
    assert!(state.scroll_log_lines(3));
    let top_index = state.logs.len() - state.log_scroll - 5;
    let top_time = state.logs[top_index].time.clone();
    state.push_log(
        Severity::Info,
        LogMsg::Ui {
            key: crate::i18n::Key::UiCancelLoad,
        },
    );
    assert_eq!(state.log_scroll, 4);
    assert_eq!(state.logs.len() - state.log_scroll - 5, top_index);
    assert_eq!(state.logs[top_index].time, top_time);
    assert!(state.jump_log_latest());
    state.push_log(
        Severity::Info,
        LogMsg::Ui {
            key: crate::i18n::Key::UiCancelSave,
        },
    );
    assert_eq!(state.log_scroll, 0);

    for index in 0..10 {
        let key = if index % 2 == 0 {
            crate::i18n::Key::UiConfirmCancelled
        } else {
            crate::i18n::Key::UiCancelLoad
        };
        state.push_result(Severity::Info, ResultMsg::Ui { key });
    }
    state.set_pane_view_lines(5, 4);
    assert_eq!(state.result_line_count(), 10);
    assert!(state.scroll_detail_lines(2));
    let before: Vec<String> = state
        .results
        .iter()
        .flat_map(|entry| entry.lines(state.lang))
        .collect();
    let top_index = before.len() - state.detail_scroll - 4;
    let top_text = before[top_index].clone();
    state.push_result(
        Severity::Info,
        ResultMsg::Ui {
            key: crate::i18n::Key::UiCancelSave,
        },
    );
    let after: Vec<String> = state
        .results
        .iter()
        .flat_map(|entry| entry.lines(state.lang))
        .collect();
    assert_eq!(after.len(), 11);
    assert_eq!(state.detail_scroll, 3);
    assert_eq!(after.len() - state.detail_scroll - 4, top_index);
    assert_eq!(after[top_index], top_text);
    assert!(state.jump_detail_latest());
    state.push_result(
        Severity::Info,
        ResultMsg::Ui {
            key: crate::i18n::Key::UiCancelBackupDir,
        },
    );
    assert_eq!(state.detail_scroll, 0);
}

#[test]
fn manual_connect_with_empty_device_list_attempts_backend_and_reports_error() {
    let provider = FailingRealProvider {
        mock_calls: Arc::new(AtomicUsize::new(0)),
        devices: false,
    };
    let engine = Engine::spawn_with(provider, EngineConfig::default());
    let cfg = Config {
        lang: Lang::En,
        device: Some(DeviceChoice::RealXtw5),
        empty: true,
        hotplug: false,
        ..Config::default()
    };
    let mut state = WorkbenchState::with_engine(cfg, engine);
    pump(&mut state, |s| s.lists_ready());
    settle(&mut state);
    assert!(!state.connected);
    assert!(state.devices.is_empty());
    assert_eq!(state.interface_index, TransportChoice::Xtw5.index());
    assert!(state.action_enabled(Action::Connect));

    let mark = state.logs.len();
    assert!(state.connect());
    pump(&mut state, |s| {
        !s.connecting
            && has_result(
                s,
                |msg| matches!(msg, ResultMsg::EngineError { id, .. } if *id == MessageId::ConnectionFailed),
            )
    });
    settle(&mut state);
    assert!(!state.connected);
    assert!(!state.connecting);
    assert!(state.connection_error.is_some());
    assert!(matches!(
        state.notice(),
        Some(NoticeKind::Diagnostic) | Some(NoticeKind::ConnectionFailed)
    ));
    assert!(
        !state.logs[mark..]
            .iter()
            .any(|entry| matches!(&entry.msg, LogMsg::NoPhysicalDevice))
    );
    let details = result_lines(&state).join("\n");
    assert!(
        details.to_ascii_lowercase().contains("connect") || details.contains("连接"),
        "missing connection failure details: {details}"
    );
}

#[test]
fn hex_resize_across_layout_breakpoints_resets_scroll() {
    let mut state = WorkbenchState::with_engine(Config::default(), Engine::spawn());
    for ws in [
        &mut state.hex,
        &mut state.spare_hex,
        &mut state.security_hex,
    ] {
        ws.buffers[0].bytes = vec![0; 0x4000];
        ws.buffers[1].bytes = vec![0; 0x4000];
    }
    state.set_hex_layout(false, false, 4);
    assert!(state.hex.dual);
    state.hex.scroll_rows = [5, 5];
    state.spare_hex.scroll_rows = [2, 2];
    state.set_hex_layout(false, false, 4);
    assert_eq!(state.hex.scroll_rows, [5, 5]);
    assert_eq!(state.spare_hex.scroll_rows, [2, 2]);

    // Crossing the compact/full ASCII breakpoint resets to the first row.
    state.set_hex_layout(false, true, 4);
    assert_eq!(state.hex.scroll_rows, [0, 0]);
    assert_eq!(state.spare_hex.scroll_rows, [0, 0]);

    state.hex.scroll_rows = [3, 3];
    state.spare_hex.scroll_rows = [1, 1];
    // Crossing dual/single resets every plane, matching legacy layout mode 0.
    state.set_hex_layout(true, false, 4);
    assert!(!state.hex.dual);
    assert_eq!(state.hex.scroll_rows, [0, 0]);
    assert_eq!(state.spare_hex.scroll_rows, [0, 0]);

    // A row-count change inside one mode only clamps, keeping the position.
    state.hex.scroll_rows = [2, 2];
    state.set_hex_layout(true, false, 6);
    assert_eq!(state.hex.scroll_rows, [2, 2]);
}

#[test]
fn repeat_write_replays_last_intent_through_confirmation() {
    let mut state = state_for(MockProfile::Ch341a, true);
    wait_connected(&mut state);
    let path = load_bytes(&mut state, &sample_bytes(1024));

    // No previous write: safe no-op with a hint, never opens the dialog.
    state.last_write = None;
    let mark = state.logs.len();
    assert!(state.repeat_write());
    assert!(matches!(state.overlay, Overlay::None));
    assert!(state.logs[mark..].iter().any(|entry| matches!(
        entry.msg,
        LogMsg::Ui {
            key: crate::i18n::Key::UiNoRepeatWrite
        }
    )));

    // First confirmed write captures range and options.
    state.set_range_values(0, 0x200);
    state.options.differential_write = false;
    state.options.skip_blank = true;
    state.options.verify_after_write = false;
    assert!(state.request_confirm(ConfirmActionKind::Write));
    pump(&mut state, |s| matches!(s.overlay, Overlay::Confirm(_)));
    assert!(state.confirm_accept());
    let mark = state.logs.len();
    wait_log_after(&mut state, mark, MessageId::WriteCompleted);
    settle(&mut state);

    // Change UI state, then F2 repeats the recorded intent via a fresh plan
    // preview and confirmation with the recorded range/options restored.
    state.set_range_values(0x100, 0x40);
    state.options.differential_write = true;
    state.options.skip_blank = false;
    state.options.verify_after_write = true;
    assert!(state.repeat_write());
    pump(&mut state, |s| matches!(s.overlay, Overlay::Confirm(_)));
    let Overlay::Confirm(view) = &state.overlay else {
        panic!("repeat write must open confirmation");
    };
    assert_eq!(view.range, ByteRange::new(0, 0x200));
    assert!(!view.differential);
    assert!(view.skip_blank);
    assert!(!view.verify);
    assert!(!state.options.differential_write);
    assert!(state.options.skip_blank);
    assert!(!state.options.verify_after_write);
    assert_eq!(state.offset_text, "0x0");
    assert_eq!(state.length_text, "0x200");
    assert!(state.confirm_cancel());
    cleanup(&[path]);
}

#[test]
fn chip_info_copy_includes_provenance_for_details_view() {
    let mut state = offline_xtw_state();
    state.chips.clear();
    state.candidates.clear();
    state.chips.push(test_chip(ChipFamily::SpiNor));
    state.chips[0].source_labels = vec!["vendor".into()];
    state.chips[0].source_details = vec!["omniprog chip database / vendor datasheet".into()];
    state.selected_chip = Some(0);
    let text = state.copy_chip_info_text().expect("chip info text");
    assert!(text.contains("来源详情:"));
    assert!(text.contains("omniprog chip database / vendor datasheet"));
}
