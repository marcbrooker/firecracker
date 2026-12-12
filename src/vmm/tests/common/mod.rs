// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A guest driver for a block device, and a differential test of the
//! drive overlay (in-place reset) against a model of the disk. Shared by
//! `tests/reset.rs` and the `overlay` fuzz target (`src/vmm/fuzz`).

#![allow(dead_code, clippy::cast_possible_truncation)]

use std::os::unix::fs::FileExt;
use std::thread;
use std::time::Duration;

use vmm::devices::virtio::block::virtio::VirtioBlock;
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::block::virtio::test_utils::{default_config, set_queue};
use vmm::devices::virtio::device::VirtioDevice;
use vmm::devices::virtio::generated::virtio_blk::{
    VIRTIO_BLK_S_OK, VIRTIO_BLK_T_DISCARD, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT,
};
use vmm::devices::virtio::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use vmm::devices::virtio::test_utils::{VirtQueue, default_interrupt, default_mem};
use vmm::snapshot::Persist;
use vmm::vstate::memory::{Bytes, GuestAddress, GuestMemoryMmap};
use vmm_sys_util::tempfile::TempFile;

/// Queue size of the test drive.
pub const QSIZE: u16 = 16;
/// Guest addresses of a request's header, status and data (`default_mem`
/// is 64 KiB; the queue sits at 0).
const HEADER: u64 = 0x1000;
const STATUS: u64 = 0x3000;
const DATA: u64 = 0x4000;
/// Largest request: the data area up to the end of guest memory, in whole
/// 4 KiB pages.
pub const MAX_REQ: usize = 0xc000;

/// The saved state of a block device, as a mark keeps it.
pub type BlockState = <VirtioBlock as Persist<'static>>::State;

/// A guest driver issuing one request at a time on descriptor chain 0.
pub struct Driver<'a> {
    pub vq: VirtQueue<'a>,
    mem: &'a GuestMemoryMmap,
    /// Requests made available so far.
    pub issued: u16,
    /// `issued` at the mark: the queue's position a reset goes back to.
    marked: u16,
}

impl<'a> Driver<'a> {
    pub fn new(mem: &'a GuestMemoryMmap) -> Self {
        Driver {
            vq: VirtQueue::new(GuestAddress(0), mem, QSIZE),
            mem,
            issued: 0,
            marked: 0,
        }
    }

    /// Put a request on the queue without waiting for it. `data` is the
    /// data descriptor's length and whether the device writes it.
    fn submit_chain(&mut self, kind: u32, sector: u64, data: Option<(usize, bool)>) {
        self.mem.write_obj(kind, GuestAddress(HEADER)).unwrap();
        self.mem.write_obj(0u32, GuestAddress(HEADER + 4)).unwrap();
        self.mem
            .write_obj(sector, GuestAddress(HEADER + 8))
            .unwrap();
        self.mem.write_obj(0xffu8, GuestAddress(STATUS)).unwrap();
        match data {
            Some((len, device_writes)) => {
                assert!(len <= MAX_REQ);
                let flags = if device_writes {
                    VIRTQ_DESC_F_NEXT | VIRTQ_DESC_F_WRITE
                } else {
                    VIRTQ_DESC_F_NEXT
                };
                self.vq.dtable[0].set(HEADER, 16, VIRTQ_DESC_F_NEXT, 1);
                self.vq.dtable[1].set(DATA, len as u32, flags, 2);
                self.vq.dtable[2].set(STATUS, 1, VIRTQ_DESC_F_WRITE, 0);
            }
            None => {
                self.vq.dtable[0].set(HEADER, 16, VIRTQ_DESC_F_NEXT, 2);
                self.vq.dtable[2].set(STATUS, 1, VIRTQ_DESC_F_WRITE, 0);
            }
        }
        self.vq.avail.ring[usize::from(self.issued % QSIZE)].set(0);
        self.issued = self.issued.wrapping_add(1);
        self.vq.avail.idx.set(self.issued);
    }

    /// Put a read or a write on the queue without waiting for it.
    pub fn submit(&mut self, write: bool, offset: usize, len: usize) {
        assert!(offset.is_multiple_of(512) && len.is_multiple_of(512));
        let kind = if write {
            VIRTIO_BLK_T_OUT
        } else {
            VIRTIO_BLK_T_IN
        };
        self.submit_chain(kind, (offset / 512) as u64, Some((len, !write)));
    }

    /// Process the queue and wait for every request to complete
    /// successfully.
    fn complete(&mut self, block: &mut VirtioBlock) {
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

    pub fn write(&mut self, block: &mut VirtioBlock, offset: usize, data: &[u8]) {
        self.mem.write_slice(data, GuestAddress(DATA)).unwrap();
        self.submit(true, offset, data.len());
        self.complete(block);
    }

    pub fn read(&mut self, block: &mut VirtioBlock, offset: usize, len: usize) -> Vec<u8> {
        self.mem
            .write_slice(&vec![0x5a; len], GuestAddress(DATA))
            .unwrap();
        self.submit(false, offset, len);
        self.complete(block);
        let mut out = vec![0; len];
        self.mem.read_slice(&mut out, GuestAddress(DATA)).unwrap();
        out
    }

    /// Discard `len` bytes at `offset`: they read as zeros from then on.
    pub fn discard(&mut self, block: &mut VirtioBlock, offset: usize, len: usize) {
        assert!(offset.is_multiple_of(512) && len.is_multiple_of(512));
        // struct virtio_blk_discard_write_zeroes.
        self.mem
            .write_obj((offset / 512) as u64, GuestAddress(DATA))
            .unwrap();
        self.mem
            .write_obj((len / 512) as u32, GuestAddress(DATA + 8))
            .unwrap();
        self.mem.write_obj(0u32, GuestAddress(DATA + 12)).unwrap();
        self.submit_chain(VIRTIO_BLK_T_DISCARD, 0, Some((16, false)));
        self.complete(block);
    }

    pub fn flush(&mut self, block: &mut VirtioBlock) {
        self.submit_chain(VIRTIO_BLK_T_FLUSH, 0, None);
        self.complete(block);
    }

    /// The first `size` bytes of the drive, as the guest reads them.
    pub fn read_all(&mut self, block: &mut VirtioBlock, size: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(size);
        for offset in (0..size).step_by(MAX_REQ) {
            let len = (size - offset).min(MAX_REQ);
            out.extend(self.read(block, offset, len));
        }
        out
    }

    /// Remember the queue's position for the mark.
    pub fn mark(&mut self) {
        self.marked = self.issued;
    }

    /// A reset puts guest memory back, the driver's view of the queue
    /// included: back to its position at the mark.
    pub fn reset(&mut self) {
        self.issued = self.marked;
        self.vq.avail.idx.set(self.marked);
        self.vq.used.idx.set(self.marked);
    }
}

/// An activated drive over a new file holding `base`, of `base.len()`
/// bytes, with discard on the Sync engine.
pub fn active_drive(
    engine: FileEngineType,
    mem: &GuestMemoryMmap,
    driver: &Driver,
    base: &[u8],
    holes: bool,
) -> (TempFile, VirtioBlock) {
    let disk = TempFile::new().unwrap();
    disk.as_file().set_len(base.len() as u64).unwrap();
    // With `holes`, leave every other 4 KiB block of zeros unwritten, so
    // the file has holes for writing it out to keep.
    for (i, block) in base.chunks(4096).enumerate() {
        if !(holes && i % 2 == 1 && block.iter().all(|b| *b == 0)) {
            disk.as_file().write_all_at(block, i as u64 * 4096).unwrap();
        }
    }
    let mut config = default_config(disk.as_path().to_str().unwrap().to_string(), engine);
    // The Async engine does not support discard.
    config.discard = engine == FileEngineType::Sync;
    let mut block = VirtioBlock::new(config).unwrap();
    set_queue(&mut block, 0, driver.vq.create_queue());
    block.set_acked_features(block.avail_features());
    block.activate(mem.clone(), default_interrupt()).unwrap();
    (disk, block)
}

/// Mark `block`: keep its state and start its overlay.
pub fn mark(block: &mut VirtioBlock, driver: &mut Driver) -> BlockState {
    block.check_resettable().unwrap();
    let state = block.save();
    block.start_overlay().unwrap();
    driver.mark();
    state
}

/// Reset `block` to the mark `state`.
pub fn reset(block: &mut VirtioBlock, driver: &mut Driver, state: &BlockState) -> u64 {
    block.drain_for_reset().unwrap();
    block.reset_to_state(state, driver.mem).unwrap();
    let bytes = block.reset_overlay().unwrap();
    driver.reset();
    bytes
}

/// The first `size` bytes of `disk`'s file.
pub fn file_contents(disk: &TempFile, size: usize) -> Vec<u8> {
    let mut raw = vec![0; size];
    disk.as_file().read_exact_at(&mut raw, 0).unwrap();
    raw
}

/// Bytes of fuzz input, read as operations; zeros once it runs out.
struct Input<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Input<'_> {
    fn u8(&mut self) -> u8 {
        let b = self.data.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        b
    }

    fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }

    fn done(&self) -> bool {
        self.pos >= self.data.len()
    }

    /// A range of whole sectors within a drive of `sectors` sectors, of at
    /// most `max` bytes: (offset, length) in bytes.
    fn range(&mut self, sectors: usize, max: usize) -> (usize, usize) {
        let start = usize::from(self.u16()) % sectors;
        let most = (sectors - start).min(max / 512);
        let len = 1 + usize::from(self.u16()) % most;
        (start * 512, len * 512)
    }
}

/// At most this many operations per input.
const MAX_OPS: usize = 64;

/// Run the drive operations `data` encodes against a marked drive, and a
/// model of the disk alongside: every read, every written-out copy and,
/// at the end, the whole drive must match the model, and the backing file
/// must hold the drive as it was at the last mark.
///
/// The first bytes choose the engine, the drive's size (1 to 16 chunks
/// and up to 7 more sectors, so the last chunk may be short), its first
/// contents and whether its file has holes.
pub fn differential(data: &[u8]) {
    let mut input = Input { data, pos: 0 };
    let engine = if input.u8() & 1 == 0 {
        FileEngineType::Sync
    } else {
        FileEngineType::Async
    };
    let shape = input.u8();
    let size = (1 + usize::from(shape & 0xf)) * 4096 + usize::from(shape >> 4 & 7) * 512;
    let seed = input.u8();
    let holes = shape & 0x80 != 0;
    let sectors = size / 512;
    // Zero every other 4 KiB block when `holes`, so the file has holes.
    let mut model: Vec<u8> = (0..size)
        .map(|i| {
            if holes && i / 4096 % 2 == 1 {
                0
            } else {
                ((i * 31 + usize::from(seed) * 7) % 251) as u8
            }
        })
        .collect();

    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let (disk, mut block) = active_drive(engine, &mem, &driver, &model, holes);
    let mut state = mark(&mut block, &mut driver);
    let mut marked = model.clone();

    for _ in 0..MAX_OPS {
        if input.done() {
            break;
        }
        match input.u8() % 8 {
            0 | 1 => {
                let (offset, len) = input.range(sectors, MAX_REQ);
                let fill = input.u8();
                let data: Vec<u8> = (0..len).map(|i| fill.wrapping_add(i as u8)).collect();
                driver.write(&mut block, offset, &data);
                model[offset..offset + len].copy_from_slice(&data);
            }
            2 => {
                let (offset, len) = input.range(sectors, MAX_REQ);
                let got = driver.read(&mut block, offset, len);
                assert!(
                    got == model[offset..offset + len],
                    "read at {offset:#x}+{len:#x}"
                );
            }
            3 if engine == FileEngineType::Sync => {
                let (offset, len) = input.range(sectors, usize::MAX);
                driver.discard(&mut block, offset, len);
                model[offset..offset + len].fill(0);
            }
            // No discard on the Async engine: read the whole drive instead.
            3 => {
                assert!(driver.read_all(&mut block, size) == model, "drive differs");
            }
            4 => driver.flush(&mut block),
            5 => {
                // Optionally with a read still in flight on the Async
                // engine, which the reset must wait for and drop.
                if input.u8() & 1 == 1 {
                    let (offset, len) = input.range(sectors, MAX_REQ);
                    driver.submit(false, offset, len);
                    block.process_virtio_queues().unwrap();
                }
                reset(&mut block, &mut driver, &state);
                model.clone_from(&marked);
                assert_eq!(block.overlay_bytes(), Some(0));
            }
            6 => {
                // Mark again: the backing file takes the drive's contents.
                state = mark(&mut block, &mut driver);
                marked.clone_from(&model);
            }
            _ => {
                let out = TempFile::new().unwrap();
                block.write_out(out.as_path(), false).unwrap();
                assert!(
                    std::fs::read(out.as_path()).unwrap() == model,
                    "written-out drive differs"
                );
            }
        }
        assert!(
            file_contents(&disk, size) == marked,
            "backing file changed since the mark"
        );
    }
    assert!(driver.read_all(&mut block, size) == model, "drive differs");
}
