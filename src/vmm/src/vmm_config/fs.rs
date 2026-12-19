// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Configuration of vhost-user-fs devices (`PUT /fs/{fs_id}`, `fs-devices`).

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::devices::virtio::device::VirtioDevice;
use crate::devices::virtio::fs::{VhostUserFs, VhostUserFsError};

/// One vhost-user-fs device: an id, and the backend's vhost-user socket.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FsDeviceConfig {
    /// Unique identifier of the device.
    pub fs_id: String,
    /// Path of the backend's vhost-user socket. The backend supplies the mount tag.
    pub socket: String,
}

/// Why a vhost-user-fs device is refused (F6).
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum FsConfigError {
    /// The fs_id is empty
    EmptyId,
    /// A vhost-user-fs device with id {0} already exists
    DuplicateId(String),
    /// Cannot create the vhost-user-fs device: {0}
    CreateDevice(#[from] VhostUserFsError),
}

/// The vhost-user-fs devices, connected to their backends when configured.
#[derive(Debug, Default)]
pub struct FsBuilder {
    /// The devices, in configuration order.
    pub devices: Vec<Arc<Mutex<VhostUserFs>>>,
}

impl FsBuilder {
    /// Connect to the backend, check it, and add the device; on a refusal nothing is added.
    pub fn insert(&mut self, config: FsDeviceConfig) -> Result<(), FsConfigError> {
        if config.fs_id.is_empty() {
            return Err(FsConfigError::EmptyId);
        }
        if self
            .devices
            .iter()
            .any(|d| d.lock().expect("Poisoned lock").id() == config.fs_id)
        {
            return Err(FsConfigError::DuplicateId(config.fs_id));
        }
        let device = VhostUserFs::new(config)?;
        self.devices.push(Arc::new(Mutex::new(device)));
        Ok(())
    }

    /// The configs of the devices, in configuration order.
    pub fn configs(&self) -> Vec<FsDeviceConfig> {
        self.devices
            .iter()
            .map(|d| d.lock().expect("Poisoned lock").config())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::fs::fake_backend::{Behaviour, FakeBackend};

    // F6: an empty or duplicate id is refused, and nothing is added.
    #[test]
    fn test_insert_refusals() {
        let mut builder = FsBuilder::default();
        let backend = FakeBackend::start(Behaviour::default());
        let err = builder
            .insert(FsDeviceConfig {
                fs_id: String::new(),
                socket: backend.path.clone(),
            })
            .unwrap_err();
        assert!(matches!(err, FsConfigError::EmptyId), "{err:?}");
        assert!(builder.devices.is_empty());

        let config = FsDeviceConfig {
            fs_id: "config_test".to_string(),
            socket: backend.path.clone(),
        };
        builder.insert(config.clone()).unwrap();
        let err = builder.insert(config.clone()).unwrap_err();
        assert!(matches!(err, FsConfigError::DuplicateId(_)), "{err:?}");
        assert_eq!(builder.configs(), vec![config]);

        // A refused backend adds nothing either.
        let err = builder
            .insert(FsDeviceConfig {
                fs_id: "config_test_2".to_string(),
                socket: "/nonexistent/fs.sock".to_string(),
            })
            .unwrap_err();
        assert!(matches!(err, FsConfigError::CreateDevice(_)), "{err:?}");
        assert_eq!(builder.devices.len(), 1);
    }
}
