// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-place reset: put a running microVM back to a marked point without
//! a new process or a snapshot load.
//!
//! `mark` (VM paused) records the full machine state the way a snapshot
//! would (vCPUs, GIC, devices), keeps a copy of the guest pages it cannot
//! get back from the snapshot file or as zeros (see `pristine`), and reflinks
//! every writable drive. `reset` (VM paused) then:
//!
//! - copies back only the pages written since the mark, found from KVM's
//!   dirty log plus Firecracker's own dirty bits;
//! - copies back the drive ranges written since the mark from a reflink
//!   copy taken at the mark (or reflinks the whole file back when the
//!   drive changed in a way the write log does not cover);
//! - puts every virtio device's queues, features and transport registers
//!   back, drops RX buffers taken from the guest and frames waiting in the
//!   network backends, and closes every vsock connection;
//! - sets every vCPU's registers (timer counters included, so the guest
//!   clock goes back too) and the GIC state back.
//!
//! The KVM VM, its memslots, vCPU threads, irqfds and ioeventfds all stay,
//! which is where a restore spends its time. A reset can be repeated any
//! number of times from one mark.
//!
//! Limits: aarch64 only; dirty page tracking must be on; MMIO virtio-block
//! (Sync engine, one queue, no worker threads), virtio-net and vsock only; the
//! serial, RTC and GPIO devices keep their state, and so does VMGenID, so
//! the guest is not told it went back. After a reset the dirty tracking is
//! as it was at the mark, so a diff snapshot taken later is relative to the
//! snapshot the VM ran from at the mark. See `docs/snapshotting/in-place-reset.md`.

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;
use vm_memory::GuestMemoryBackend;

use crate::arch::host_page_size;
use crate::logger::info;
use crate::persist::{MicrovmState, VmInfo};
use crate::vmm_config::snapshot::{MarkParams, ResetParams};
use crate::vstate::memory::GuestMemoryExtension;
use crate::vstate::vcpu::VcpuState;
use crate::vstate::vm::KvmVm;
use crate::vstate::vm::{VmError, or_dirty_bitmap};
use crate::{DirtyBitmap, VmState, Vmm, VmmError};

mod pristine;
use pristine::{Pristine, Source, UffdMode};

/// `FICLONE` from linux/fs.h: `_IOW(0x94, 9, int)`.
const FICLONE: libc::c_ulong = 0x4004_9409;

/// What `mark` recorded.
#[derive(Debug)]
pub struct ResetPoint {
    state: MicrovmState,
    vcpus: Vec<Arc<VcpuState>>,
    /// Guest memory at the mark, one per region (see `pristine`). A reset
    /// adds the pages it first fetches from a userfaultfd handler.
    pristine: std::sync::Mutex<Vec<Pristine>>,
    /// Pages dirty (against the node the VM runs from) at the mark. Pending
    /// for the next diff snapshot again after every reset (`dirty_base`).
    base_dirty: DirtyBitmap,
    /// Writable drives: id and an unnamed reflink copy taken at the mark.
    disks: Vec<(String, File)>,
    /// With `hot_pages`: per region, one byte per page, bit `i` set if the
    /// page was written in the `i`-th last cycle. A page with any bit set is
    /// hot: it is left writable (no write-protect fault) and compared with
    /// its marked contents on every reset.
    hot: Option<std::sync::Mutex<Vec<Vec<u8>>>>,
}

/// What a reset did, returned by the API.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct ResetStats {
    /// Guest pages copied back.
    pub pages: u64,
    /// Network frames dropped from the backends.
    pub dropped_frames: u64,
    /// Vsock connections (and host sockets waiting to connect) closed.
    pub closed_vsock_connections: u64,
    /// vCPUs re-initialized because an arch timer interrupt was active.
    pub reinit_vcpus: u64,
    /// Time spent on guest memory, microseconds.
    pub memory_us: u64,
    /// Bytes of drive data copied back (whole-file reflinks not counted).
    pub disk_bytes: u64,
    /// Time spent on drives, microseconds.
    pub disks_us: u64,
    /// Time spent on devices, vCPUs and the interrupt controller, microseconds.
    pub machine_us: u64,
    /// With `hot_pages`: hot pages compared with their marked contents.
    pub compared: u64,
    /// With `hot_pages`: pages left writable for the next cycle.
    pub hot: u64,
    /// With `hot_pages`: written pages that were write-protected, each of
    /// which cost the guest a fault.
    pub faulted: u64,
    /// Pages handed back to the userfaultfd handler (`uffd_refetch`).
    pub refetched: u64,
}

fn err(msg: impl Into<String>) -> VmmError {
    VmmError::Reset(msg.into())
}

fn kvm_vm(vmm: &Vmm) -> Result<&Arc<KvmVm>, VmmError> {
    vmm.vm
        .as_kvm()
        .ok_or_else(|| VmmError::NotSupportedOnVmType(vmm.vm.type_name()))
}

fn ficlone(dst: &File, src: &File) -> std::io::Result<()> {
    // SAFETY: both fds are valid open files; the result is checked.
    let ret = unsafe { libc::ioctl(dst.as_raw_fd(), FICLONE as _, src.as_raw_fd()) };
    if ret < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Take every page written since the mark that a snapshot already took
/// from the dirty log, and keep counting from empty.
fn take_since_mark(kvm_vm: &KvmVm) -> DirtyBitmap {
    let mut since = kvm_vm
        .common
        .dirty_since_mark
        .lock()
        .expect("Poisoned lock");
    since.replace(DirtyBitmap::new()).unwrap_or_default()
}

/// Bit `p` of a bitmap word slice.
fn bit(words: &[u64], p: usize) -> bool {
    words.get(p / 64).is_some_and(|w| w >> (p % 64) & 1 == 1)
}

/// Copy back every page written since the mark; the dirty log is cleared,
/// which write-protects every page again.
fn reset_memory(
    kvm_vm: &KvmVm,
    rp: &ResetPoint,
    params: &ResetParams,
    stats: &mut ResetStats,
) -> Result<(), VmmError> {
    let page = host_page_size();
    let mut dirty = take_since_mark(kvm_vm);
    or_dirty_bitmap(&mut dirty, &kvm_vm.take_dirty_since_last()?);
    if let Some(path) = &params.dirty_bitmap_path {
        write_bitmap(path, &dirty).map_err(|e| err(format!("{}: {e}", path.display())))?;
    }
    let mut pristine = rp.pristine.lock().expect("Poisoned lock");
    for ((region, bits), src) in kvm_vm
        .guest_memory()
        .iter()
        .zip(&dirty)
        .zip(pristine.iter_mut())
    {
        for (i, (slot, plugged)) in region.slots().enumerate() {
            if !plugged {
                continue;
            }
            let words = &bits[region.slot_words(i)];
            let base = i * region.slot_size;
            let dst = slot.slice.ptr_guard_mut().as_ptr();
            let npages = slot.slice.len() / page;
            let mut p = 0;
            while p < npages {
                if !bit(words, p) {
                    p += 1;
                    continue;
                }
                let start = p;
                while p < npages && bit(words, p) {
                    p += 1;
                }
                let mut q = start;
                while q < p {
                    let (refetch, k) = match src.run(base / page + q, p - q) {
                        (Source::Refetch, k) => (true, k),
                        (source, k) => {
                            // SAFETY: pages `q..q + k` are within the slot;
                            // the guest is paused and device emulation is
                            // stopped.
                            unsafe { put_back(dst.add(q * page), k * page, &source) };
                            (false, k)
                        }
                    };
                    if refetch {
                        // SAFETY: as above.
                        unsafe { src.refetch(base / page + q, k, dst.add(q * page)) }
                            .map_err(|e| err(format!("refetching from the uffd handler: {e}")))?;
                        stats.refetched += k as u64;
                    }
                    q += k;
                }
                stats.pages += (p - start) as u64;
            }
        }
    }
    Ok(())
}

/// The hot-set reset (`MarkParams::hot_pages`). With KVM's manual dirty-log
/// protection on, a page's log bit stays set, and the page writable, until
/// the bit is cleared. Each reset:
///
/// - copies back every cold page written since the last reset (each took a
///   write-protect fault);
/// - compares every hot page with its marked contents and copies it back if
///   it differs (no fault was taken, so this is how writes are seen);
/// - records per page whether it was written, over the last 8 resets;
/// - write-protects again only the pages written in none of them.
fn reset_memory_hot(
    kvm_vm: &KvmVm,
    rp: &ResetPoint,
    hot: &mut [Vec<u8>],
    params: &ResetParams,
    stats: &mut ResetStats,
) -> Result<(), VmmError> {
    let page = host_page_size();
    let guest_memory = kvm_vm.guest_memory();
    // Pages that may have been written: Firecracker's own dirty bits, pages
    // a snapshot took from the log, and the log, read without clearing it.
    let mut cand = take_since_mark(kvm_vm);
    or_dirty_bitmap(&mut cand, &guest_memory.take_dirty());
    let mut logs: Vec<Vec<(u32, usize, Vec<u64>)>> = Vec::new();
    for region in guest_memory.iter() {
        let mut region_logs = Vec::new();
        for (i, (slot, plugged)) in region.slots().enumerate() {
            if plugged {
                region_logs.push((
                    slot.slot,
                    i,
                    kvm_vm.peek_dirty_log(slot.slot, slot.slice.len())?,
                ));
            }
        }
        logs.push(region_logs);
    }
    for ((region, region_logs), cand_r) in guest_memory.iter().zip(&logs).zip(cand.iter_mut()) {
        for (_, i, log) in region_logs {
            for (w, l) in cand_r[region.slot_words(*i)].iter_mut().zip(log) {
                *w |= l;
            }
        }
    }
    if let Some(path) = &params.dirty_bitmap_path {
        write_bitmap(path, &cand).map_err(|e| err(format!("{}: {e}", path.display())))?;
    }

    // Per slot: (slot, pages, bitmap of pages to write-protect again).
    let mut clears: Vec<(u32, usize, Vec<u64>)> = Vec::new();
    let mut any_logged: Option<(usize, usize)> = None;
    let mut pristine = rp.pristine.lock().expect("Poisoned lock");
    for (r, (region, region_logs)) in guest_memory.iter().zip(logs).enumerate() {
        let src = &mut pristine[r];
        let hist_r = &mut hot[r];
        for (slot_nr, i, mut log) in region_logs {
            let slot = region.mem_slot(slot_nr);
            let base = i * region.slot_size;
            let first_page = base / page;
            let npages = slot.slice.len() / page;
            let bits = &cand[r][region.slot_words(i)];
            let dst = slot.slice.ptr_guard_mut().as_ptr();
            if any_logged.is_none()
                && let Some(w) = log.iter().position(|w| *w != 0)
            {
                any_logged = Some((clears.len(), w * 64 + log[w].trailing_zeros() as usize));
            }
            for (w, log_w) in log.iter_mut().enumerate() {
                let first = w * 64;
                if first >= npages {
                    *log_w = 0;
                    continue;
                }
                let last = (first + 64).min(npages);
                let hist = &mut hist_r[first_page + first..first_page + last];
                if bits[w] == 0 && *log_w == 0 && hist.iter().all(|h| *h == 0) {
                    continue;
                }
                // `log` becomes the set of pages to write-protect again.
                let mut protect = 0u64;
                for (j, h) in hist.iter_mut().enumerate() {
                    let b = 1u64 << j;
                    let mut written = false;
                    let pg = first_page + first + j;
                    if bits[w] & b != 0 {
                        let off = (first + j) * page;
                        if src.page(pg).is_none() {
                            // Not known yet: the handler has it. Fetch it
                            // from the handler once, which also puts it back.
                            // SAFETY: page `pg` is within the slot at `off`;
                            // the guest is paused.
                            unsafe { src.refetch(pg, 1, dst.add(off)) }.map_err(|e| {
                                err(format!("refetching from the uffd handler: {e}"))
                            })?;
                            stats.refetched += 1;
                            written = true;
                        } else {
                            // SAFETY: `off + page` is within the slot; the
                            // guest is paused.
                            let cur = unsafe { std::slice::from_raw_parts(dst.add(off), page) };
                            let old = src.page(pg).unwrap();
                            if *h != 0 {
                                stats.compared += 1;
                                written = cur != old;
                            } else {
                                written = true;
                                stats.faulted += 1;
                            }
                            if written {
                                let (source, _) = src.run(pg, 1);
                                // SAFETY: as above.
                                unsafe { put_back(dst.add(off), page, &source) };
                            }
                        }
                        if written {
                            stats.pages += 1;
                        }
                    }
                    *h = (*h << 1) | u8::from(written);
                    if *h != 0 {
                        stats.hot += 1;
                    } else if *log_w & b != 0 {
                        protect |= b;
                    }
                }
                *log_w = protect;
            }
            clears.push((slot_nr, npages, log));
        }
    }
    // KVM flushes the VM's TLBs, stage 1 included, only when a clear
    // write-protects at least one page. The guest's page tables are back at
    // the mark, so translations cached from the cycle just run are stale and
    // must go: if the guest wrote anything, the clear write-protects at least
    // one page. (The plain reset always does.)
    if let Some((i, p)) = any_logged
        && clears.iter().all(|(_, _, b)| b.iter().all(|w| *w == 0))
    {
        clears[i].2[p / 64] |= 1 << (p % 64);
    }
    for (slot, npages, mut bits) in clears {
        if bits.iter().any(|w| *w != 0) {
            kvm_vm
                .clear_dirty_log(slot, &mut bits, npages)
                .map_err(VmError::GetDirtyLog)?;
        }
    }
    Ok(())
}

/// Put `len` bytes of guest memory at `dst` back from `source`.
///
/// # Safety
///
/// `dst..dst + len` must be page-aligned guest memory, not otherwise in use
/// (the guest paused, device emulation stopped), and a `Bytes` source must
/// hold `len` bytes. `Refetch` sources go through `Pristine::refetch`.
unsafe fn put_back(dst: *mut u8, len: usize, source: &Source<'_>) {
    match source {
        // SAFETY: the caller's contract.
        Source::Bytes(bytes) => unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, len) },
        // SAFETY: the caller's contract.
        Source::Zero => unsafe { std::ptr::write_bytes(dst, 0, len) },
        Source::Refetch => unreachable!("refetched pages are fetched, not put back"),
    }
}

/// Write `bitmap` as documented on [`ResetParams::dirty_bitmap_path`].
fn write_bitmap(path: &Path, bitmap: &DirtyBitmap) -> std::io::Result<()> {
    let mut out = Vec::new();
    for (region, words) in bitmap.iter().enumerate() {
        out.extend_from_slice(&u32::try_from(region).unwrap_or(u32::MAX).to_le_bytes());
        out.extend_from_slice(&u32::try_from(words.len()).unwrap_or(u32::MAX).to_le_bytes());
        for w in words {
            out.extend_from_slice(&w.to_le_bytes());
        }
    }
    std::fs::write(path, out)
}

/// Copy `len` bytes at `offset` from `src` to `dst`.
fn copy_range(src: &File, dst: &File, offset: u64, len: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; usize::try_from(len).unwrap_or(usize::MAX).min(1 << 20)];
    let (mut done, total) = (0u64, len);
    while done < total {
        let n = usize::try_from((total - done).min(buf.len() as u64)).unwrap();
        src.read_exact_at(&mut buf[..n], offset + done)?;
        dst.write_all_at(&buf[..n], offset + done)?;
        done += n as u64;
    }
    Ok(())
}

/// An unnamed file in `dir` holding a reflink copy of `src`.
fn clone_aside(dir: &Path, src: &File) -> std::io::Result<File> {
    let cdir = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: `cdir` is a valid C string; the result is checked.
    let fd = unsafe {
        libc::open(
            cdir.as_ptr(),
            libc::O_TMPFILE | libc::O_RDWR | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` was just opened and nothing else owns it.
    let file = unsafe { File::from_raw_fd(fd) };
    ficlone(&file, src)?;
    Ok(file)
}

impl Vmm {
    /// Mark the current, paused state as the in-place reset point,
    /// replacing any earlier one.
    pub fn mark_reset_point(&mut self, params: &MarkParams) -> Result<(), VmmError> {
        if cfg!(not(target_arch = "aarch64")) {
            return Err(err("in-place reset is only implemented on aarch64"));
        }
        if self.instance_info.state != VmState::Paused {
            return Err(err("the VM must be paused"));
        }
        self.device_manager.check_resettable().map_err(err)?;
        self.reset_point = None;

        let vm_info = VmInfo::from(&*self);
        let mut state = self
            .save_state(&vm_info)
            .map_err(|e| err(format!("saving state: {e}")))?;
        let vcpus = std::mem::take(&mut state.vcpu_states)
            .into_iter()
            .map(Arc::new)
            .collect();

        let mut disks = Vec::new();
        self.device_manager
            .for_each_writable_drive(|id, block| {
                let file = block
                    .backing_file()
                    .ok_or_else(|| format!("drive {id} is not active"))?;
                // The copy must be on the drive's filesystem; the configured
                // path may be relative, so ask the kernel where the file is.
                let real = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
                    .map_err(|e| format!("drive {id}: {e}"))?;
                let dir = real.parent().unwrap_or_else(|| Path::new("/"));
                let copy =
                    clone_aside(dir, file).map_err(|e| format!("drive {id}: reflink: {e}"))?;
                disks.push((id.to_string(), copy));
                block.start_write_log();
                Ok(())
            })
            .map_err(err)?;

        let kvm_vm = kvm_vm(self)?.clone();
        if !kvm_vm.tracks_dirty_pages() {
            return Err(err(
                "in-place reset needs dirty page tracking (track_dirty_pages)",
            ));
        }
        if params.hot_pages {
            kvm_vm.enable_manual_dirty_log()?;
        }
        let uffd = match (kvm_vm.common.uffd.is_some(), params.uffd_refetch) {
            (false, _) => UffdMode::None,
            (true, false) => UffdMode::CopyAll,
            (true, true) => UffdMode::Refetch,
        };
        let mut pristine = Vec::new();
        let mut hot = Vec::new();
        let (mut copied, mut total) = (0usize, 0usize);
        for region in kvm_vm.guest_memory().iter() {
            let region_pristine = Pristine::capture(region, uffd);
            copied += region_pristine.copied_pages();
            total += region_pristine.pages();
            hot.push(vec![0u8; region_pristine.pages()]);
            pristine.push(region_pristine);
        }
        info!("in-place reset mark: copied {copied} of {total} guest pages");

        // Pages dirty against the snapshot the VM runs from stay visible to
        // later snapshots; from here on, count pages written since the mark.
        kvm_vm
            .common
            .dirty_since_mark
            .lock()
            .expect("Poisoned lock")
            .take();
        let base_dirty = kvm_vm.take_dirty_bitmap()?;
        *kvm_vm.common.dirty_base.lock().expect("Poisoned lock") = Some(base_dirty.clone());
        *kvm_vm
            .common
            .dirty_since_mark
            .lock()
            .expect("Poisoned lock") = Some(DirtyBitmap::new());

        self.reset_point = Some(Box::new(ResetPoint {
            state,
            vcpus,
            pristine: std::sync::Mutex::new(pristine),
            base_dirty,
            disks,
            hot: params.hot_pages.then(|| std::sync::Mutex::new(hot)),
        }));
        Ok(())
    }

    /// Put the VM back to the reset point. It must be paused, and stays
    /// paused, unless `params.resume_vm` is set: then a running VM is paused
    /// first, and the VM is resumed after a successful reset.
    pub fn reset_to_mark(&mut self, params: &ResetParams) -> Result<ResetStats, VmmError> {
        if params.resume_vm && self.instance_info.state == VmState::Running {
            if self.reset_point.is_none() {
                return Err(err("no reset point is marked"));
            }
            self.pause_vm()?;
        }
        let stats = self.reset_paused(params)?;
        if params.resume_vm {
            self.resume_vm()?;
        }
        Ok(stats)
    }

    fn reset_paused(&mut self, params: &ResetParams) -> Result<ResetStats, VmmError> {
        if self.instance_info.state != VmState::Paused {
            return Err(err("the VM must be paused"));
        }
        let rp = self
            .reset_point
            .as_ref()
            .ok_or_else(|| err("no reset point is marked"))?;
        let kvm_vm = kvm_vm(self)?.clone();
        let mut stats = ResetStats::default();
        // Memory. Device writes to queue rings are reported to the dirty
        // bitmap only when committed.
        let t0 = Instant::now();
        self.device_manager.commit_dirty();
        if let Some(hot) = &rp.hot {
            let mut hot = hot.lock().expect("Poisoned lock");
            reset_memory_hot(&kvm_vm, rp, &mut hot, params, &mut stats)?;
        } else {
            reset_memory(&kvm_vm, rp, params, &mut stats)?;
        }
        *kvm_vm.common.dirty_base.lock().expect("Poisoned lock") = Some(rp.base_dirty.clone());
        stats.memory_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);

        // Drives.
        let t1 = Instant::now();
        let copies: HashMap<&str, &File> =
            rp.disks.iter().map(|(id, f)| (id.as_str(), f)).collect();
        let mut disk_bytes = 0u64;
        self.device_manager
            .for_each_writable_drive(|id, block| {
                let copy = copies
                    .get(id)
                    .ok_or_else(|| format!("drive {id} was not marked"))?;
                let log = block.take_write_log();
                let file = block
                    .backing_file()
                    .ok_or_else(|| format!("drive {id} is not active"))?;
                match log {
                    Some(log) if !log.whole => {
                        for (offset, len) in log.ranges {
                            copy_range(copy, file, offset, len)
                                .map_err(|e| format!("drive {id}: copy back: {e}"))?;
                            disk_bytes += len;
                        }
                    }
                    _ => {
                        ficlone(file, copy).map_err(|e| format!("drive {id}: reflink back: {e}"))?
                    }
                }
                Ok(())
            })
            .map_err(err)?;
        stats.disk_bytes = disk_bytes;
        stats.disks_us = u64::try_from(t1.elapsed().as_micros()).unwrap_or(u64::MAX);

        // Devices, vCPUs, interrupt controller.
        let t2 = Instant::now();
        let (frames, conns) = self
            .device_manager
            .reset_virtio_to(&rp.state.device_states, kvm_vm.guest_memory())
            .map_err(err)?;
        stats.dropped_frames = frames as u64;
        stats.closed_vsock_connections = conns as u64;
        #[cfg(target_arch = "aarch64")]
        let mpidrs: Vec<u64> = rp.vcpus.iter().map(|v| v.mpidr).collect();
        // A vCPU paused while its guest handled an arch timer interrupt
        // must be re-initialized: nothing else ends that interrupt.
        #[cfg(target_arch = "aarch64")]
        let reinit = kvm_vm
            .get_irqchip()
            .timer_active(&mpidrs)
            .map_err(|e| err(format!("GIC: {e}")))?;
        #[cfg(target_arch = "x86_64")]
        let reinit = vec![false; rp.vcpus.len()];
        stats.reinit_vcpus = reinit.iter().filter(|r| **r).count() as u64;
        kvm_vm.reset_vcpus(&rp.vcpus, &reinit)?;
        #[cfg(target_arch = "aarch64")]
        {
            kvm_vm
                .get_irqchip()
                .reset_device(&mpidrs, &rp.state.vm_state.gic)
                .map_err(|e| err(format!("GIC: {e}")))?;
        }
        stats.machine_us = u64::try_from(t2.elapsed().as_micros()).unwrap_or(u64::MAX);
        Ok(stats)
    }
}
