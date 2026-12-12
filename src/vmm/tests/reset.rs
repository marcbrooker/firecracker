// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-place reset (`vmm::reset`) end to end through the public API: a whole
//! microVM's memory, and a block device's overlay with both IO engines.
//! `test_sanitizers.py` runs these under ASan, which covers the reset's
//! unsafe code on real memory and real files.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

mod common;

use common::{Driver, active_drive, file_contents, mark, reset};
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::block::virtio::test_utils::{default_block_with_path, set_queue};
use vmm::devices::virtio::device::VirtioDevice;
use vmm::devices::virtio::test_utils::{default_interrupt, default_mem};
use vmm_sys_util::tempfile::TempFile;

/// Bytes in the test drive: 16 overlay chunks.
const DISK: usize = 64 * 1024;

/// The drive's contents at the mark.
fn base_pattern() -> Vec<u8> {
    (0..DISK).map(|i| (i * 7 % 251) as u8).collect()
}

/// Writes through the device land in the overlay, never in the backing
/// file; reads see them; writing the drive out gives its current contents;
/// and each reset brings the drive back to the mark.
#[test]
fn test_drive_overlay_through_device() {
    for engine in [FileEngineType::Sync, FileEngineType::Async] {
        let mem = default_mem();
        let mut driver = Driver::new(&mem);
        let base = base_pattern();
        let (disk, mut block) = active_drive(engine, &mem, &driver, &base, false);
        let state = mark(&mut block, &mut driver);

        for cycle in 0..3u8 {
            let mut model = base.clone();
            // An unaligned sector, a run over three chunks starting mid
            // chunk, and the drive's last sector.
            let writes = [(512, 512), (3 * 4096 + 1024, 3 * 4096), (DISK - 512, 512)];
            for (i, &(offset, len)) in writes.iter().enumerate() {
                let data = vec![cycle * 16 + i as u8 + 1; len];
                driver.write(&mut block, offset, &data);
                model[offset..offset + len].copy_from_slice(&data);
            }
            assert_eq!(
                driver.read_all(&mut block, DISK),
                model,
                "{engine:?} {cycle}"
            );
            assert_eq!(file_contents(&disk, DISK), base, "backing file written");
            // Chunks 0, 3-6 and 15.
            assert_eq!(block.overlay_bytes(), Some(6 * 4096));

            let out = TempFile::new().unwrap();
            block.write_out(out.as_path(), false).unwrap();
            assert_eq!(std::fs::read(out.as_path()).unwrap(), model);

            assert_eq!(reset(&mut block, &mut driver, &state), 6 * 4096);
            assert_eq!(
                driver.read_all(&mut block, DISK),
                base,
                "{engine:?} {cycle}"
            );
            assert_eq!(block.overlay_bytes(), Some(0));
        }
    }
}

/// A read still in flight on the Async engine when the reset starts is
/// waited for and dropped: it never completes into the reset queue, and the
/// drive reads as at the mark afterwards.
#[test]
fn test_drive_reset_with_read_in_flight() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let (_disk, mut block) =
        active_drive(FileEngineType::Async, &mem, &driver, &base_pattern(), false);
    let state = mark(&mut block, &mut driver);
    for _ in 0..20 {
        driver.write(&mut block, 4096, &[0xee; 4096]);
        // A read across the overlay and the backing file, not waited for.
        driver.submit(false, 0, 3 * 4096);
        block.process_virtio_queues().unwrap();

        reset(&mut block, &mut driver, &state);
        block.process_async_completion_event();
        assert_eq!(driver.vq.used.idx.get(), 0, "a dropped read completed");
        assert_eq!(driver.read_all(&mut block, DISK), base_pattern());
    }
}

/// A few thousand random sequences of writes, reads, discards, flushes,
/// resets (some with a read in flight), marks and write-outs, each checked
/// against a model of the disk: the differential test the `overlay` fuzz
/// target runs, from a fixed seed so it runs on stable in CI.
#[test]
fn test_drive_overlay_differential() {
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for _ in 0..300 {
        let len = 4 + (next() % 200) as usize;
        let input: Vec<u8> = (0..len).map(|_| next() as u8).collect();
        common::differential(&input);
    }
}

/// A drive that was never marked cannot be reset.
#[test]
fn test_drive_reset_needs_mark() {
    let mem = default_mem();
    let driver = Driver::new(&mem);
    let disk = TempFile::new().unwrap();
    disk.as_file().set_len(DISK as u64).unwrap();
    let mut block = default_block_with_path(
        disk.as_path().to_str().unwrap().to_string(),
        FileEngineType::Sync,
    );
    // Not active yet: nothing to mark.
    block.check_resettable().unwrap_err();
    block.start_overlay().unwrap_err();
    set_queue(&mut block, 0, driver.vq.create_queue());
    block.set_acked_features(block.avail_features());
    block.activate(mem.clone(), default_interrupt()).unwrap();
    block.reset_overlay().unwrap_err();
}

#[cfg(target_arch = "aarch64")]
mod microvm {
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use vm_memory::GuestMemoryBackend;
    use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
    use vmm::test_utils::{default_vmm, dirty_tracking_vmm};
    use vmm::vmm_config::instance_info::VmState;
    use vmm::vmm_config::snapshot::{MarkParams, ResetParams};
    use vmm::vstate::memory::{Bytes, GuestMemoryRegion};
    use vmm::{EventManager, FcExitCode, Vmm};

    fn act(vmm: &Arc<Mutex<Vmm>>, action: VmmAction) -> Result<VmmData, String> {
        let mut controller = RuntimeApiController::new(vmm.clone());
        let mut event_manager = EventManager::new().unwrap();
        controller
            .handle_request(action, &mut event_manager)
            .map_err(|e| format!("{e:?}"))
    }

    /// All of guest memory, region by region.
    fn memory(vmm: &Arc<Mutex<Vmm>>) -> Vec<Vec<u8>> {
        let vmm = vmm.lock().unwrap();
        let mem = vmm.vm.as_kvm().unwrap().guest_memory();
        mem.iter()
            .map(|region| {
                let mut bytes = vec![0; region.len() as usize];
                mem.read_slice(&mut bytes, region.start_addr()).unwrap();
                bytes
            })
            .collect()
    }

    /// Write into guest memory from the host, as a device would, at a few
    /// places across the first region.
    fn scribble(vmm: &Arc<Mutex<Vmm>>, cycle: u8) {
        let vmm = vmm.lock().unwrap();
        let mem = vmm.vm.as_kvm().unwrap().guest_memory();
        let region = mem.iter().next().unwrap();
        let (start, len) = (region.start_addr(), region.len());
        for k in 0..8u64 {
            // Unaligned, and one write across a page boundary.
            let off = (len / 8 * k + 4096 * k + 4093).min(len - 16);
            mem.write_slice(
                &[cycle ^ 0xa5; 16],
                vmm::vstate::memory::GuestAddress(start.0 + off),
            )
            .unwrap();
        }
    }

    fn state(vmm: &Arc<Mutex<Vmm>>) -> VmState {
        vmm.lock().unwrap().instance_info().state
    }

    /// After every reset all of guest memory equals what it was at the
    /// mark, whatever the guest and the host wrote in between, with and
    /// without hot pages, and with the one-request cycle.
    #[test]
    fn test_reset_restores_all_memory() {
        for hot_pages in [false, true] {
            let (vmm, _evmgr) = dirty_tracking_vmm(None);
            act(&vmm, VmmAction::Pause).unwrap();
            act(
                &vmm,
                VmmAction::MarkResetPoint(MarkParams {
                    hot_pages,
                    uffd_refetch: false,
                }),
            )
            .unwrap();
            let marked = memory(&vmm);

            for cycle in 0..4u8 {
                act(&vmm, VmmAction::Resume).unwrap();
                thread::sleep(Duration::from_millis(20));
                if cycle % 2 == 0 {
                    act(&vmm, VmmAction::Pause).unwrap();
                    scribble(&vmm, cycle);
                    let data = act(&vmm, VmmAction::ResetToMark(ResetParams::default())).unwrap();
                    let VmmData::ResetStats(stats) = data else {
                        panic!("no reset stats: {data:?}");
                    };
                    assert!(stats.pages > 0, "nothing put back");
                    assert_eq!(state(&vmm), VmState::Paused);
                } else {
                    // One request: pause, reset and resume a running VM.
                    act(
                        &vmm,
                        VmmAction::ResetToMark(ResetParams {
                            resume_vm: true,
                            ..Default::default()
                        }),
                    )
                    .unwrap();
                    assert_eq!(state(&vmm), VmState::Running);
                    act(&vmm, VmmAction::Pause).unwrap();
                    act(&vmm, VmmAction::ResetToMark(ResetParams::default())).unwrap();
                }
                assert!(
                    memory(&vmm) == marked,
                    "memory differs from the mark (hot_pages {hot_pages}, cycle {cycle})"
                );
            }
            vmm.lock().unwrap().stop(FcExitCode::Ok);
        }
    }

    /// Marking needs a paused VM with dirty page tracking; resetting needs
    /// a mark and, without `resume_vm`, a paused VM.
    #[test]
    fn test_reset_preconditions() {
        let (vmm, _evmgr) = dirty_tracking_vmm(None);
        act(&vmm, VmmAction::ResetToMark(ResetParams::default())).unwrap_err();
        act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap_err();
        act(&vmm, VmmAction::Pause).unwrap();
        act(&vmm, VmmAction::ResetToMark(ResetParams::default())).unwrap_err();
        act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap();
        act(&vmm, VmmAction::Resume).unwrap();
        act(&vmm, VmmAction::ResetToMark(ResetParams::default())).unwrap_err();
        assert_eq!(state(&vmm), VmState::Running);
        // A refused mark keeps the earlier one.
        act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap_err();
        act(&vmm, VmmAction::Pause).unwrap();
        act(&vmm, VmmAction::ResetToMark(ResetParams::default())).unwrap();
        vmm.lock().unwrap().stop(FcExitCode::Ok);

        let (vmm, _evmgr) = default_vmm(None);
        act(&vmm, VmmAction::Pause).unwrap();
        let e = act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap_err();
        assert!(e.contains("dirty page tracking"), "{e}");
        vmm.lock().unwrap().stop(FcExitCode::Ok);
    }

    /// A reset that fails (here: the dirty-bitmap file cannot be written)
    /// must leave the VM so that a retried reset still puts back every page
    /// written since the mark (R1, R5, R6).
    #[test]
    fn test_reset_retry_after_failed_reset() {
        let mut wrong = Vec::new();
        for hot_pages in [false, true] {
            let (vmm, _evmgr) = dirty_tracking_vmm(None);
            act(&vmm, VmmAction::Pause).unwrap();
            act(
                &vmm,
                VmmAction::MarkResetPoint(MarkParams {
                    hot_pages,
                    uffd_refetch: false,
                }),
            )
            .unwrap();
            let marked = memory(&vmm);
            act(&vmm, VmmAction::Resume).unwrap();
            thread::sleep(Duration::from_millis(20));
            act(&vmm, VmmAction::Pause).unwrap();
            scribble(&vmm, 1);
            assert!(memory(&vmm) != marked, "scribble changed nothing");

            // First reset fails after the dirty set was consumed.
            act(
                &vmm,
                VmmAction::ResetToMark(ResetParams {
                    dirty_bitmap_path: Some("/nonexistent-dir/dirty.bitmap".into()),
                    ..Default::default()
                }),
            )
            .unwrap_err();
            // Retry without the bad path.
            act(&vmm, VmmAction::ResetToMark(ResetParams::default())).unwrap();
            if memory(&vmm) != marked {
                wrong.push(hot_pages);
            }
            vmm.lock().unwrap().stop(FcExitCode::Ok);
        }
        assert!(
            wrong.is_empty(),
            "retried reset returned Ok but memory differs from the mark (hot_pages {wrong:?})"
        );
    }
}
