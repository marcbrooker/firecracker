// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The mark and the reset as transactions (R7), on a real KVM microVM with
//! two writable drives: a failed mark leaves no overlay and no mark, a
//! refused reset changes nothing, a reset that failed part way refuses to
//! resume, and a marked drive's path cannot change.
//!
//! The drives are activated directly, as the guest's virtio driver would
//! through the MMIO transport (there is no guest kernel), and these are
//! in-crate tests because `Vmm::device_manager` is private.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

use vmm_sys_util::tempdir::TempDir;

use crate::builder::build_microvm_for_boot;
use crate::devices::virtio::block::device::Block;
use crate::devices::virtio::block::virtio::test_utils::set_queue;
use crate::devices::virtio::device::VirtioDevice;
use crate::devices::virtio::generated::virtio_blk::{VIRTIO_BLK_S_OK, VIRTIO_BLK_T_OUT};
use crate::devices::virtio::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use crate::devices::virtio::test_utils::{VirtQueue, default_interrupt};
use crate::persist::{VmInfo, create_snapshot};
use crate::resources::VmResources;
use crate::seccomp::get_empty_filters;
use crate::test_utils::mock_resources::{MockBootSourceConfig, MockVmConfig, MockVmResources};
use crate::vmm_config::boot_source::BootSourceConfig;
use crate::vmm_config::drive::BlockDeviceConfig;
use crate::vmm_config::instance_info::InstanceInfo;
use crate::vmm_config::snapshot::{CreateSnapshotParams, MarkParams, ResetParams, SnapshotType};
use crate::vstate::memory::{Bytes, GuestAddress, GuestMemoryMmap};
use crate::{EventManager, FcExitCode, Vmm};

const DISK: u64 = 64 * 1024;
/// Guest memory used by the drives' queues and requests, inside the microVM's.
const BASE: u64 = crate::arch::DRAM_MEM_START + 0x10_0000;
const HEADER: u64 = BASE + 0x1000;
const STATUS: u64 = BASE + 0x3000;
const DATA: u64 = BASE + 0x4000;

struct Rig {
    vmm: Arc<Mutex<Vmm>>,
    dirs: [TempDir; 2],
    /// The queue of drive `a`, in `mem`.
    vq: &'static VirtQueue<'static>,
    mem: &'static GuestMemoryMmap,
    _event_manager: EventManager,
}

impl Rig {
    fn vmm(&self) -> MutexGuard<'_, Vmm> {
        self.vmm.lock().unwrap()
    }

    fn path(&self, id: &str) -> std::path::PathBuf {
        self.dirs[usize::from(id == "b")].as_path().join("disk.img")
    }

    /// Remove the directory of drive `b`: its overlay can no longer be
    /// created (the open backing file stays usable).
    fn break_b(&self) {
        std::fs::remove_file(self.path("b")).unwrap();
        std::fs::remove_dir(self.dirs[1].as_path()).unwrap();
    }

    /// `(drive id, overlay bytes)` of the writable drives, sorted.
    fn overlays(&self) -> Vec<(String, Option<u64>)> {
        let mut out = Vec::new();
        self.vmm()
            .device_manager
            .for_each_writable_drive(|id, block| {
                out.push((id.to_string(), block.overlay_bytes()));
                Ok(())
            })
            .unwrap();
        out.sort();
        out
    }

    /// The guest writes 4 KiB of `byte` at the start of drive `a`.
    fn write_a(&self, byte: u8) {
        let (mem, vq) = (self.mem, self.vq);
        mem.write_obj(VIRTIO_BLK_T_OUT, GuestAddress(HEADER))
            .unwrap();
        mem.write_obj(0u32, GuestAddress(HEADER + 4)).unwrap();
        mem.write_obj(0u64, GuestAddress(HEADER + 8)).unwrap();
        mem.write_obj(0xffu8, GuestAddress(STATUS)).unwrap();
        mem.write_slice(&[byte; 4096], GuestAddress(DATA)).unwrap();
        vq.dtable[0].set(HEADER, 16, VIRTQ_DESC_F_NEXT, 1);
        vq.dtable[1].set(DATA, 4096, VIRTQ_DESC_F_NEXT, 2);
        vq.dtable[2].set(STATUS, 1, VIRTQ_DESC_F_WRITE, 0);
        let idx = vq.avail.idx.get();
        vq.avail.ring[usize::from(idx)].set(0);
        vq.avail.idx.set(idx + 1);
        self.vmm()
            .device_manager
            .for_each_writable_drive(|id, block| {
                if id == "a" {
                    block.process_virtio_queues().unwrap();
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(vq.used.idx.get(), idx + 1, "write not completed");
        assert_eq!(
            u32::from(mem.read_obj::<u8>(GuestAddress(STATUS)).unwrap()),
            VIRTIO_BLK_S_OK
        );
    }
}

fn drive(id: &str, path: &std::path::Path) -> BlockDeviceConfig {
    BlockDeviceConfig {
        drive_id: id.to_string(),
        is_root_device: false,
        is_read_only: Some(false),
        path_on_host: Some(path.to_str().unwrap().to_string()),
        ..Default::default()
    }
}

/// A paused, dirty-tracking microVM with active writable drives `a` and `b`,
/// each in a directory of its own.
fn rig() -> Rig {
    rig_with(None)
}

/// As [`rig`], with drive `b` backed by the file `b_path` if given.
fn rig_with(b_path: Option<&str>) -> Rig {
    let dirs = [TempDir::new().unwrap(), TempDir::new().unwrap()];
    let mut event_manager = EventManager::new().unwrap();
    let boot_source: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    let mut resources: VmResources = MockVmResources::new()
        .with_boot_source(boot_source)
        .with_vm_config(MockVmConfig::new().with_dirty_page_tracking().into())
        .into();
    // In-crate tests get a default balloon, which cannot be reset.
    resources.balloon = crate::vmm_config::balloon::BalloonBuilder::new();
    for (id, dir) in [("a", &dirs[0]), ("b", &dirs[1])] {
        let mut path = dir.as_path().join("disk.img");
        std::fs::File::create(&path).unwrap().set_len(DISK).unwrap();
        if let (true, Some(b_path)) = (id == "b", b_path) {
            path = b_path.into();
        }
        resources.set_block_device(drive(id, &path)).unwrap();
    }
    let vmm = build_microvm_for_boot(
        &InstanceInfo::default(),
        &resources,
        &mut event_manager,
        &get_empty_filters(),
    )
    .unwrap();
    let vm_mem = vmm
        .lock()
        .unwrap()
        .vm
        .as_kvm()
        .unwrap()
        .guest_memory()
        .clone();
    let mem: &'static GuestMemoryMmap = Box::leak(Box::new(vm_mem));
    let vq: &'static VirtQueue<'static> =
        Box::leak(Box::new(VirtQueue::new(GuestAddress(BASE), mem, 16)));
    let vq_b: &'static VirtQueue<'static> = Box::leak(Box::new(VirtQueue::new(
        GuestAddress(BASE + 0x8000),
        mem,
        16,
    )));
    vmm.lock()
        .unwrap()
        .device_manager
        .for_each_writable_drive(|id, block| {
            set_queue(block, 0, if id == "a" { vq } else { vq_b }.create_queue());
            block.set_acked_features(block.avail_features());
            block.activate(mem.clone(), default_interrupt()).unwrap();
            Ok(())
        })
        .unwrap();
    vmm.lock().unwrap().resume_vm().unwrap();
    vmm.lock().unwrap().pause_vm().unwrap();
    Rig {
        vmm,
        dirs,
        vq,
        mem,
        _event_manager: event_manager,
    }
}

/// A first mark that fails on drive `b` leaves no mark and no overlay on
/// drive `a`, and no manual dirty-log protection.
#[test]
fn test_failed_first_mark_leaves_nothing() {
    let rig = rig();
    rig.break_b();
    let before = rig.overlays();
    assert_eq!(before, vec![("a".into(), None), ("b".into(), None)]);

    let hot = MarkParams {
        hot_pages: true,
        uffd_refetch: false,
    };
    let e = rig.vmm().mark_reset_point(&hot).unwrap_err();
    assert!(e.to_string().contains("overlay"), "{e}");
    let vmm = rig.vmm();
    assert!(vmm.reset_point.is_none());
    assert!(
        !vmm.vm
            .as_kvm()
            .unwrap()
            .common
            .manual_dirty_log
            .load(Ordering::Acquire),
        "a refused mark left manual dirty-log protection on"
    );
    drop(vmm);
    assert_eq!(rig.overlays(), before);
}

/// A re-mark that fails leaves no mark (R7) and no overlay it can end, and the writes
/// made since the first mark are in the backing file, which is what the
/// drive reads as.
#[test]
fn test_failed_remark_leaves_no_mark_or_overlay() {
    // Drive `b`'s file is a device whose sync fails, so a re-mark (which
    // writes its overlay into the file) fails, the first mark does not.
    let rig = rig_with(Some("/dev/full"));
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    rig.write_a(0xee);
    assert!(rig.vmm().reset_point.is_some());
    // `a` is re-marked first or second; either way it must end up plain.
    let e = rig
        .vmm()
        .mark_reset_point(&MarkParams::default())
        .unwrap_err();
    assert!(rig.vmm().reset_point.is_none());
    // `b` cannot be written out either (its file fails every sync), and the
    // error says so; the other drive is plain.
    assert!(e.to_string().contains("ending the overlays"), "{e}");
    assert_eq!(rig.overlays()[0], ("a".into(), None));
    let file = std::fs::read(rig.path("a")).unwrap();
    assert!(file[..4096].iter().all(|b| *b == 0xee), "write kept");
    let e = rig
        .vmm()
        .reset_to_mark(&ResetParams::default())
        .unwrap_err();
    assert!(e.to_string().contains("no reset point"), "{e}");
}

/// A refused mark that changed nothing keeps the earlier one.
#[test]
fn test_refused_mark_keeps_earlier_mark() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    rig.vmm().instance_info.state = crate::VmState::Running;
    rig.vmm()
        .mark_reset_point(&MarkParams::default())
        .unwrap_err();
    rig.vmm().instance_info.state = crate::VmState::Paused;
    assert!(rig.vmm().reset_point.is_some());
}

/// A snapshot asks the drives, not the mark, whether writes sit in an
/// overlay: with none named in `drive_outputs` it is refused.
#[test]
fn test_snapshot_refused_for_unsaved_overlay() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    rig.write_a(0xee);
    // Whatever way the mark got lost, the overlay is still there.
    rig.vmm().reset_point = None;
    let snap_dir = TempDir::new().unwrap();
    let params = CreateSnapshotParams {
        snapshot_type: SnapshotType::Full,
        snapshot_path: snap_dir.as_path().join("vmstate"),
        mem_file_path: snap_dir.as_path().join("mem"),
        sync_snapshot_files: false,
        drive_outputs: Vec::new(),
    };
    let mut vmm = rig.vmm();
    let vm_info = VmInfo::from(&*vmm);
    let e = create_snapshot(&mut vmm, &vm_info, &params).unwrap_err();
    assert!(e.to_string().contains("drive_outputs"), "{e}");
}

/// A marked drive's path cannot change: its overlay belongs to its file.
#[test]
fn test_patch_path_of_marked_drive_refused() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    let other = rig.path("a").with_file_name("other.img");
    std::fs::File::create(&other)
        .unwrap()
        .set_len(DISK)
        .unwrap();
    let e = rig
        .vmm()
        .update_block_device_path("a", other.to_str().unwrap().to_string())
        .unwrap_err();
    assert!(e.to_string().contains("marked"), "{e}");
    assert_eq!(rig.overlays()[0], ("a".into(), Some(0)));
}

/// A reset refused up front, because a drive was reset by the guest after
/// the mark, changes nothing: memory is not put back.
#[test]
fn test_refused_reset_changes_nothing() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    let addr = GuestAddress(crate::arch::DRAM_MEM_START + 0x20_0000 + 4093);
    let mem = rig.vmm().vm.as_kvm().unwrap().guest_memory().clone();
    mem.write_slice(&[0xa5; 16], addr).unwrap();
    rig.vmm()
        .device_manager
        .with_virtio_device("b", |block: &mut Block| {
            let Block::Virtio(b) = block else {
                panic!("virtio block")
            };
            assert!(b.reset(), "device reset");
        })
        .unwrap();
    let e = rig
        .vmm()
        .reset_to_mark(&ResetParams::default())
        .unwrap_err();
    assert!(e.to_string().contains("drive b"), "{e}");
    let mut bytes = [0u8; 16];
    mem.read_slice(&mut bytes, addr).unwrap();
    assert_eq!(bytes, [0xa5; 16], "a refused reset put memory back");
    // Nothing started, so the VM is not held back from running.
    assert!(!rig.vmm().reset_point.as_ref().unwrap().incomplete);
}

/// After a reset failed part way the VM is not resumed until a reset
/// succeeds.
#[test]
fn test_resume_refused_after_failed_reset() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    let bad = ResetParams {
        dirty_bitmap_path: Some("/nonexistent-dir/dirty.bitmap".into()),
        ..Default::default()
    };
    rig.vmm().reset_to_mark(&bad).unwrap_err();
    let e = rig.vmm().resume_vm().unwrap_err();
    assert!(e.to_string().contains("failed part way"), "{e}");
    assert_eq!(rig.vmm().instance_info.state, crate::VmState::Paused);
    // `resume_vm` with the reset is refused the same way while it fails.
    let bad_resume = ResetParams {
        resume_vm: true,
        ..bad
    };
    rig.vmm().reset_to_mark(&bad_resume).unwrap_err();
    assert_eq!(rig.vmm().instance_info.state, crate::VmState::Paused);

    rig.vmm().reset_to_mark(&ResetParams::default()).unwrap();
    rig.vmm().resume_vm().unwrap();
    rig.vmm().stop(FcExitCode::Ok);
}
