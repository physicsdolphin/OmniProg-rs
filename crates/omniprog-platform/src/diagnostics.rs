// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed USB permission and binding diagnostics.
//!
//! This module wraps the read-only inspection helpers in
//! `omniprog_transport::diag` and turns them into stable machine IDs with
//! typed parameters. It never emits user-facing sentences: localization and
//! formatting belong to the frontend, which looks up [`DiagnosticId::as_str`]
//! and [`DiagnosticParamKey::as_str`] in its message catalog.
//!
//! The checks mirror `device_hints()` and `classify_open_problem()` so no
//! prose has to be parsed back into structure. Raw OS error text, when
//! available, is kept separately in [`Diagnostic::detail`] for a technical
//! details view.

use std::collections::BTreeMap;

use omniprog_transport::diag::{
    PID_XTW5, UsbDeviceDiagnostic, UsbOpenProblem, classify_open_problem, inspect_usb_devices,
};

/// Bulk endpoints expected on XTW-5/XTW-5F interface 0, in stable order.
pub const EXPECTED_XTW5_ENDPOINTS: [&str; 2] = ["ep_02", "ep_81"];

/// Stable, localizable diagnostic identifiers.
///
/// The string form of each variant is part of the message-catalog contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticId {
    /// No supported USB programmer is enumerated.
    UsbMissing,
    /// A device is enumerated but its device node could not be opened read/write.
    UsbPermissionDenied,
    /// The device or interface is claimed by another application or driver handle.
    UsbBusy,
    /// Interface 0 is bound to a kernel driver that prevents direct userspace access.
    UsbKernelDriverBound,
    /// XTW-5 interface 0 does not expose the expected bulk OUT/IN endpoints.
    UsbEndpointMismatch,
    /// No blocking USB issue was detected by read-only inspection.
    UsbReady,
    /// The device is enumerated but its `/dev` node does not exist.
    UsbNodeMissing,
    /// The OS or driver does not support the requested interface access mode.
    UsbUnsupportedInterface,
    /// Opening or claiming the USB device failed for an uncategorized reason.
    UsbOpenFailed,
    /// Read-only USB enumeration itself failed.
    UsbInspectionFailed,
}

impl DiagnosticId {
    /// Stable machine key for catalogs and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UsbMissing => "usb_missing",
            Self::UsbPermissionDenied => "usb_permission_denied",
            Self::UsbBusy => "usb_busy",
            Self::UsbKernelDriverBound => "usb_kernel_driver_bound",
            Self::UsbEndpointMismatch => "usb_endpoint_mismatch",
            Self::UsbReady => "usb_ready",
            Self::UsbNodeMissing => "usb_node_missing",
            Self::UsbUnsupportedInterface => "usb_unsupported_interface",
            Self::UsbOpenFailed => "usb_open_failed",
            Self::UsbInspectionFailed => "usb_inspection_failed",
        }
    }

    pub const fn severity(self) -> DiagnosticSeverity {
        match self {
            Self::UsbReady => DiagnosticSeverity::Ready,
            Self::UsbMissing
            | Self::UsbPermissionDenied
            | Self::UsbBusy
            | Self::UsbKernelDriverBound
            | Self::UsbEndpointMismatch
            | Self::UsbNodeMissing
            | Self::UsbUnsupportedInterface
            | Self::UsbOpenFailed
            | Self::UsbInspectionFailed => DiagnosticSeverity::Blocking,
        }
    }

    /// Maps the transport's open-error classification to a stable diagnostic ID.
    pub const fn from_open_problem(problem: UsbOpenProblem) -> Self {
        match problem {
            UsbOpenProblem::NoDevice | UsbOpenProblem::Disconnected => Self::UsbMissing,
            UsbOpenProblem::PermissionDenied => Self::UsbPermissionDenied,
            UsbOpenProblem::Busy => Self::UsbBusy,
            UsbOpenProblem::UnsupportedInterface => Self::UsbUnsupportedInterface,
            UsbOpenProblem::Other => Self::UsbOpenFailed,
        }
    }
}

impl std::fmt::Display for DiagnosticId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Severity that the frontend uses to pick a visual state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    /// The device is not blocked by any statically detected issue.
    Ready,
    /// The device cannot be used until the reported issue is resolved.
    Blocking,
}

/// Stable parameter keys passed to message formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticParamKey {
    DeviceName,
    Kind,
    VendorId,
    ProductId,
    Serial,
    Bus,
    Address,
    DeviceNode,
    NodeUid,
    NodeGid,
    NodeMode,
    Interface,
    Driver,
    ExpectedEndpoints,
    FoundEndpoints,
    OpenProblem,
}

impl DiagnosticParamKey {
    /// Stable machine key for catalogs and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DeviceName => "device_name",
            Self::Kind => "kind",
            Self::VendorId => "vendor_id",
            Self::ProductId => "product_id",
            Self::Serial => "serial",
            Self::Bus => "bus",
            Self::Address => "address",
            Self::DeviceNode => "device_node",
            Self::NodeUid => "node_uid",
            Self::NodeGid => "node_gid",
            Self::NodeMode => "node_mode",
            Self::Interface => "interface",
            Self::Driver => "driver",
            Self::ExpectedEndpoints => "expected_endpoints",
            Self::FoundEndpoints => "found_endpoints",
            Self::OpenProblem => "open_problem",
        }
    }
}

/// Machine-readable formatting parameters; values contain data, not sentences.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiagnosticParams {
    values: BTreeMap<DiagnosticParamKey, String>,
}

impl DiagnosticParams {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, key: DiagnosticParamKey, value: impl Into<String>) {
        self.values.insert(key, value.into());
    }

    #[must_use]
    pub fn with(mut self, key: DiagnosticParamKey, value: impl Into<String>) -> Self {
        self.insert(key, value);
        self
    }

    pub fn get(&self, key: DiagnosticParamKey) -> Option<&str> {
        self.values.get(&key).map(String::as_str)
    }

    pub fn iter(&self) -> impl Iterator<Item = (DiagnosticParamKey, &str)> + '_ {
        self.values
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    fn merge(&mut self, extra: &DiagnosticParams) {
        for (key, value) in extra.iter() {
            self.values.insert(key, value.to_owned());
        }
    }
}

/// One typed diagnostic: stable ID, machine parameters and optional raw detail.
///
/// `detail` is unformatted OS/driver text for a collapsible technical details
/// view; it is never a localized user-facing sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub id: DiagnosticId,
    pub params: DiagnosticParams,
    pub detail: Option<String>,
}

impl Diagnostic {
    pub fn new(id: DiagnosticId) -> Self {
        Self {
            id,
            params: DiagnosticParams::new(),
            detail: None,
        }
    }

    #[must_use]
    pub fn with_params(mut self, params: DiagnosticParams) -> Self {
        self.params = params;
        self
    }

    #[must_use]
    pub fn with_param(mut self, key: DiagnosticParamKey, value: impl Into<String>) -> Self {
        self.params.insert(key, value);
        self
    }

    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn param(&self, key: DiagnosticParamKey) -> Option<&str> {
        self.params.get(key)
    }

    pub const fn severity(&self) -> DiagnosticSeverity {
        self.id.severity()
    }
}

/// Stable tag for a transport open-error classification.
pub const fn open_problem_tag(problem: UsbOpenProblem) -> &'static str {
    match problem {
        UsbOpenProblem::NoDevice => "no_device",
        UsbOpenProblem::PermissionDenied => "permission_denied",
        UsbOpenProblem::Busy => "busy",
        UsbOpenProblem::Disconnected => "disconnected",
        UsbOpenProblem::UnsupportedInterface => "unsupported_interface",
        UsbOpenProblem::Other => "other",
    }
}

fn base_params(device: &UsbDeviceDiagnostic) -> DiagnosticParams {
    let mut params = DiagnosticParams::new()
        .with(DiagnosticParamKey::DeviceName, device.display_name())
        .with(DiagnosticParamKey::Kind, device.kind)
        .with(
            DiagnosticParamKey::VendorId,
            format!("0x{:04x}", device.vendor_id),
        )
        .with(
            DiagnosticParamKey::ProductId,
            format!("0x{:04x}", device.product_id),
        )
        .with(DiagnosticParamKey::Bus, device.bus.clone())
        .with(DiagnosticParamKey::Address, device.address.to_string());
    if let Some(serial) = &device.serial {
        params.insert(DiagnosticParamKey::Serial, serial.clone());
    }
    if let Some(node) = &device.node {
        params.insert(
            DiagnosticParamKey::DeviceNode,
            node.path.display().to_string(),
        );
    } else if let Some(node) = &device.device_node {
        params.insert(DiagnosticParamKey::DeviceNode, node.display().to_string());
    }
    params
}

fn push_diagnostic(
    out: &mut Vec<Diagnostic>,
    base: &DiagnosticParams,
    id: DiagnosticId,
    extra: DiagnosticParams,
    detail: Option<String>,
) {
    let mut params = base.clone();
    params.merge(&extra);
    let mut diagnostic = Diagnostic::new(id).with_params(params);
    if let Some(detail) = detail {
        diagnostic = diagnostic.with_detail(detail);
    }
    out.push(diagnostic);
}

/// Diagnoses one inspected device.
///
/// Returns every blocking issue found (for example permission denied and a
/// bound kernel driver can both apply), or a single [`DiagnosticId::UsbReady`]
/// when nothing blocks. Endpoint checks are only performed when interface
/// information is available, which is Linux-only in the transport inspection.
pub fn diagnose_device(device: &UsbDeviceDiagnostic) -> Vec<Diagnostic> {
    let base = base_params(device);
    let mut diagnostics = Vec::new();

    match &device.node {
        Some(node) if !node.can_open_rw => {
            let extra = DiagnosticParams::new()
                .with(
                    DiagnosticParamKey::DeviceNode,
                    node.path.display().to_string(),
                )
                .with(DiagnosticParamKey::NodeUid, node.uid.to_string())
                .with(DiagnosticParamKey::NodeGid, node.gid.to_string())
                .with(DiagnosticParamKey::NodeMode, format!("{:04o}", node.mode));
            push_diagnostic(
                &mut diagnostics,
                &base,
                DiagnosticId::UsbPermissionDenied,
                extra,
                node.open_error.clone(),
            );
        }
        None if device.device_node.is_some() => {
            let mut extra = DiagnosticParams::new();
            if let Some(path) = &device.device_node {
                extra.insert(DiagnosticParamKey::DeviceNode, path.display().to_string());
            }
            push_diagnostic(
                &mut diagnostics,
                &base,
                DiagnosticId::UsbNodeMissing,
                extra,
                None,
            );
        }
        _ => {}
    }

    let iface0 = device.interfaces.iter().find(|iface| iface.number == 0);

    if let Some(iface) = iface0
        && let Some(driver) = &iface.driver
    {
        let extra = DiagnosticParams::new()
            .with(DiagnosticParamKey::Interface, iface.number.to_string())
            .with(DiagnosticParamKey::Driver, driver.clone());
        push_diagnostic(
            &mut diagnostics,
            &base,
            DiagnosticId::UsbKernelDriverBound,
            extra,
            None,
        );
    }

    let is_xtw5 =
        device.vendor_id == omniprog_transport::diag::VID_QINHENG && device.product_id == PID_XTW5;
    if is_xtw5 && !device.interfaces.is_empty() {
        let endpoints: &[String] = iface0
            .map(|iface| iface.endpoints.as_slice())
            .unwrap_or(&[]);
        let has_out = endpoints.iter().any(|endpoint| endpoint == "ep_02");
        let has_in = endpoints.iter().any(|endpoint| endpoint == "ep_81");
        if !has_out || !has_in {
            let extra = DiagnosticParams::new()
                .with(DiagnosticParamKey::Interface, "0")
                .with(
                    DiagnosticParamKey::ExpectedEndpoints,
                    EXPECTED_XTW5_ENDPOINTS.join(","),
                )
                .with(DiagnosticParamKey::FoundEndpoints, endpoints.join(","));
            push_diagnostic(
                &mut diagnostics,
                &base,
                DiagnosticId::UsbEndpointMismatch,
                extra,
                None,
            );
        }
    }

    if diagnostics.is_empty() {
        diagnostics.push(Diagnostic::new(DiagnosticId::UsbReady).with_params(base));
    }
    diagnostics
}

/// Diagnoses a list of inspected devices, or reports `usb_missing` when empty.
pub fn diagnose_devices(devices: &[UsbDeviceDiagnostic]) -> Vec<Diagnostic> {
    if devices.is_empty() {
        return vec![Diagnostic::new(DiagnosticId::UsbMissing)];
    }
    devices.iter().flat_map(diagnose_device).collect()
}

/// Runs read-only USB inspection and returns typed diagnostics.
///
/// Enumeration failure becomes `usb_inspection_failed` with the raw error in
/// `detail`; an empty enumeration becomes `usb_missing`.
pub fn diagnose_usb() -> Vec<Diagnostic> {
    match inspect_usb_devices() {
        Ok(devices) => diagnose_devices(&devices),
        Err(error) => {
            vec![Diagnostic::new(DiagnosticId::UsbInspectionFailed).with_detail(error.to_string())]
        }
    }
}

/// Builds a diagnostic from a typed open-error classification and optional raw
/// OS error text.
pub fn diagnose_open_problem(problem: UsbOpenProblem, detail: Option<String>) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(DiagnosticId::from_open_problem(problem))
        .with_param(DiagnosticParamKey::OpenProblem, open_problem_tag(problem));
    if let Some(detail) = detail {
        diagnostic = diagnostic.with_detail(detail);
    }
    diagnostic
}

/// Classifies a `nusb::Error` from opening or claiming a device.
///
/// The raw error string is preserved in `detail`; the ID and `open_problem`
/// parameter come from the error kind classified at the point of failure.
pub fn diagnose_open_error(error: &nusb::Error) -> Diagnostic {
    diagnose_open_problem(classify_open_problem(error), Some(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniprog_transport::diag::{NodeAccess, UsbInterfaceDiagnostic, device_hints};
    use std::path::PathBuf;

    const VID: u16 = 0x1A86;
    const PID: u16 = 0x1001;

    fn node(can_open_rw: bool, open_error: Option<&str>) -> NodeAccess {
        NodeAccess {
            path: PathBuf::from("/dev/bus/usb/001/008"),
            mode: 0o660,
            uid: 0,
            gid: 0,
            can_open_rw,
            open_error: open_error.map(str::to_owned),
        }
    }

    fn iface(number: u8, driver: Option<&str>, endpoints: &[&str]) -> UsbInterfaceDiagnostic {
        UsbInterfaceDiagnostic {
            number,
            class: 0xFF,
            subclass: 0,
            protocol: 0,
            driver: driver.map(str::to_owned),
            endpoints: endpoints.iter().map(|e| (*e).to_owned()).collect(),
        }
    }

    fn xtw5(
        interfaces: Vec<UsbInterfaceDiagnostic>,
        node_access: Option<NodeAccess>,
    ) -> UsbDeviceDiagnostic {
        UsbDeviceDiagnostic {
            bus: "1".into(),
            address: 8,
            vendor_id: VID,
            product_id: PID,
            product: Some("XTW-5".into()),
            manufacturer: Some("QinHeng".into()),
            serial: Some("SN123".into()),
            speed: Some("High".into()),
            kind: "XTW-5/XTW-5F",
            device_node: Some(PathBuf::from("/dev/bus/usb/001/008")),
            node: node_access,
            interfaces,
        }
    }

    fn ids(diagnostics: &[Diagnostic]) -> Vec<&'static str> {
        diagnostics.iter().map(|d| d.id.as_str()).collect()
    }

    #[test]
    fn ready_xtw5_maps_to_usb_ready_with_identity_params() {
        let device = xtw5(
            vec![iface(0, None, &["ep_81", "ep_02"])],
            Some(node(true, None)),
        );
        assert!(device_hints(&device).is_empty());

        let diagnostics = diagnose_device(&device);
        assert_eq!(ids(&diagnostics), vec!["usb_ready"]);
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.id, DiagnosticId::UsbReady);
        assert_eq!(diagnostic.severity(), DiagnosticSeverity::Ready);
        assert_eq!(
            diagnostic.param(DiagnosticParamKey::DeviceName),
            Some("XTW-5")
        );
        assert_eq!(
            diagnostic.param(DiagnosticParamKey::Kind),
            Some("XTW-5/XTW-5F")
        );
        assert_eq!(
            diagnostic.param(DiagnosticParamKey::VendorId),
            Some("0x1a86")
        );
        assert_eq!(
            diagnostic.param(DiagnosticParamKey::ProductId),
            Some("0x1001")
        );
        assert_eq!(diagnostic.param(DiagnosticParamKey::Serial), Some("SN123"));
        assert_eq!(diagnostic.param(DiagnosticParamKey::Bus), Some("1"));
        assert_eq!(diagnostic.param(DiagnosticParamKey::Address), Some("8"));
        assert_eq!(
            diagnostic.param(DiagnosticParamKey::DeviceNode),
            Some("/dev/bus/usb/001/008")
        );
        assert_eq!(diagnostic.detail, None);
    }

    #[test]
    fn permission_denied_maps_to_typed_id_and_node_params() {
        let device = xtw5(
            vec![iface(0, None, &["ep_02", "ep_81"])],
            Some(node(false, Some("Permission denied (os error 13)"))),
        );
        assert_eq!(device_hints(&device).len(), 1);

        let diagnostics = diagnose_device(&device);
        assert_eq!(ids(&diagnostics), vec!["usb_permission_denied"]);
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.id, DiagnosticId::UsbPermissionDenied);
        assert_eq!(diagnostic.severity(), DiagnosticSeverity::Blocking);
        assert_eq!(
            diagnostic.param(DiagnosticParamKey::DeviceNode),
            Some("/dev/bus/usb/001/008")
        );
        assert_eq!(diagnostic.param(DiagnosticParamKey::NodeUid), Some("0"));
        assert_eq!(diagnostic.param(DiagnosticParamKey::NodeGid), Some("0"));
        assert_eq!(diagnostic.param(DiagnosticParamKey::NodeMode), Some("0660"));
        assert_eq!(
            diagnostic.detail.as_deref(),
            Some("Permission denied (os error 13)")
        );
    }

    #[test]
    fn kernel_driver_bound_and_endpoint_mismatch_are_separate_typed_ids() {
        let driver_bound = xtw5(
            vec![iface(0, Some("usbhid"), &["ep_02", "ep_81"])],
            Some(node(true, None)),
        );
        let diagnostics = diagnose_device(&driver_bound);
        assert_eq!(ids(&diagnostics), vec!["usb_kernel_driver_bound"]);
        assert_eq!(
            diagnostics[0].param(DiagnosticParamKey::Driver),
            Some("usbhid")
        );
        assert_eq!(
            diagnostics[0].param(DiagnosticParamKey::Interface),
            Some("0")
        );
        assert!(!ids(&diagnostics).contains(&"usb_ready"));

        let bad_endpoints = xtw5(vec![iface(0, None, &["ep_01"])], Some(node(true, None)));
        assert!(!device_hints(&bad_endpoints).is_empty());
        let diagnostics = diagnose_device(&bad_endpoints);
        assert_eq!(ids(&diagnostics), vec!["usb_endpoint_mismatch"]);
        assert_eq!(
            diagnostics[0].param(DiagnosticParamKey::ExpectedEndpoints),
            Some("ep_02,ep_81")
        );
        assert_eq!(
            diagnostics[0].param(DiagnosticParamKey::FoundEndpoints),
            Some("ep_01")
        );
        assert_eq!(
            diagnostics[0].param(DiagnosticParamKey::Interface),
            Some("0")
        );
    }

    #[test]
    fn missing_interface_zero_is_endpoint_mismatch_when_interfaces_are_known() {
        let device = xtw5(
            vec![iface(1, None, &["ep_82", "ep_02"])],
            Some(node(true, None)),
        );
        let diagnostics = diagnose_device(&device);
        assert_eq!(ids(&diagnostics), vec!["usb_endpoint_mismatch"]);
        assert_eq!(
            diagnostics[0].param(DiagnosticParamKey::FoundEndpoints),
            Some("")
        );
    }

    #[test]
    fn multiple_issues_are_all_reported_and_ready_is_suppressed() {
        let device = xtw5(
            vec![iface(0, Some("ch341"), &["ep_01"])],
            Some(node(false, Some("Permission denied"))),
        );
        let diagnostics = diagnose_device(&device);
        assert_eq!(
            ids(&diagnostics),
            vec![
                "usb_permission_denied",
                "usb_kernel_driver_bound",
                "usb_endpoint_mismatch"
            ]
        );
        assert!(
            diagnostics
                .iter()
                .all(|d| d.severity() == DiagnosticSeverity::Blocking)
        );
    }

    #[test]
    fn node_missing_and_non_linux_interface_unknown_cases() {
        let mut missing_node = xtw5(Vec::new(), None);
        assert_eq!(
            ids(&diagnose_device(&missing_node)),
            vec!["usb_node_missing"]
        );
        assert_eq!(
            diagnose_device(&missing_node)[0].param(DiagnosticParamKey::DeviceNode),
            Some("/dev/bus/usb/001/008")
        );

        // Non-Linux inspection exposes no interface descriptors, so absence of
        // endpoints must not be reported as a mismatch.
        missing_node.device_node = None;
        let diagnostics = diagnose_device(&missing_node);
        assert_eq!(ids(&diagnostics), vec!["usb_ready"]);
    }

    #[test]
    fn empty_device_list_is_usb_missing() {
        let diagnostics = diagnose_devices(&[]);
        assert_eq!(ids(&diagnostics), vec!["usb_missing"]);
        assert_eq!(diagnostics[0].severity(), DiagnosticSeverity::Blocking);
    }

    #[test]
    fn open_problems_map_to_stable_ids_and_tags() {
        let cases = [
            (UsbOpenProblem::NoDevice, "usb_missing", "no_device"),
            (
                UsbOpenProblem::PermissionDenied,
                "usb_permission_denied",
                "permission_denied",
            ),
            (UsbOpenProblem::Busy, "usb_busy", "busy"),
            (UsbOpenProblem::Disconnected, "usb_missing", "disconnected"),
            (
                UsbOpenProblem::UnsupportedInterface,
                "usb_unsupported_interface",
                "unsupported_interface",
            ),
            (UsbOpenProblem::Other, "usb_open_failed", "other"),
        ];
        for (problem, expected_id, expected_tag) in cases {
            assert_eq!(
                DiagnosticId::from_open_problem(problem).as_str(),
                expected_id
            );
            assert_eq!(open_problem_tag(problem), expected_tag);
            let diagnostic = diagnose_open_problem(problem, Some("raw os error".into()));
            assert_eq!(diagnostic.id.as_str(), expected_id);
            assert_eq!(
                diagnostic.param(DiagnosticParamKey::OpenProblem),
                Some(expected_tag)
            );
            assert_eq!(diagnostic.detail.as_deref(), Some("raw os error"));
            assert_eq!(diagnostic.severity(), DiagnosticSeverity::Blocking);
        }
    }

    #[test]
    fn stable_machine_keys_are_snake_case_without_prose() {
        let all_ids = [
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
        for id in all_ids {
            let key = id.as_str();
            assert!(!key.is_empty());
            assert!(key.starts_with("usb_"));
            assert!(
                key.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "unstable key {key}"
            );
        }

        let all_param_keys = [
            DiagnosticParamKey::DeviceName,
            DiagnosticParamKey::Kind,
            DiagnosticParamKey::VendorId,
            DiagnosticParamKey::ProductId,
            DiagnosticParamKey::Serial,
            DiagnosticParamKey::Bus,
            DiagnosticParamKey::Address,
            DiagnosticParamKey::DeviceNode,
            DiagnosticParamKey::NodeUid,
            DiagnosticParamKey::NodeGid,
            DiagnosticParamKey::NodeMode,
            DiagnosticParamKey::Interface,
            DiagnosticParamKey::Driver,
            DiagnosticParamKey::ExpectedEndpoints,
            DiagnosticParamKey::FoundEndpoints,
            DiagnosticParamKey::OpenProblem,
        ];
        for key in all_param_keys {
            let name = key.as_str();
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "unstable param key {name}"
            );
        }
    }

    #[test]
    fn params_are_iterable_and_merge_extra_fields() {
        let device = xtw5(
            vec![iface(0, Some("usbhid"), &["ep_02", "ep_81"])],
            Some(node(true, None)),
        );
        let diagnostic = diagnose_device(&device).remove(0);
        let collected: Vec<_> = diagnostic.params.iter().collect();
        assert!(
            collected
                .iter()
                .any(|(k, v)| { *k == DiagnosticParamKey::Driver && *v == "usbhid" })
        );
        assert_eq!(diagnostic.params.len(), collected.len());
        assert!(!diagnostic.params.is_empty());
        assert_eq!(
            DiagnosticParams::new()
                .with(DiagnosticParamKey::Bus, "1")
                .get(DiagnosticParamKey::Bus),
            Some("1")
        );
    }

    #[test]
    fn diagnose_usb_returns_without_panicking_even_with_host_state() {
        let diagnostics = diagnose_usb();
        assert!(!diagnostics.is_empty());
        for diagnostic in diagnostics {
            assert!(!diagnostic.id.as_str().is_empty());
            if let Some(detail) = &diagnostic.detail {
                // Raw detail is OS text, not a catalog key.
                assert!(!detail.is_empty());
            }
        }
    }
}
