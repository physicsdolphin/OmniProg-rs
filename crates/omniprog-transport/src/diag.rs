// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only USB diagnostics.
//!
//! These helpers inspect device nodes, kernel driver bindings and USB
//! descriptors. They never send chip, speed, channel, voltage or BOOT-mode
//! commands. The only device traffic performed by [`crate::probe_xtw5_readonly`]
//! is the XTW-5 firmware/model/serial text query.

use omniprog_core::error::{Error, Result};
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

pub const VID_QINHENG: u16 = 0x1A86;
pub const PID_XTW5: u16 = 0x1001;
pub const PID_CH341A: u16 = 0x5512;

/// Broad category of a failed USB open / interface claim, classified where the
/// nusb error is produced rather than by matching error strings later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbOpenProblem {
    NoDevice,
    PermissionDenied,
    Busy,
    Disconnected,
    UnsupportedInterface,
    Other,
}

pub fn classify_open_problem(err: &nusb::Error) -> UsbOpenProblem {
    match err.kind() {
        nusb::ErrorKind::NotFound => UsbOpenProblem::NoDevice,
        nusb::ErrorKind::PermissionDenied => UsbOpenProblem::PermissionDenied,
        nusb::ErrorKind::Busy => UsbOpenProblem::Busy,
        nusb::ErrorKind::Disconnected => UsbOpenProblem::Disconnected,
        nusb::ErrorKind::Unsupported => UsbOpenProblem::UnsupportedInterface,
        _ => UsbOpenProblem::Other,
    }
}

pub fn describe_open_error(device: &str, action: &str, err: &nusb::Error) -> Error {
    let hint = match classify_open_problem(err) {
        #[cfg(target_os = "linux")]
        UsbOpenProblem::PermissionDenied => format!(
            "{action} failed: permission denied ({err}). On Linux install the udev rule from \
             packaging/linux/udev/ (uaccess for desktop sessions, or the headless group rule), \
             then replug the device. Do not run as root."
        ),
        #[cfg(not(target_os = "linux"))]
        UsbOpenProblem::PermissionDenied => format!(
            "{action} failed: permission denied ({err}). Check that your user can access the \
             device, close other applications that may hold it, then replug the programmer."
        ),
        #[cfg(target_os = "linux")]
        UsbOpenProblem::Busy => format!(
            "{action} failed: device or interface is busy ({err}). Close other applications \
             using the programmer, or check for a kernel driver holding interface 0 \
             (`omniprog diag usb`)."
        ),
        #[cfg(not(target_os = "linux"))]
        UsbOpenProblem::Busy => format!(
            "{action} failed: device or interface is busy ({err}). Close other applications \
             using the programmer and replug the device."
        ),
        UsbOpenProblem::NoDevice | UsbOpenProblem::Disconnected => format!(
            "{action} failed: device is no longer connected ({err}). Replug the programmer \
             and enumerate again."
        ),
        UsbOpenProblem::UnsupportedInterface => format!(
            "{action} failed: interface is not supported by this platform or driver ({err})."
        ),
        UsbOpenProblem::Other => format!("{action} failed: {err}"),
    };
    Error::DriverUnavailable {
        device: device.to_string(),
        hint,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeAccess {
    pub path: PathBuf,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// True when the current process can open the usbfs node read/write.
    pub can_open_rw: bool,
    pub open_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbInterfaceDiagnostic {
    pub number: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// Kernel driver bound to this interface, if any.
    pub driver: Option<String>,
    pub endpoints: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDeviceDiagnostic {
    pub bus: String,
    pub address: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub product: Option<String>,
    pub manufacturer: Option<String>,
    pub serial: Option<String>,
    pub speed: Option<String>,
    pub kind: &'static str,
    pub device_node: Option<PathBuf>,
    pub node: Option<NodeAccess>,
    pub interfaces: Vec<UsbInterfaceDiagnostic>,
}

impl UsbDeviceDiagnostic {
    pub fn display_name(&self) -> String {
        self.product
            .clone()
            .unwrap_or_else(|| format!("{:04x}:{:04x}", self.vendor_id, self.product_id))
    }
}

fn device_kind(vendor_id: u16, product_id: u16) -> &'static str {
    match (vendor_id, product_id) {
        (VID_QINHENG, PID_XTW5) => "XTW-5/XTW-5F",
        (VID_QINHENG, PID_CH341A) => "CH341A",
        _ => "USB device",
    }
}

/// Enumerate known QinHeng programmer devices, their usbfs node permissions
/// and (on Linux) kernel driver bindings. Does not open the USB device.
pub fn inspect_usb_devices() -> Result<Vec<UsbDeviceDiagnostic>> {
    inspect_usb_devices_impl()
}

#[cfg(target_os = "linux")]
fn inspect_usb_devices_impl() -> Result<Vec<UsbDeviceDiagnostic>> {
    let base = Path::new("/sys/bus/usb/devices");
    let entries = std::fs::read_dir(base).map_err(|e| {
        Error::Io(std::io::Error::new(
            e.kind(),
            format!("read {}: {e}", base.display()),
        ))
    })?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // Device directories/links contain idVendor; interface links do not.
        let (Some(vendor_id), Some(product_id)) = (
            read_attr(&path, "idVendor").and_then(|v| parse_hex_u16(&v)),
            read_attr(&path, "idProduct").and_then(|v| parse_hex_u16(&v)),
        ) else {
            continue;
        };
        if vendor_id != VID_QINHENG || !matches!(product_id, PID_XTW5 | PID_CH341A) {
            continue;
        }
        let bus = read_attr(&path, "busnum").unwrap_or_else(|| "?".into());
        let address = read_attr(&path, "devnum")
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(0);
        let device_node = bus
            .parse::<u32>()
            .ok()
            .map(|b| PathBuf::from(format!("/dev/bus/usb/{b:03}/{address:03}")));
        let node = device_node.as_deref().and_then(inspect_node);
        let mut interfaces = Vec::new();
        let dev_name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(children) = std::fs::read_dir(&path) {
            for child in children.flatten() {
                let child_name = child.file_name().to_string_lossy().into_owned();
                // Interface directories are named e.g. "1-8:1.0".
                if !child_name.starts_with(&format!("{dev_name}:")) {
                    continue;
                }
                let ipath = child.path();
                let Some(number) =
                    read_attr(&ipath, "bInterfaceNumber").and_then(|v| parse_hex_u8(&v))
                else {
                    continue;
                };
                let driver = std::fs::read_link(ipath.join("driver"))
                    .ok()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
                let mut endpoints = Vec::new();
                if let Ok(eps) = std::fs::read_dir(&ipath) {
                    for ep in eps.flatten() {
                        let name = ep.file_name().to_string_lossy().into_owned();
                        if name.starts_with("ep_") {
                            endpoints.push(name);
                        }
                    }
                }
                endpoints.sort();
                interfaces.push(UsbInterfaceDiagnostic {
                    number,
                    class: read_attr(&ipath, "bInterfaceClass")
                        .and_then(|v| parse_hex_u8(&v))
                        .unwrap_or(0),
                    subclass: read_attr(&ipath, "bInterfaceSubClass")
                        .and_then(|v| parse_hex_u8(&v))
                        .unwrap_or(0),
                    protocol: read_attr(&ipath, "bInterfaceProtocol")
                        .and_then(|v| parse_hex_u8(&v))
                        .unwrap_or(0),
                    driver,
                    endpoints,
                });
            }
        }
        interfaces.sort_by_key(|i| i.number);
        out.push(UsbDeviceDiagnostic {
            bus,
            address,
            vendor_id,
            product_id,
            product: read_attr(&path, "product"),
            manufacturer: read_attr(&path, "manufacturer"),
            serial: read_attr(&path, "serial"),
            speed: read_attr(&path, "speed"),
            kind: device_kind(vendor_id, product_id),
            device_node,
            node,
            interfaces,
        });
    }
    out.sort_by(|a, b| (&a.bus, a.address).cmp(&(&b.bus, b.address)));
    Ok(out)
}

#[cfg(target_os = "linux")]
fn inspect_node(path: &Path) -> Option<NodeAccess> {
    use std::os::unix::fs::MetadataExt;

    let meta = std::fs::metadata(path).ok()?;
    let (can_open_rw, open_error) = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(_) => (true, None),
        Err(e) => (false, Some(e.to_string())),
    };
    Some(NodeAccess {
        path: path.to_path_buf(),
        mode: meta.mode() & 0o7777,
        uid: meta.uid(),
        gid: meta.gid(),
        can_open_rw,
        open_error,
    })
}

#[cfg(target_os = "linux")]
fn read_attr(dir: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(name)).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(target_os = "linux")]
fn parse_hex_u16(text: &str) -> Option<u16> {
    u16::from_str_radix(text.trim_start_matches("0x"), 16).ok()
}

#[cfg(target_os = "linux")]
fn parse_hex_u8(text: &str) -> Option<u8> {
    u8::from_str_radix(text.trim_start_matches("0x"), 16).ok()
}

#[cfg(not(target_os = "linux"))]
fn inspect_usb_devices_impl() -> Result<Vec<UsbDeviceDiagnostic>> {
    use nusb::MaybeFuture;

    let devices = nusb::list_devices()
        .wait()
        .map_err(|e| Error::Usb(e.to_string()))?;
    let mut out = Vec::new();
    for info in devices {
        let (vid, pid) = (info.vendor_id(), info.product_id());
        if vid != VID_QINHENG || !matches!(pid, PID_XTW5 | PID_CH341A) {
            continue;
        }
        out.push(UsbDeviceDiagnostic {
            bus: info.bus_id().to_string(),
            address: info.device_address(),
            vendor_id: vid,
            product_id: pid,
            product: info.product_string().map(str::to_string),
            manufacturer: info.manufacturer_string().map(str::to_string),
            serial: info.serial_number().map(str::to_string),
            speed: info.speed().map(|s| format!("{s:?}")),
            kind: device_kind(vid, pid),
            device_node: None,
            node: None,
            interfaces: Vec::new(),
        });
    }
    Ok(out)
}

/// Human-readable permission / binding hints for a device entry.
pub fn device_hints(device: &UsbDeviceDiagnostic) -> Vec<String> {
    let mut hints = Vec::new();
    if let Some(node) = &device.node
        && !node.can_open_rw
    {
        hints.push(format!(
            "Current user cannot open {} read/write ({}:{} mode {:04o}): {}. \
             Install the matching udev rules from packaging/linux/udev/ (desktop uaccess) or \
             packaging/linux/udev/headless/ (group omniprog), then replug the device.",
            node.path.display(),
            node.uid,
            node.gid,
            node.mode,
            node.open_error.as_deref().unwrap_or("permission denied")
        ));
    } else if device.device_node.is_some() && device.node.is_none() {
        hints.push("Device node does not exist yet; the device may be unplugged.".into());
    }
    if let Some(iface0) = device.interfaces.iter().find(|i| i.number == 0)
        && let Some(driver) = &iface0.driver
    {
        hints.push(format!(
            "Interface 0 is bound to kernel driver '{driver}'. OmniProg expects direct \
             userspace access (no kernel driver) on XTW-5 and CH341A."
        ));
    }
    if device.kind == "XTW-5/XTW-5F"
        && let Some(iface0) = device.interfaces.iter().find(|i| i.number == 0)
    {
        let has_out = iface0.endpoints.iter().any(|e| e == "ep_02");
        let has_in = iface0.endpoints.iter().any(|e| e == "ep_81");
        if !has_out || !has_in {
            hints.push(format!(
                "Interface 0 endpoints are {:?}; expected bulk OUT ep_02 and IN ep_81.",
                iface0.endpoints
            ));
        }
    }
    hints
}
