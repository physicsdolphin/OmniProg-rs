// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-use prepared-operation tokens.
//!
//! A token is issued by `prepare` after the engine has re-detected the chip
//! and validated policy, channel, range and buffer revision. The token binds
//! every precondition that must still hold at `execute` time. Any change makes
//! the binding comparison fail; consuming a token removes it before running,
//! so a second `execute` can never run the mutation twice.

use crate::message::MessageId;
use crate::policy::{DeviceIdentity, DevicePolicy};
use crate::types::{
    ChannelBinding, ChipFingerprint, DetectedIdentity, MutationKind, OperationSettings,
};
use omniprog_core::model::ChipGeometry;
use omniprog_core::range::ByteRange;

/// Opaque single-use capability returned by `prepare` and consumed by
/// `execute`. Only the engine can mint tokens; front ends can store and return
/// them but cannot forge a matching internal record by guessing an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OperationToken {
    id: u64,
}

impl OperationToken {
    pub(crate) const fn new(id: u64) -> Self {
        Self { id }
    }

    pub const fn id(self) -> u64 {
        self.id
    }
}

/// Extra precondition snapshot for copy-to-second-chip tokens, binding both
/// the source and destination channel chips and their freshly detected IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyBinding {
    pub source_chip: ChipFingerprint,
    pub source_detected: DetectedIdentity,
    pub source_geometry: ChipGeometry,
    pub source_channel: u8,
    pub destination_channel: u8,
}

/// Full precondition snapshot associated with a prepared operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenBinding {
    pub session_id: u64,
    pub device: DeviceIdentity,
    pub policy: DevicePolicy,
    pub channel: ChannelBinding,
    /// Destination chip for copy-to-second-chip; the target chip otherwise.
    pub chip: ChipFingerprint,
    pub detected: DetectedIdentity,
    pub geometry: ChipGeometry,
    pub settings: OperationSettings,
    pub range: Option<ByteRange>,
    pub buffer_revision: Option<u64>,
    pub mutation: MutationKind,
    pub copy: Option<CopyBinding>,
}

/// First precondition that no longer matches the prepared binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingMismatch {
    Session,
    Device,
    Policy,
    Channel,
    Chip,
    Geometry,
    Detection,
    Settings,
    Buffer,
    Range,
}

impl BindingMismatch {
    pub const fn message_id(self) -> MessageId {
        match self {
            Self::Session => MessageId::MutationBlockedSessionChanged,
            Self::Device => MessageId::MutationBlockedDeviceChanged,
            Self::Policy => MessageId::MutationBlockedReadOnly,
            Self::Channel => MessageId::MutationBlockedChannelChanged,
            Self::Chip => MessageId::MutationBlockedChipChanged,
            Self::Geometry => MessageId::MutationBlockedGeometryChanged,
            Self::Detection => MessageId::MutationBlockedChipChanged,
            Self::Settings => MessageId::MutationBlockedSettingsChanged,
            Self::Buffer => MessageId::MutationBlockedBufferChanged,
            Self::Range => MessageId::MutationBlockedRangeInvalid,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session_changed",
            Self::Device => "device_changed",
            Self::Policy => "policy_changed",
            Self::Channel => "channel_changed",
            Self::Chip => "chip_changed",
            Self::Geometry => "geometry_changed",
            Self::Detection => "detection_changed",
            Self::Settings => "settings_changed",
            Self::Buffer => "buffer_changed",
            Self::Range => "range_invalid",
        }
    }
}

fn chip_identity_eq(a: &ChipFingerprint, b: &ChipFingerprint) -> bool {
    a.id == b.id
        && a.manufacturer == b.manufacturer
        && a.name == b.name
        && a.family == b.family
        && a.jedec_id == b.jedec_id
        && a.size_bytes == b.size_bytes
        && a.voltage == b.voltage
}

/// Compare the stored binding against the freshly observed current state and
/// the freshly re-detected chip identity.
pub fn validate_binding(
    stored: &TokenBinding,
    current: &TokenBinding,
    redetected: &DetectedIdentity,
) -> Result<(), BindingMismatch> {
    if stored.session_id != current.session_id {
        return Err(BindingMismatch::Session);
    }
    if !stored.device.same_device_as(&current.device) {
        return Err(BindingMismatch::Device);
    }
    if stored.policy != current.policy {
        return Err(BindingMismatch::Policy);
    }
    if stored.channel != current.channel {
        return Err(BindingMismatch::Channel);
    }
    if !chip_identity_eq(&stored.chip, &current.chip) {
        return Err(BindingMismatch::Chip);
    }
    if stored.geometry != current.geometry {
        return Err(BindingMismatch::Geometry);
    }
    if &stored.detected != redetected {
        return Err(BindingMismatch::Detection);
    }
    if stored.settings != current.settings {
        return Err(BindingMismatch::Settings);
    }
    if stored.buffer_revision != current.buffer_revision {
        return Err(BindingMismatch::Buffer);
    }
    if stored.range != current.range {
        return Err(BindingMismatch::Range);
    }
    if stored.mutation != current.mutation {
        return Err(BindingMismatch::Chip);
    }
    if stored.copy != current.copy {
        return match (&stored.copy, &current.copy) {
            (Some(stored_copy), Some(current_copy)) => {
                if stored_copy.source_channel != current_copy.source_channel
                    || stored_copy.destination_channel != current_copy.destination_channel
                {
                    Err(BindingMismatch::Channel)
                } else if !chip_identity_eq(&stored_copy.source_chip, &current_copy.source_chip) {
                    Err(BindingMismatch::Chip)
                } else if stored_copy.source_geometry != current_copy.source_geometry {
                    Err(BindingMismatch::Geometry)
                } else {
                    Err(BindingMismatch::Detection)
                }
            }
            _ => Err(BindingMismatch::Chip),
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{DeviceIdentity, DevicePolicy};
    use omniprog_core::bus::{ProgrammerCapabilities, ProgrammerInfo};
    use omniprog_core::model::ChipFamily;

    fn binding() -> TokenBinding {
        let info = ProgrammerInfo {
            id: "mock".into(),
            name: "Mock MOCK25Q".into(),
            detail: "in-memory simulator".into(),
            capabilities: ProgrammerCapabilities::CH341A,
        };
        let device = DeviceIdentity::new(7, true, &info, None, "ch341a_3v3");
        TokenBinding {
            session_id: 7,
            device: device.clone(),
            policy: DevicePolicy::allowed(),
            channel: ChannelBinding::single_channel(),
            chip: ChipFingerprint {
                id: 3,
                manufacturer: "MOCK".into(),
                name: "MOCK25Q".into(),
                family: ChipFamily::SpiNor,
                jedec_id: Some([0xEF, 0x40, 0x15]),
                size_bytes: 64 * 1024,
                voltage: omniprog_core::model::Voltage::V3_3,
                geometry: omniprog_core::model::ChipGeometry::Unsupported {
                    reason: "geometry placeholder".into(),
                },
            },
            detected: DetectedIdentity {
                family: ChipFamily::SpiNor,
                id: Some(vec![0xEF, 0x40, 0x15]),
            },
            geometry: omniprog_core::model::ChipGeometry::Unsupported {
                reason: "geometry placeholder".into(),
            },
            settings: OperationSettings::default(),
            range: Some(ByteRange::new(0, 256)),
            buffer_revision: Some(4),
            mutation: MutationKind::Write,
            copy: None,
        }
    }

    #[test]
    fn unchanged_binding_matches() {
        let b = binding();
        assert_eq!(validate_binding(&b, &b, &b.detected), Ok(()));
    }

    #[test]
    fn each_precondition_change_is_detected() {
        let stored = binding();
        let detected = stored.detected.clone();

        let mut changed = stored.clone();
        changed.session_id += 1;
        assert_eq!(
            validate_binding(&stored, &changed, &detected),
            Err(BindingMismatch::Session)
        );

        let mut changed = stored.clone();
        changed.settings.write_boost = true;
        assert_eq!(
            validate_binding(&stored, &changed, &detected),
            Err(BindingMismatch::Settings)
        );

        let mut changed = stored.clone();
        changed.buffer_revision = Some(5);
        assert_eq!(
            validate_binding(&stored, &changed, &detected),
            Err(BindingMismatch::Buffer)
        );

        let mut changed = stored.clone();
        changed.channel.resolved = 1;
        assert_eq!(
            validate_binding(&stored, &changed, &detected),
            Err(BindingMismatch::Channel)
        );

        let mut changed = stored.clone();
        changed.chip.name = "OTHER".into();
        assert_eq!(
            validate_binding(&stored, &changed, &detected),
            Err(BindingMismatch::Chip)
        );

        let redetected = DetectedIdentity {
            family: ChipFamily::SpiNor,
            id: Some(vec![0xEF, 0x40, 0x16]),
        };
        assert_eq!(
            validate_binding(&stored, &stored, &redetected),
            Err(BindingMismatch::Detection)
        );
    }

    #[test]
    fn copy_binding_covers_both_channels() {
        let mut stored = binding();
        stored.mutation = MutationKind::CopyToSecondChip;
        stored.copy = Some(CopyBinding {
            source_chip: stored.chip.clone(),
            source_detected: stored.detected.clone(),
            source_geometry: stored.geometry.clone(),
            source_channel: 0,
            destination_channel: 1,
        });
        let detected = stored.detected.clone();
        assert_eq!(validate_binding(&stored, &stored, &detected), Ok(()));

        let mut changed = stored.clone();
        changed.copy.as_mut().unwrap().source_detected.id = Some(vec![0xEF, 0x40, 0x16]);
        assert_eq!(
            validate_binding(&stored, &changed, &detected),
            Err(BindingMismatch::Detection)
        );

        let mut changed = stored.clone();
        changed.copy.as_mut().unwrap().destination_channel = 0;
        assert_eq!(
            validate_binding(&stored, &changed, &detected),
            Err(BindingMismatch::Channel)
        );

        let mut changed = stored.clone();
        changed.copy.as_mut().unwrap().source_chip.name = "OTHER".into();
        assert_eq!(
            validate_binding(&stored, &changed, &detected),
            Err(BindingMismatch::Chip)
        );
    }
}
