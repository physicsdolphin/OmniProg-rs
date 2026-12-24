// SPDX-License-Identifier: GPL-3.0-or-later
//! USB hotplug notification abstraction.
//!
//! A [`HotplugWatcher`] is a polled stream of [`HotplugEvent`]s. Events are
//! deliberately only identity hints that availability changed: consumers must
//! re-enumerate devices and refresh their device list. They must **never**
//! automatically reconnect to a device, re-arm an operation, or resume a
//! write/erase/read that was interrupted by a disconnect. Those decisions
//! belong to the engine's explicit prepare/execute flow.
//!
//! The system watcher prefers `nusb::watch_devices()` on Linux, Windows and
//! macOS and falls back to [`PollingHotplugWatcher`], which compares snapshots
//! from `omniprog_transport::inspect_usb_devices()`. Tests inject
//! [`FakeHotplugWatcher`].

use std::collections::VecDeque;
use std::time::Duration;

use omniprog_transport::diag::{UsbDeviceDiagnostic, inspect_usb_devices};

/// Suggested interval for callers that poll the watcher from a UI timer.
pub const HOTPLUG_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Minimal device identity carried by a hotplug notification.
///
/// This is not a stable device handle. After any event, callers must
/// re-enumerate and resolve an opaque selection when opening the device.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HotplugDevice {
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial: Option<String>,
    pub bus: Option<String>,
    pub address: Option<u8>,
}

impl HotplugDevice {
    /// Converts a read-only inspection entry into a hotplug identity summary.
    pub fn from_diagnostic(device: &UsbDeviceDiagnostic) -> Self {
        Self {
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            serial: device.serial.clone(),
            bus: Some(device.bus.clone()),
            address: Some(device.address),
        }
    }
}

/// Hotplug notification.
///
/// Every variant means "availability may have changed, refresh the device
/// list". None of them carries an instruction to open a device or resume work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotplugEvent {
    /// A USB device appeared. The summary is best-effort identity data.
    Connected(HotplugDevice),
    /// A USB device disappeared. Some backends (notably `nusb`'s
    /// `Disconnected(DeviceId)`) do not expose identity for removals.
    Disconnected(Option<HotplugDevice>),
    /// The backend cannot identify the change; re-enumerate all devices.
    Rescan,
}

/// Which implementation produced the watcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotplugBackend {
    /// `nusb::watch_devices()` OS event stream polled without blocking.
    Nusb,
    /// Periodic comparison of `inspect_usb_devices()` snapshots.
    Polling,
    /// Injectable test watcher.
    Fake,
}

/// Injectable hotplug event source.
///
/// `poll_events` must not block, must not open devices and must not mutate
/// any session state beyond the watcher's own event queue.
pub trait HotplugWatcher {
    fn backend(&self) -> HotplugBackend;
    /// Drains events that arrived since the previous poll.
    fn poll_events(&mut self) -> Vec<HotplugEvent>;
}

/// `nusb::watch_devices()` adapter, available on Linux, Windows and macOS.
///
/// `nusb`'s watch is a `futures_core::Stream`; this adapter polls it with a
/// no-op waker so the engine/UI can remain executor-agnostic and drive it
/// from a timer or worker thread.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub struct NusbHotplugWatcher {
    watch: std::pin::Pin<Box<nusb::hotplug::HotplugWatch>>,
    known: std::collections::HashMap<nusb::DeviceId, HotplugDevice>,
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
impl NusbHotplugWatcher {
    /// Creates a native hotplug watcher, or returns the OS error if the
    /// platform notification source cannot be initialized.
    pub fn new() -> Result<Self, nusb::Error> {
        let watch = nusb::watch_devices()?;
        let mut known = std::collections::HashMap::new();
        use nusb::MaybeFuture as _;
        if let Ok(devices) = nusb::list_devices().wait() {
            for info in devices {
                known.insert(info.id(), hotplug_device_from_info(&info));
            }
        }
        Ok(Self {
            watch: Box::pin(watch),
            known,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn hotplug_device_from_info(info: &nusb::DeviceInfo) -> HotplugDevice {
    HotplugDevice {
        vendor_id: info.vendor_id(),
        product_id: info.product_id(),
        serial: info.serial_number().map(str::to_owned),
        bus: Some(info.bus_id().to_owned()),
        address: Some(info.device_address()),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
impl HotplugWatcher for NusbHotplugWatcher {
    fn backend(&self) -> HotplugBackend {
        HotplugBackend::Nusb
    }

    fn poll_events(&mut self) -> Vec<HotplugEvent> {
        use futures_core::Stream;
        use nusb::hotplug::HotplugEvent as NusbEvent;
        use std::task::{Context, Poll, Waker};

        let mut cx = Context::from_waker(Waker::noop());
        let mut events = Vec::new();
        loop {
            match self.watch.as_mut().poll_next(&mut cx) {
                Poll::Ready(Some(NusbEvent::Connected(info))) => {
                    let device = hotplug_device_from_info(&info);
                    self.known.insert(info.id(), device.clone());
                    events.push(HotplugEvent::Connected(device));
                }
                Poll::Ready(Some(NusbEvent::Disconnected(id))) => {
                    events.push(HotplugEvent::Disconnected(self.known.remove(&id)));
                }
                Poll::Ready(None) | Poll::Pending => break,
            }
        }
        events
    }
}

/// Polling fallback that diffs `inspect_usb_devices()` snapshots.
///
/// The first poll records a baseline and emits no events, because callers are
/// expected to enumerate devices before or alongside starting the watcher.
#[derive(Debug, Default)]
pub struct PollingHotplugWatcher {
    last: Vec<HotplugDevice>,
    initialized: bool,
}

impl PollingHotplugWatcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Compares a snapshot with the previous one and returns connect/disconnect
    /// events. Public so callers and tests can feed snapshots from another
    /// enumeration source.
    pub fn apply_snapshot(&mut self, snapshot: Vec<HotplugDevice>) -> Vec<HotplugEvent> {
        let mut current = snapshot;
        current.sort();
        current.dedup();

        if !self.initialized {
            self.initialized = true;
            self.last = current;
            return Vec::new();
        }

        let mut events = Vec::new();
        for old in &self.last {
            if !current.contains(old) {
                events.push(HotplugEvent::Disconnected(Some(old.clone())));
            }
        }
        for new in &current {
            if !self.last.contains(new) {
                events.push(HotplugEvent::Connected(new.clone()));
            }
        }
        self.last = current;
        events
    }
}

impl HotplugWatcher for PollingHotplugWatcher {
    fn backend(&self) -> HotplugBackend {
        HotplugBackend::Polling
    }

    fn poll_events(&mut self) -> Vec<HotplugEvent> {
        let Ok(devices) = inspect_usb_devices() else {
            return Vec::new();
        };
        let snapshot = devices.iter().map(HotplugDevice::from_diagnostic).collect();
        self.apply_snapshot(snapshot)
    }
}

/// Builds the best available system watcher, falling back to polling if the
/// OS hotplug backend cannot be created.
pub fn system_hotplug_watcher() -> Box<dyn HotplugWatcher> {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    if let Ok(watcher) = NusbHotplugWatcher::new() {
        return Box::new(watcher);
    }
    Box::new(PollingHotplugWatcher::new())
}

/// Queue-based watcher for tests and deterministic UI models.
#[derive(Debug, Default)]
pub struct FakeHotplugWatcher {
    pending: VecDeque<HotplugEvent>,
}

impl FakeHotplugWatcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues an arbitrary event; it is returned by the next `poll_events`.
    pub fn push(&mut self, event: HotplugEvent) {
        self.pending.push_back(event);
    }

    pub fn push_connected(&mut self, device: HotplugDevice) {
        self.push(HotplugEvent::Connected(device));
    }

    pub fn push_disconnected(&mut self, device: Option<HotplugDevice>) {
        self.push(HotplugEvent::Disconnected(device));
    }

    pub fn push_rescan(&mut self) {
        self.push(HotplugEvent::Rescan);
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

impl HotplugWatcher for FakeHotplugWatcher {
    fn backend(&self) -> HotplugBackend {
        HotplugBackend::Fake
    }

    fn poll_events(&mut self) -> Vec<HotplugEvent> {
        self.pending.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn device(
        vendor_id: u16,
        product_id: u16,
        serial: &str,
        bus: &str,
        address: u8,
    ) -> HotplugDevice {
        HotplugDevice {
            vendor_id,
            product_id,
            serial: Some(serial.to_owned()),
            bus: Some(bus.to_owned()),
            address: Some(address),
        }
    }

    #[test]
    fn fake_watcher_drains_events_in_order() {
        let mut watcher = FakeHotplugWatcher::new();
        assert_eq!(watcher.backend(), HotplugBackend::Fake);

        let a = device(0x1A86, 0x1001, "A", "1", 2);
        let b = device(0x1A86, 0x1001, "B", "1", 3);
        watcher.push_connected(a.clone());
        watcher.push_disconnected(Some(b.clone()));
        watcher.push_rescan();
        assert_eq!(watcher.pending_len(), 3);

        assert_eq!(
            watcher.poll_events(),
            vec![
                HotplugEvent::Connected(a),
                HotplugEvent::Disconnected(Some(b)),
                HotplugEvent::Rescan,
            ]
        );
        assert!(watcher.poll_events().is_empty());
        assert_eq!(watcher.pending_len(), 0);
    }

    #[test]
    fn polled_watcher_is_injectable_as_trait_object() {
        fn consume(watcher: &mut dyn HotplugWatcher) -> Vec<HotplugEvent> {
            watcher.poll_events()
        }

        let d = device(0x1A86, 0x1001, "X", "1", 4);
        let mut fake = FakeHotplugWatcher::new();
        fake.push_connected(d.clone());
        let mut boxed: Box<dyn HotplugWatcher> = Box::new(fake);
        assert_eq!(boxed.backend(), HotplugBackend::Fake);
        assert_eq!(consume(boxed.as_mut()), vec![HotplugEvent::Connected(d)]);
    }

    #[test]
    fn polling_first_snapshot_is_baseline_and_changes_emit_events() {
        let mut watcher = PollingHotplugWatcher::new();
        assert_eq!(watcher.backend(), HotplugBackend::Polling);

        let a = device(0x1A86, 0x1001, "A", "1", 2);
        let b = device(0x1A86, 0x1001, "B", "1", 3);

        // Baseline: existing devices are not reported as newly connected.
        assert!(watcher.apply_snapshot(vec![a.clone()]).is_empty());
        // Unchanged snapshot emits nothing.
        assert!(watcher.apply_snapshot(vec![a.clone()]).is_empty());

        // Add B.
        assert_eq!(
            watcher.apply_snapshot(vec![a.clone(), b.clone()]),
            vec![HotplugEvent::Connected(b.clone())]
        );

        // Replug A at a new address: old disappears, new appears.
        let a_replugged = device(0x1A86, 0x1001, "A", "1", 9);
        assert_eq!(
            watcher.apply_snapshot(vec![a_replugged.clone(), b.clone()]),
            vec![
                HotplugEvent::Disconnected(Some(a)),
                HotplugEvent::Connected(a_replugged.clone()),
            ]
        );

        // Duplicate snapshot entries are normalised: only one removal event.
        assert_eq!(
            watcher.apply_snapshot(vec![b.clone(), b.clone()]),
            vec![HotplugEvent::Disconnected(Some(a_replugged))]
        );
        assert!(watcher.apply_snapshot(vec![b.clone()]).is_empty());
        assert_eq!(
            watcher.apply_snapshot(Vec::new()),
            vec![HotplugEvent::Disconnected(Some(b))]
        );
    }

    #[test]
    fn device_summary_copies_identity_from_diagnostic() {
        let diag = UsbDeviceDiagnostic {
            bus: "2".into(),
            address: 7,
            vendor_id: 0x1A86,
            product_id: 0x1001,
            product: Some("XTW-5".into()),
            manufacturer: Some("QinHeng".into()),
            serial: Some("SN123".into()),
            speed: Some("High".into()),
            kind: "XTW-5/XTW-5F",
            device_node: Some(PathBuf::from("/dev/bus/usb/002/007")),
            node: None,
            interfaces: Vec::new(),
        };
        assert_eq!(
            HotplugDevice::from_diagnostic(&diag),
            HotplugDevice {
                vendor_id: 0x1A86,
                product_id: 0x1001,
                serial: Some("SN123".into()),
                bus: Some("2".into()),
                address: Some(7),
            }
        );
    }

    #[test]
    fn system_watcher_uses_native_or_polling_backend() {
        let mut watcher = system_hotplug_watcher();
        assert!(matches!(
            watcher.backend(),
            HotplugBackend::Nusb | HotplugBackend::Polling
        ));
        // A poll must never panic and returns only refresh hints.
        for event in watcher.poll_events() {
            match event {
                HotplugEvent::Connected(_)
                | HotplugEvent::Disconnected(None)
                | HotplugEvent::Disconnected(Some(_))
                | HotplugEvent::Rescan => {}
            }
        }
    }
}
