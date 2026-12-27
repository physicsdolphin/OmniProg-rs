// SPDX-License-Identifier: GPL-3.0-or-later
//! Device policy and identity derived from the opened programmer.
//!
//! All XTW-5 / XTW-5F models and firmware versions are treated as supported;
//! the engine does not gate mutations on a firmware allowlist. `MutationPolicy`
//! remains a typed policy surface for UI/event plumbing.

use crate::message::{MessageId, Params};
use omniprog_core::bus::{ProgrammerCapabilities, ProgrammerInfo};
use omniprog_transport::DriverBackend;

/// Why the engine refuses operations that modify the chip or programmer state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOnlyReason {
    /// Stable message id describing the policy reason.
    pub message_id: MessageId,
    pub model: Option<String>,
    pub firmware: Option<String>,
    /// Raw technical description from the transport policy.
    pub detail: Option<String>,
}

impl ReadOnlyReason {
    pub fn unvalidated_xtw5f(
        model: Option<String>,
        firmware: Option<String>,
        detail: Option<String>,
    ) -> Self {
        Self {
            message_id: MessageId::ReadOnlyUnvalidatedFirmware,
            model,
            firmware,
            detail,
        }
    }

    pub fn params(&self) -> Params {
        let mut params = Params::new().with_message_id("reason", self.message_id);
        if let Some(model) = &self.model {
            params = params.with_text("model", model.clone());
        }
        if let Some(firmware) = &self.firmware {
            params = params.with_text("firmware", firmware.clone());
        }
        params
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationPolicy {
    Allowed,
    ReadOnly(ReadOnlyReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevicePolicy {
    pub mutation: MutationPolicy,
}

impl DevicePolicy {
    pub fn allowed() -> Self {
        Self {
            mutation: MutationPolicy::Allowed,
        }
    }

    pub fn read_only(reason: ReadOnlyReason) -> Self {
        Self {
            mutation: MutationPolicy::ReadOnly(reason),
        }
    }

    pub fn mutation_allowed(&self) -> bool {
        matches!(self.mutation, MutationPolicy::Allowed)
    }

    pub fn read_only_reason(&self) -> Option<&ReadOnlyReason> {
        match &self.mutation {
            MutationPolicy::Allowed => None,
            MutationPolicy::ReadOnly(reason) => Some(reason),
        }
    }

    /// All supported programmers (including every XTW-5/XTW-5F model and
    /// firmware) allow mutation; the UI does not impose a read-only firmware
    /// allowlist.
    pub fn from_programmer_info(_info: &ProgrammerInfo) -> Self {
        Self::allowed()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Xtw5DetailIdentity {
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub serial: Option<String>,
}

/// Parse the factual fields embedded in an XTW-5 `ProgrammerInfo::detail`.
///
/// The transport formats: `<product> via WinUSB · 固件 <fw> · 型号 <model> ·
/// 序列号 <serial>`. Parsing stops each field at the next ` · ` separator.
pub fn parse_xtw5_detail(info: &ProgrammerInfo) -> Xtw5DetailIdentity {
    Xtw5DetailIdentity {
        model: extract_field(&info.detail, "型号 "),
        firmware: extract_field(&info.detail, "固件 "),
        serial: extract_field(&info.detail, "序列号 "),
    }
}

fn extract_field(detail: &str, marker: &str) -> Option<String> {
    let rest = detail.split_once(marker)?.1;
    let value = rest.split(" · ").next()?.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Identity of the currently opened programmer instance.
///
/// `session_id` is assigned by the engine on every connect and never reused,
/// so a token prepared on one opened instance can never execute on another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub session_id: u64,
    pub simulator: bool,
    pub programmer_id: String,
    pub backend: Option<DriverBackend>,
    pub profile_id: String,
    pub name: String,
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub serial: Option<String>,
    pub detail: String,
}

impl DeviceIdentity {
    pub fn new(
        session_id: u64,
        simulator: bool,
        info: &ProgrammerInfo,
        backend: Option<DriverBackend>,
        profile_id: &str,
    ) -> Self {
        let xtw = (info.id == "xtw5").then(|| parse_xtw5_detail(info));
        let (model, firmware, serial) = match xtw {
            Some(identity) => (
                Some(identity.model.unwrap_or_else(|| info.name.clone())),
                identity.firmware,
                identity.serial,
            ),
            None => (None, None, None),
        };
        Self {
            session_id,
            simulator,
            programmer_id: info.id.clone(),
            backend,
            profile_id: profile_id.to_string(),
            name: info.name.clone(),
            model,
            firmware,
            serial,
            detail: info.detail.clone(),
        }
    }

    /// Fields that must match for a token to remain valid, excluding the
    /// session id which is compared separately with a dedicated message id.
    pub fn same_device_as(&self, other: &Self) -> bool {
        self.simulator == other.simulator
            && self.programmer_id == other.programmer_id
            && self.backend == other.backend
            && self.profile_id == other.profile_id
            && self.name == other.name
            && self.model == other.model
            && self.firmware == other.firmware
            && self.serial == other.serial
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityFlags {
    pub spi: bool,
    pub i2c: bool,
    pub microwire: bool,
    pub spi_speed: bool,
    pub spi_channel_selection: bool,
    pub write_boost: bool,
    pub read_boost: bool,
    pub vcc_override: bool,
    pub spi_training: bool,
    pub fast_verify: bool,
    pub fast_blank_check: bool,
    pub memory_ops: bool,
}

impl CapabilityFlags {
    pub fn from_capabilities(capabilities: ProgrammerCapabilities) -> Self {
        Self {
            spi: capabilities.spi,
            i2c: capabilities.i2c,
            microwire: capabilities.microwire,
            spi_speed: false,
            spi_channel_selection: false,
            write_boost: false,
            read_boost: false,
            vcc_override: false,
            spi_training: false,
            fast_verify: false,
            fast_blank_check: false,
            memory_ops: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str, name: &str, detail: &str) -> ProgrammerInfo {
        ProgrammerInfo {
            id: id.into(),
            name: name.into(),
            detail: detail.into(),
            capabilities: ProgrammerCapabilities::XTW5,
        }
    }

    #[test]
    fn xtw5f_detail_identity_is_parsed_and_policy_allows_mutation() {
        let info = info(
            "xtw5",
            "XTW-5",
            "XTW-5 via WinUSB · 固件 XTW5F-1.1.3.8N · 型号 XTW-5F · 序列号 1234",
        );
        let identity = parse_xtw5_detail(&info);
        assert_eq!(identity.firmware.as_deref(), Some("XTW5F-1.1.3.8N"));
        assert_eq!(identity.model.as_deref(), Some("XTW-5F"));
        assert_eq!(identity.serial.as_deref(), Some("1234"));
        let policy = DevicePolicy::from_programmer_info(&info);
        assert!(policy.mutation_allowed());
        assert!(policy.read_only_reason().is_none());
    }

    #[test]
    fn xtw5f_marker_and_missing_firmware_still_allow_mutation() {
        let marker = info("xtw5", "XTW-5", "XTW-5 via WinUSB · 固件 XTW5F-9.9.9.8P");
        assert!(DevicePolicy::from_programmer_info(&marker).mutation_allowed());
        let missing = info("xtw5", "XTW-5", "XTW-5 via WinUSB");
        assert!(DevicePolicy::from_programmer_info(&missing).mutation_allowed());
    }

    #[test]
    fn legacy_xtw5_and_mock_allow_mutation() {
        let legacy = info(
            "xtw5",
            "XTW-5",
            "XTW-5 via WinUSB · 固件 V1.1.3.8N · 型号 XTW-5",
        );
        assert!(DevicePolicy::from_programmer_info(&legacy).mutation_allowed());
        let mock = info("mock", "Mock MOCK25Q", "in-memory simulator");
        assert!(DevicePolicy::from_programmer_info(&mock).mutation_allowed());
    }

    #[test]
    fn device_identity_compares_firmware_and_model() {
        let a = info(
            "xtw5",
            "XTW-5",
            "XTW-5 via WinUSB · 固件 XTW5F-1.0 · 型号 XTW-5F",
        );
        let b = info(
            "xtw5",
            "XTW-5",
            "XTW-5 via WinUSB · 固件 XTW5F-1.1 · 型号 XTW-5F",
        );
        let id_a = DeviceIdentity::new(1, false, &a, Some(DriverBackend::Xtw5), "xtw5");
        let id_b = DeviceIdentity::new(1, false, &b, Some(DriverBackend::Xtw5), "xtw5");
        assert!(!id_a.same_device_as(&id_b));
        assert_eq!(id_a.firmware.as_deref(), Some("XTW5F-1.0"));
    }
}
