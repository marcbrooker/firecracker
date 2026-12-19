// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! vhost-user-fs F11: a refused or dropped device leaves no file descriptor and no thread
//! behind. One test in its own binary, so that no other test opens files while it counts.

#![allow(clippy::tests_outside_test_module)]

use vmm::devices::virtio::fs::VhostUserFs;
use vmm::vmm_config::fs::FsDeviceConfig;

mod fs_backend;
use fs_backend::{Behaviour, FakeBackend, Fault, FullBackend};

fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").unwrap().count()
}

/// The thread count, once it is `want` or a second has passed. A joined thread can stay listed
/// in /proc for a moment, until the kernel reaps it: joining waits for the thread to clear its
/// tid, which it does before it is removed.
fn settled_threads(want: usize) -> usize {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        let count = threads();
        if count == want || std::time::Instant::now() > deadline {
            return count;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Create a device on `behaviour`'s backend, drop it, and wait for the backend to see the
/// socket close.
fn create_and_drop(behaviour: Behaviour) -> bool {
    let backend = FakeBackend::start(behaviour);
    let config = FsDeviceConfig {
        fs_id: "fd_leak".to_string(),
        socket: backend.path.clone(),
    };
    let created = VhostUserFs::new(config).is_ok();
    backend.wait_closed();
    created
}

#[test]
fn test_no_leak() {
    // Warm up anything opened once per process, such as the logger. It starts no thread that
    // stays.
    let before = threads();
    assert!(create_and_drop(Behaviour::default()));
    let (fds, tasks) = (open_fds(), settled_threads(before));

    let mut cases = vec![Behaviour::default()];
    for at in 0..5 {
        for fault in [Fault::Close, Fault::Malformed, Fault::Short] {
            cases.push(Behaviour {
                fault: Some((at, fault)),
                ..Default::default()
            });
        }
    }
    // One stall, at GET_CONFIG: refused when the 5 s bound passes.
    cases.push(Behaviour {
        fault: Some((4, Fault::Stall)),
        ..Default::default()
    });
    cases.push(Behaviour {
        config: fs_backend::config(b"", 1),
        ..Default::default()
    });

    for (i, behaviour) in cases.into_iter().enumerate() {
        let should_create = behaviour.fault.is_none() && behaviour.config[0] != 0;
        assert_eq!(create_and_drop(behaviour), should_create, "case {i}");
        assert_eq!(open_fds(), fds, "case {i}: file descriptors leaked");
        assert_eq!(
            settled_threads(tasks),
            tasks,
            "case {i}: a thread was left behind"
        );
    }

    // A backend whose listen queue is full: refused when the 5 s bound passes.
    let full = FullBackend::start();
    // FullBackend's own thread, which drains its queue if a test hangs.
    let (fds, tasks) = (open_fds(), settled_threads(tasks + 1));
    let config = FsDeviceConfig {
        fs_id: "fd_leak".to_string(),
        socket: full.path.clone(),
    };
    VhostUserFs::new(config).unwrap_err();
    assert_eq!(open_fds(), fds, "full queue: file descriptors leaked");
    assert_eq!(
        settled_threads(tasks),
        tasks,
        "full queue: a thread was left behind"
    );
}
