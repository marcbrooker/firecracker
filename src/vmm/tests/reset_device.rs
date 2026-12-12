// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Block device state across a device reset and an in-place reset: dirty
//! pages of reads in flight, the completion eventfd, the rate limiter, and a
//! backing file swapped with a request in flight.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use common::{Driver, active_drive, mark, reset};
use vmm::devices::virtio::block::virtio::VirtioBlock;
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::block::virtio::test_utils::{default_config, set_queue};
use vmm::devices::virtio::device::VirtioDevice;
use vmm::devices::virtio::test_utils::default_mem;
use vmm::devices::virtio::transport::VirtioInterrupt;
use vmm::devices::virtio::transport::mmio::IrqTrigger;
use vmm::test_utils::single_region_mem_dirty_tracking;
use vmm::vmm_config::{RateLimiterConfig, TokenBucketConfig};
use vmm::vstate::memory::{Bytes, GuestAddress, GuestMemoryExtension, GuestMemoryMmap};
use vmm_sys_util::tempfile::TempFile;

const DISK: usize = 64 * 1024;
const DATA: u64 = 0x4000;
const LEN: usize = 8192;

/// An activated drive over a zeroed file; returns the interrupt it raises.
fn drive(
    engine: FileEngineType,
    mem: &GuestMemoryMmap,
    driver: &Driver,
    rate_limiter: Option<RateLimiterConfig>,
    event_idx: bool,
) -> (TempFile, VirtioBlock, Arc<IrqTrigger>) {
    let disk = TempFile::new().unwrap();
    disk.as_file().set_len(DISK as u64).unwrap();
    let mut config = default_config(disk.as_path().to_str().unwrap().to_string(), engine);
    if rate_limiter.is_some() {
        config.rate_limiter = rate_limiter;
    }
    let mut block = VirtioBlock::new(config).unwrap();
    set_queue(&mut block, 0, driver.vq.create_queue());
    // VIRTIO_RING_F_EVENT_IDX is bit 29; a driver need not negotiate it.
    let features = block.avail_features();
    block.set_acked_features(if event_idx {
        features
    } else {
        features & !(1 << 29)
    });
    let irq = Arc::new(IrqTrigger::new());
    block.activate(mem.clone(), irq.clone()).unwrap();
    (disk, block, irq)
}

/// cex4 (R3), driver without VIRTIO_RING_F_EVENT_IDX: a read that completed in the kernel, but whose completion the
/// device never handled, is dropped by the reset. Its io_uring completion
/// eventfd stays readable, so the first completion event after the reset
/// raises an interrupt although no request completed: the guest at the mark
/// had no interrupt pending.
#[test]
fn test_reset_leaves_no_stale_completion_event() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let (_disk, mut block, irq) = drive(FileEngineType::Async, &mem, &driver, None, false);
    let state = mark(&mut block, &mut driver);

    // A read after the mark, completed by the kernel but not handled.
    driver.submit(false, 0, 4096);
    block.process_virtio_queues().unwrap();
    thread::sleep(Duration::from_millis(200));

    reset(&mut block, &mut driver, &state);
    // R3: interrupts the guest was handling are cleared by the reset.
    irq.status().store(0, Ordering::SeqCst);

    // The device runs again; the VMM handles whatever events are ready.
    block.process_async_completion_event();
    assert_eq!(driver.vq.used.idx.get(), 0, "a dropped read completed");
    assert_eq!(
        irq.status().load(Ordering::SeqCst),
        0,
        "an interrupt was raised after the reset for a completion that belongs to the discarded timeline"
    );
}

/// cex5 (R6): the rate limiter's tokens (and blocked flag) at the mark are
/// not restored. A drive that could serve a request at the mark, whose
/// tokens the discarded timeline used up, cannot serve it after the reset:
/// what a reset gives the guest depends on the previous run.
#[test]
fn test_reset_restores_rate_limiter() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    // One operation per minute, no burst: the bucket holds one token.
    let limiter = RateLimiterConfig {
        bandwidth: None,
        ops: Some(TokenBucketConfig {
            size: 1,
            one_time_burst: None,
            refill_time: 60_000,
        }),
    };
    let (_disk, mut block, _irq) = drive(FileEngineType::Sync, &mem, &driver, Some(limiter), true);
    let state = mark(&mut block, &mut driver);

    // The Sync engine completes a request inside process_virtio_queues.
    let serve = |block: &mut VirtioBlock, driver: &mut Driver| -> bool {
        driver.submit(false, 0, 4096);
        block.process_virtio_queues().unwrap();
        driver.vq.used.idx.get() == driver.issued
    };

    // The discarded timeline spends the token.
    assert!(serve(&mut block, &mut driver), "first request at the mark");
    reset(&mut block, &mut driver, &state);

    // Same as at the mark: the bucket must be full again.
    assert!(
        serve(&mut block, &mut driver),
        "the request that was served at the mark is throttled after the reset: rate limiter tokens of the discarded timeline"
    );
}

#[test]
fn test_guest_device_reset_with_read_in_flight_marks_dirty() {
    let mem = single_region_mem_dirty_tracking(0x10000);
    let mut driver = Driver::new(&mem);
    let base: Vec<u8> = (0..DISK).map(|i| (i * 7 % 251) as u8 | 1).collect();
    let (_disk, mut block) = active_drive(FileEngineType::Async, &mem, &driver, &base, false);
    let _state = mark(&mut block, &mut driver);

    // The mark: the guest's data buffer holds a known pattern.
    mem.write_slice(&[0x5a; LEN], GuestAddress(DATA)).unwrap();
    let mut at_mark = vec![0u8; LEN];
    mem.read_slice(&mut at_mark, GuestAddress(DATA)).unwrap();
    let _ = mem.take_dirty(); // dirty set starts empty at the mark

    // Guest submits a read that is in flight, then writes status 0 (device reset).
    driver.submit(false, 0, LEN);
    block.process_virtio_queues().unwrap();
    assert!(block.reset(), "device reset failed");

    let mut now = vec![0u8; LEN];
    mem.read_slice(&mut now, GuestAddress(DATA)).unwrap();
    assert_ne!(
        now, at_mark,
        "the in-flight read never wrote the buffer; test cannot show it"
    );

    // R1: every page that differs from the mark must be in the dirty set reset restores.
    let dirty = mem.take_dirty();
    for page in [DATA / 4096, DATA / 4096 + 1] {
        let lo = (page * 4096 - DATA) as usize;
        if now[lo..lo + 4096] != at_mark[lo..lo + 4096] {
            let bit = dirty[0][(page / 64) as usize] >> (page % 64) & 1;
            assert_eq!(
                bit, 1,
                "page {page:#x} was written by the read but is not dirty"
            );
        }
    }
}

/// A guest write in flight when the drive's backing file is swapped must
/// still complete: its descriptor must reach the used ring.
#[test]
fn test_update_disk_image_with_write_in_flight() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let base = vec![0u8; DISK];
    let (_disk, mut block) = active_drive(FileEngineType::Async, &mem, &driver, &base, false);

    let other = TempFile::new().unwrap();
    other.as_file().set_len(DISK as u64).unwrap();

    driver.submit(true, 0, 4096);
    block.process_virtio_queues().unwrap();
    // PATCH /drives with a new path_on_host, request still in flight.
    block
        .update_disk_image(other.as_path().to_str().unwrap().to_string())
        .unwrap();

    for _ in 0..1000 {
        if driver.vq.used.idx.get() == driver.issued {
            break;
        }
        thread::sleep(Duration::from_millis(1));
        block.process_async_completion_event();
    }
    assert_eq!(
        driver.vq.used.idx.get(),
        driver.issued,
        "request in flight across update_disk_image never completed (used ring {} of {})",
        driver.vq.used.idx.get(),
        driver.issued
    );
}
