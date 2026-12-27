// SPDX-License-Identifier: GPL-3.0-or-later
//! Programmer acquisition seam.
//!
//! The worker never hard-codes USB access: the default [`SystemProvider`]
//! delegates to `omniprog-transport`, while tests can inject a provider that
//! returns wrapped or scripted [`Programmer`] implementations. Opening a real
//! device is always an explicit provider call; there is no fallback path to the
//! simulator.

use crate::error::EngineError;
use crate::message::{MessageId, Params};
use omniprog_core::bus::Programmer;
use omniprog_core::model::ChipSpec;
use omniprog_testkit::MockProgrammer;
use omniprog_transport::{DeviceEntry, DriverBackend};
use std::path::PathBuf;

/// Optional worker configuration.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Override the bundled chip database with a database file on disk.
    pub database_path: Option<PathBuf>,
    /// Default board profile used when a command does not specify one.
    pub default_profile_id: String,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            database_path: None,
            default_profile_id: "ch341a_3v3".into(),
        }
    }
}

pub trait ProgrammerProvider: Send + Sync {
    fn list_devices(&self, backend: DriverBackend) -> Result<Vec<DeviceEntry>, EngineError>;
    fn open_real(
        &self,
        backend: DriverBackend,
        device: Option<usize>,
        profile_id: &str,
    ) -> Result<Box<dyn Programmer>, EngineError>;
    fn open_mock(
        &self,
        chip: &ChipSpec,
        seed_pattern: bool,
    ) -> Result<Box<dyn Programmer>, EngineError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProvider;

impl ProgrammerProvider for SystemProvider {
    fn list_devices(&self, backend: DriverBackend) -> Result<Vec<DeviceEntry>, EngineError> {
        omniprog_transport::list_devices_with(backend).map_err(|err| {
            EngineError::from_core(
                MessageId::DeviceListFailed,
                Params::new().with_text("backend", backend.id()),
                &err,
            )
        })
    }

    fn open_real(
        &self,
        backend: DriverBackend,
        device: Option<usize>,
        profile_id: &str,
    ) -> Result<Box<dyn Programmer>, EngineError> {
        omniprog_transport::open_with(backend, device, profile_id).map_err(|err| {
            let mut params = Params::new()
                .with_text("backend", backend.id())
                .with_text("profile", profile_id.to_string());
            if let Some(index) = device {
                params = params.with_u64("device_index", index as u64);
            }
            EngineError::from_core(MessageId::ConnectionFailed, params, &err)
        })
    }

    fn open_mock(
        &self,
        chip: &ChipSpec,
        seed_pattern: bool,
    ) -> Result<Box<dyn Programmer>, EngineError> {
        let mut mock = MockProgrammer::for_chip(chip).map_err(|err| {
            EngineError::from_core(
                MessageId::MockSessionFailed,
                Params::new()
                    .with_text("chip", chip.name.clone())
                    .with_bool("simulator", true),
                &err,
            )
        })?;
        if seed_pattern {
            mock.fill_pattern();
        }
        Ok(Box::new(mock))
    }
}
