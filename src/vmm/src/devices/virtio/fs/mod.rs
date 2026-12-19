// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The vhost-user-fs device: virtio-fs (device ID 26) served by an external backend.
//!
//! | Module | Contents |
//! |---|---|
//! | [`core`] | The device's decisions, without I/O, checked with Kani |
//! | [`device`] | The device, a vhost-user frontend |
//! | [`event_handler`] | Activation and backend-loss events |
//! | [`metrics`] | Per-device metrics, emitted as `fs_<id>` |
//!
//! What the device promises is in `docs/vhost-user-fs-spec.md`.

pub mod core;
pub mod device;
pub mod event_handler;
pub mod metrics;

#[cfg(test)]
#[path = "../../../../tests/fs_backend/mod.rs"]
pub(crate) mod fake_backend;

use std::time::Duration;

use self::core::BackendRefusal;
pub use self::device::VhostUserFs;
use crate::devices::virtio::vhost_user::VhostUserError;

/// Queue size of every vhost-user-fs queue.
pub const QUEUE_SIZE: u16 = 1024;

/// The longest the configuration of a device waits for its backend (F7).
pub const BACKEND_TIMEOUT: Duration = Duration::from_secs(5);

/// The smallest send buffer the device accepts on the backend socket. It holds every message of
/// one activation unread, so a backend that stops reading cannot block the activating vCPU (A6).
/// One activation is at most 56 messages, which Linux accounts as about 44 KiB.
pub const ACTIVATION_SEND_BUFFER: usize = 128 * 1024;

/// Errors creating a vhost-user-fs device.
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum VhostUserFsError {
    /// vhost-user: {0}
    VhostUser(VhostUserError),
    /// Cannot read the backend's config: {0}
    GetConfig(vhost::Error),
    /// The backend is refused: {0}
    Refused(BackendRefusal),
    /// The backend did not answer within {0:?}
    Timeout(Duration),
    /// Cannot open an eventfd: {0}
    EventFd(std::io::Error),
    /// Cannot duplicate the backend socket, or size its send buffer: {0}
    Socket(std::io::Error),
    /// The backend socket's send buffer is {0} bytes, too small to hold an activation; raise
    /// net.core.wmem_max
    SendBuffer(usize),
    /// Cannot start the thread that bounds the configuration: {0}
    Watchdog(std::io::Error),
}
