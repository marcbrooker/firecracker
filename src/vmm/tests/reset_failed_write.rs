// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil repro, target mark-overlay-lifecycle, group G6 (cex10): on the
//! Async engine a whole-chunk write marks its overlay chunk dirty when it is
//! submitted. If the kernel then fails the write, nothing clears the bit, so
//! the chunk reads from the overlay file (a hole: zeros) instead of the old
//! contents. A failed write must leave the chunk reading as the old or the
//! new data.
//!
//! The failure is made with `RLIMIT_FSIZE`: a write past the limit fails
//! with `EFBIG`, which a full host filesystem (`ENOSPC`) does in production.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

mod common;

use common::{Driver, active_drive, mark};
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::test_utils::default_mem;
use vmm::vstate::memory::{Bytes, GuestAddress};

const DISK: usize = 64 * 1024;
const STATUS: u64 = 0x3000;
const DATA: u64 = 0x4000;

#[test]
fn test_failed_async_write_leaves_old_or_new() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let base: Vec<u8> = (0..DISK).map(|i| (i * 7 % 251) as u8 | 1).collect();
    let (_disk, mut block) = active_drive(FileEngineType::Async, &mem, &driver, &base, false);
    let _state = mark(&mut block, &mut driver);

    // Overlay writes at or past 8 KiB now fail. The overlay file was sized at
    // the mark, so only writes are affected.
    // SAFETY: plain libc calls with valid arguments.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        let lim = libc::rlimit {
            rlim_cur: 8192,
            rlim_max: libc::RLIM_INFINITY,
        };
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &lim), 0);
    }

    // A whole-chunk write to chunk 4 (offset 16 KiB): no copy-up, so the
    // chunk is marked dirty at submit.
    let new = vec![0xee_u8; 4096];
    mem.write_slice(&new, GuestAddress(DATA)).unwrap();
    driver.submit(true, 4 * 4096, 4096);
    block.process_virtio_queues().unwrap();
    for _ in 0..1000 {
        if driver.vq.used.idx.get() == driver.issued {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        block.process_async_completion_event();
    }
    assert_eq!(
        driver.vq.used.idx.get(),
        driver.issued,
        "write not completed"
    );
    let status = mem.read_obj::<u8>(GuestAddress(STATUS)).unwrap();
    assert_ne!(
        status, 0,
        "the write was expected to fail (VIRTIO_BLK_S_OK)"
    );

    let got = driver.read(&mut block, 4 * 4096, 4096);
    let old = &base[4 * 4096..5 * 4096];
    assert!(
        got == old || got == new,
        "chunk after a failed write reads as neither the old nor the new data: \
         first bytes {:?}, old {:?}",
        &got[..8],
        &old[..8]
    );
}
