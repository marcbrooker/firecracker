// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-place reset (`vmm::reset`) end to end through the public API: a whole
//! microVM's memory, and a block device's overlay with both IO engines.
//! `test_sanitizers.py` runs these under ASan, which covers the reset's
//! unsafe code on real memory and real files.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

use std::os::unix::fs::FileExt;
use std::thread;
use std::time::Duration;

use vmm::devices::virtio::block::virtio::VirtioBlock;
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::block::virtio::test_utils::{default_block_with_path, set_queue};
use vmm::devices::virtio::device::VirtioDevice;
use vmm::devices::virtio::generated::virtio_blk::{
    VIRTIO_BLK_S_OK, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT,
};
use vmm::devices::virtio::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use vmm::devices::virtio::test_utils::{VirtQueue, default_interrupt, default_mem};
use vmm::snapshot::Persist;
use vmm::vstate::memory::{Bytes, GuestAddress, GuestMemoryMmap};
use vmm_sys_util::tempfile::TempFile;

/// Bytes in the test drive: 16 overlay chunks.
const DISK: usize = 64 * 1024;
/// Queue size of the test drive.
const QSIZE: u16 = 16;
/// Guest addresses of a request's header, status and data (`default_mem`
/// is 64 KiB; the queue sits at 0).
const HEADER: u64 = 0x1000;
const STATUS: u64 = 0x3000;
const DATA: u64 = 0x4000;
/// Largest request: the data area up to the end of guest memory.
const MAX_REQ: usize = 0x10000 - DATA as usize;

/// The drive's contents at the mark.
fn base_pattern() -> Vec<u8> {
    (0..DISK).map(|i| (i * 7 % 251) as u8).collect()
}

/// A guest driver issuing one request at a time on descriptor chain 0.
struct Driver<'a> {
    vq: VirtQueue<'a>,
    mem: &'a GuestMemoryMmap,
    /// Requests made available so far.
    issued: u16,
}

impl<'a> Driver<'a> {
    fn new(mem: &'a GuestMemoryMmap) -> Self {
        Driver {
            vq: VirtQueue::new(GuestAddress(0), mem, QSIZE),
            mem,
            issued: 0,
        }
    }

    /// Put a request on the queue without waiting for it.
    fn submit(&mut self, write: bool, offset: usize, len: usize) {
        assert!(offset.is_multiple_of(512) && len.is_multiple_of(512) && len <= MAX_REQ);
        let kind = if write {
            VIRTIO_BLK_T_OUT
        } else {
            VIRTIO_BLK_T_IN
        };
        self.mem.write_obj(kind, GuestAddress(HEADER)).unwrap();
        self.mem.write_obj(0u32, GuestAddress(HEADER + 4)).unwrap();
        self.mem
            .write_obj((offset / 512) as u64, GuestAddress(HEADER + 8))
            .unwrap();
        self.mem.write_obj(0xffu8, GuestAddress(STATUS)).unwrap();
        let data_flags = if write {
            VIRTQ_DESC_F_NEXT
        } else {
            VIRTQ_DESC_F_NEXT | VIRTQ_DESC_F_WRITE
        };
        self.vq.dtable[0].set(HEADER, 16, VIRTQ_DESC_F_NEXT, 1);
        self.vq.dtable[1].set(DATA, len as u32, data_flags, 2);
        self.vq.dtable[2].set(STATUS, 1, VIRTQ_DESC_F_WRITE, 0);
        self.vq.avail.ring[usize::from(self.issued % QSIZE)].set(0);
        self.issued = self.issued.wrapping_add(1);
        self.vq.avail.idx.set(self.issued);
    }

    /// Make a request and wait for it to complete successfully.
    fn request(&mut self, block: &mut VirtioBlock, write: bool, offset: usize, len: usize) {
        self.submit(write, offset, len);
        block.process_virtio_queues().unwrap();
        // The Async engine completes on its own; collect its completions.
        for _ in 0..1000 {
            if self.vq.used.idx.get() == self.issued {
                break;
            }
            thread::sleep(Duration::from_millis(1));
            block.process_async_completion_event();
        }
        assert_eq!(self.vq.used.idx.get(), self.issued, "request not completed");
        assert_eq!(
            u32::from(self.mem.read_obj::<u8>(GuestAddress(STATUS)).unwrap()),
            VIRTIO_BLK_S_OK
        );
    }

    fn write(&mut self, block: &mut VirtioBlock, offset: usize, data: &[u8]) {
        self.mem.write_slice(data, GuestAddress(DATA)).unwrap();
        self.request(block, true, offset, data.len());
    }

    fn read(&mut self, block: &mut VirtioBlock, offset: usize, len: usize) -> Vec<u8> {
        self.mem
            .write_slice(&vec![0x5a; len], GuestAddress(DATA))
            .unwrap();
        self.request(block, false, offset, len);
        let mut out = vec![0; len];
        self.mem.read_slice(&mut out, GuestAddress(DATA)).unwrap();
        out
    }

    /// The whole drive, as the guest reads it.
    fn read_all(&mut self, block: &mut VirtioBlock) -> Vec<u8> {
        let mut out = Vec::with_capacity(DISK);
        for offset in (0..DISK).step_by(MAX_REQ / 4096 * 4096) {
            let len = (DISK - offset).min(MAX_REQ / 4096 * 4096);
            out.extend(self.read(block, offset, len));
        }
        out
    }

    /// A reset puts guest memory back, the driver's view of the queue
    /// included: back to an empty queue.
    fn reset(&mut self) {
        self.issued = 0;
        self.vq.avail.idx.set(0);
        self.vq.used.idx.set(0);
    }
}

/// A marked, activated drive over a file holding `base_pattern`.
fn marked_drive(
    engine: FileEngineType,
    mem: &GuestMemoryMmap,
    driver: &Driver,
) -> (
    TempFile,
    VirtioBlock,
    <VirtioBlock as Persist<'static>>::State,
) {
    let disk = TempFile::new().unwrap();
    disk.as_file().write_all_at(&base_pattern(), 0).unwrap();
    let mut block = default_block_with_path(disk.as_path().to_str().unwrap().to_string(), engine);
    set_queue(&mut block, 0, driver.vq.create_queue());
    block.set_acked_features(block.avail_features());
    block.activate(mem.clone(), default_interrupt()).unwrap();
    block.check_resettable().unwrap();
    let state = block.save();
    block.start_overlay().unwrap();
    (disk, block, state)
}

fn backing_file(disk: &TempFile) -> Vec<u8> {
    let mut raw = vec![0; DISK];
    disk.as_file().read_exact_at(&mut raw, 0).unwrap();
    raw
}

/// Writes through the device land in the overlay, never in the backing
/// file; reads see them; writing the drive out gives its current contents;
/// and each reset brings the drive back to the mark.
#[test]
fn test_drive_overlay_through_device() {
    for engine in [FileEngineType::Sync, FileEngineType::Async] {
        let mem = default_mem();
        let mut driver = Driver::new(&mem);
        let (disk, mut block, state) = marked_drive(engine, &mem, &driver);
        let base = base_pattern();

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
            assert_eq!(driver.read_all(&mut block), model, "{engine:?} {cycle}");
            assert_eq!(backing_file(&disk), base, "backing file written");
            // Chunks 0, 3-6 and 15.
            assert_eq!(block.overlay_bytes(), Some(6 * 4096));

            let out = TempFile::new().unwrap();
            block.write_out(out.as_path(), false).unwrap();
            assert_eq!(std::fs::read(out.as_path()).unwrap(), model);

            block.drain_for_reset().unwrap();
            block.reset_to_state(&state, &mem).unwrap();
            assert_eq!(block.reset_overlay().unwrap(), 6 * 4096);
            driver.reset();
            assert_eq!(driver.read_all(&mut block), base, "{engine:?} {cycle}");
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
    let (_disk, mut block, state) = marked_drive(FileEngineType::Async, &mem, &driver);
    for _ in 0..20 {
        driver.write(&mut block, 4096, &[0xee; 4096]);
        // A read across the overlay and the backing file, not waited for.
        driver.submit(false, 0, 3 * 4096);
        block.process_virtio_queues().unwrap();

        block.drain_for_reset().unwrap();
        block.reset_to_state(&state, &mem).unwrap();
        block.reset_overlay().unwrap();
        driver.reset();
        block.process_async_completion_event();
        assert_eq!(driver.vq.used.idx.get(), 0, "a dropped read completed");
        assert_eq!(driver.read_all(&mut block), base_pattern());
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
        vmm.lock().unwrap().stop(FcExitCode::Ok);

        let (vmm, _evmgr) = default_vmm(None);
        act(&vmm, VmmAction::Pause).unwrap();
        let e = act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap_err();
        assert!(e.contains("dirty page tracking"), "{e}");
        vmm.lock().unwrap().stop(FcExitCode::Ok);
    }
}
