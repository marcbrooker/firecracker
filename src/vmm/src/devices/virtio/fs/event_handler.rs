// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Activation and backend-loss events of the vhost-user-fs device.

#![forbid(unsafe_code)]

use event_manager::{EventOps, Events, MutEventSubscriber};
use vmm_sys_util::epoll::EventSet;

use super::VhostUserFs;
use crate::devices::virtio::device::VirtioDevice;
use crate::logger::{error, warn};

impl VhostUserFs {
    const PROCESS_ACTIVATE: u32 = 0;
    const PROCESS_BACKEND: u32 = 1;

    fn activate_events(&self) -> Events {
        Events::with_data(&self.activate_evt, Self::PROCESS_ACTIVATE, EventSet::IN)
    }

    /// Hang-up of the backend socket. The backend sends nothing unasked on this socket, so
    /// readability is not watched; epoll always reports `HANG_UP` and `ERROR` too.
    fn backend_events(&self) -> Events {
        Events::with_data(
            &self.backend_watch,
            Self::PROCESS_BACKEND,
            EventSet::READ_HANG_UP,
        )
    }

    fn process_activate_event(&self, ops: &mut EventOps) {
        if let Err(err) = self.activate_evt.read() {
            error!("vhost-user-fs: cannot read the activate event: {err}");
        }
        if let Err(err) = ops.remove(self.activate_events()) {
            error!("vhost-user-fs: cannot unregister the activate event: {err}");
        }
        if let Err(err) = ops.add(self.backend_events()) {
            error!("vhost-user-fs: cannot watch the backend: {err}");
        }
    }

    fn process_backend_event(&mut self, ops: &mut EventOps) {
        // Level-triggered: stop watching, or the event loop would spin on the hang-up.
        if let Err(err) = ops.remove(self.backend_events()) {
            error!("vhost-user-fs: cannot stop watching the backend: {err}");
        }
        self.backend_lost();
    }
}

impl MutEventSubscriber for VhostUserFs {
    fn process(&mut self, event: Events, ops: &mut EventOps) {
        match event.data() {
            Self::PROCESS_ACTIVATE if self.is_activated() => self.process_activate_event(ops),
            Self::PROCESS_BACKEND => self.process_backend_event(ops),
            source => warn!(
                "vhost-user-fs: spurious event {:?} from source {source}",
                event.event_set()
            ),
        }
    }

    fn init(&mut self, ops: &mut EventOps) {
        if let Err(err) = ops.add(self.activate_events()) {
            error!("vhost-user-fs: cannot register the activate event: {err}");
        }
    }
}
