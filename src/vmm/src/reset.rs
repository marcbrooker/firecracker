// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-place reset: put a running microVM back to a marked point without
//! a new process or a snapshot load.
//!
//! `mark` (VM paused) records the full machine state the way a snapshot
//! would (vCPUs, GIC, devices), keeps a copy of the guest pages it cannot
//! get back from the snapshot file or as zeros (see `pristine`), and from
//! then on sends every writable drive's writes to an overlay, leaving its
//! backing file as it was at the mark (see `io::overlay` in virtio-block).
//! `reset` (VM paused) then:
//!
//! - copies back only the pages written since the mark, found from KVM's
//!   dirty log plus Firecracker's own dirty bits;
//! - drops each drive's overlay, so the drive reads as its backing file
//!   again (clearing a bitmap: no data is copied);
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
//! (raw, Sync or Async engine, one queue, no worker threads), virtio-net and vsock only; the
//! serial, RTC and GPIO devices keep their state, and so does VMGenID, so
//! the guest is not told it went back. After a reset the dirty tracking is
//! as it was at the mark, so a diff snapshot taken later is relative to the
//! snapshot the VM ran from at the mark. See `docs/snapshotting/in-place-reset.md`.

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
#[cfg(test)]
mod tests;
use pristine::{Pristine, Source, UffdMode};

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
    /// Writable drives, by id: each has an overlay since the mark.
    disks: Vec<String>,
    /// With `hot_pages`: per region, one byte per page, bit `i` set if the
    /// page was written in the `i`-th last cycle. A page with any bit set is
    /// hot: it is left writable (no write-protect fault) and compared with
    /// its marked contents on every reset.
    hot: Option<std::sync::Mutex<Vec<Vec<u8>>>>,
    /// A reset failed part way: the microVM is partly reset and must not be
    /// resumed until a reset succeeds or it is marked again (R7).
    pub(crate) incomplete: bool,
}

impl ResetPoint {
    /// Whether the drive `id` is marked (has an overlay since the mark).
    pub fn has_drive(&self, id: &str) -> bool {
        self.disks.iter().any(|d| d == id)
    }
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
    /// Bytes of drive data written since the mark and dropped (whole
    /// 4 KiB chunks).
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

fn refetch_err(e: std::io::Error) -> VmmError {
    err(format!("refetching from the uffd handler: {e}"))
}

fn kvm_vm(vmm: &Vmm) -> Result<&Arc<KvmVm>, VmmError> {
    vmm.vm
        .as_kvm()
        .ok_or_else(|| VmmError::NotSupportedOnVmType(vmm.vm.type_name()))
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

/// Give back pages [`take_since_mark`] took, for a reset that failed before
/// it put them back: a retried reset must see them again.
fn restore_since_mark(kvm_vm: &KvmVm, taken: &DirtyBitmap) {
    let mut since = kvm_vm
        .common
        .dirty_since_mark
        .lock()
        .expect("Poisoned lock");
    or_dirty_bitmap(since.get_or_insert_with(DirtyBitmap::new), taken);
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
    let mut dirty = take_since_mark(kvm_vm);
    let result = kvm_vm
        .take_dirty_since_last()
        .map_err(VmmError::from)
        .and_then(|log| {
            or_dirty_bitmap(&mut dirty, &log);
            reset_memory_from(kvm_vm, rp, params, stats, &dirty)
        });
    if result.is_err() {
        // What was taken goes back, so a retried reset sees the pages.
        restore_since_mark(kvm_vm, &dirty);
    }
    result
}

/// [`reset_memory`] for the pages in `dirty`.
fn reset_memory_from(
    kvm_vm: &KvmVm,
    rp: &ResetPoint,
    params: &ResetParams,
    stats: &mut ResetStats,
    dirty: &DirtyBitmap,
) -> Result<(), VmmError> {
    let page = host_page_size();
    if let Some(path) = &params.dirty_bitmap_path {
        write_bitmap(path, dirty).map_err(|e| err(format!("{}: {e}", path.display())))?;
    }
    let mut pristine = rp.pristine.lock().expect("Poisoned lock");
    for ((region, bits), src) in kvm_vm
        .guest_memory()
        .iter()
        .zip(dirty)
        .zip(pristine.iter_mut())
    {
        for (i, (slot, plugged)) in region.slots().enumerate() {
            if !plugged {
                continue;
            }
            let words = &bits[region.slot_words(i)];
            let dst = slot.slice.ptr_guard_mut().as_ptr();
            // SAFETY: `dst` is the slot's memory, `slot.slice.len()` bytes,
            // page `i * slot_size / page` of the region; the guest is paused
            // and device emulation is stopped.
            unsafe {
                reset_slot(
                    dst,
                    slot.slice.len() / page,
                    i * region.slot_size / page,
                    words,
                    src,
                    stats,
                )
            }?;
        }
    }
    Ok(())
}

/// One memory slot of [`reset_memory_hot`]. `bits` (one per page of the
/// slot) are the pages that may have been written; `log` is the slot's
/// dirty log, read without clearing, and becomes the pages to write-protect
/// again; `hist` holds the slot's pages' write history; the slot starts at
/// page `first` of `src`'s region.
///
/// # Safety
///
/// `dst` must be page-aligned memory of `npages` pages, the slot's, not
/// otherwise in use (the guest paused, device emulation stopped).
#[allow(clippy::too_many_arguments)]
unsafe fn reset_slot_hot(
    dst: *mut u8,
    npages: usize,
    first: usize,
    bits: &[u64],
    log: &mut [u64],
    hist: &mut [u8],
    src: &mut Pristine,
    stats: &mut ResetStats,
) -> Result<(), VmmError> {
    let page = host_page_size();
    assert_eq!(hist.len(), npages);
    for (w, log_w) in log.iter_mut().enumerate() {
        let lo = w * 64;
        if lo >= npages {
            *log_w = 0;
            continue;
        }
        let hi = (lo + 64).min(npages);
        let bits_w = bits.get(w).copied().unwrap_or(0);
        let hist = &mut hist[lo..hi];
        if bits_w == 0 && *log_w == 0 && hist.iter().all(|h| *h == 0) {
            continue;
        }
        // `log` becomes the set of pages to write-protect again.
        let mut protect = 0u64;
        for (j, h) in hist.iter_mut().enumerate() {
            let b = 1u64 << j;
            let mut written = false;
            let pg = first + lo + j;
            if bits_w & b != 0 {
                let off = (lo + j) * page;
                if src.page(pg).is_none() {
                    // Not known yet: the handler has it. Fetch it from the
                    // handler once, which also puts it back.
                    // SAFETY: page `lo + j` is within the slot, at `off`; the
                    // caller's contract.
                    unsafe { src.refetch(pg, 1, dst.add(off)) }.map_err(refetch_err)?;
                    stats.refetched += 1;
                    written = true;
                } else {
                    // SAFETY: as above.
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
    Ok(())
}

/// Put back the pages of one memory slot whose bit is set in `words`
/// (bit `p`: page `p` of the slot), from `src`, the slot's region at the
/// mark, in which the slot starts at page `first`.
///
/// # Safety
///
/// `dst` must be page-aligned memory of `npages` pages, the slot's, not
/// otherwise in use (the guest paused, device emulation stopped).
unsafe fn reset_slot(
    dst: *mut u8,
    npages: usize,
    first: usize,
    words: &[u64],
    src: &mut Pristine,
    stats: &mut ResetStats,
) -> Result<(), VmmError> {
    let page = host_page_size();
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
            let (refetch, k) = match src.run(first + q, p - q) {
                (Source::Refetch, k) => (true, k),
                (source, k) => {
                    // SAFETY: `run` returns at most `p - q` pages, so pages
                    // `q..q + k` are within the slot; the caller's contract.
                    unsafe { put_back(dst.add(q * page), k * page, &source) };
                    (false, k)
                }
            };
            if refetch {
                // SAFETY: as above.
                unsafe { src.refetch(first + q, k, dst.add(q * page)) }.map_err(refetch_err)?;
                stats.refetched += k as u64;
            }
            q += k;
        }
        stats.pages += (p - start) as u64;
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
    // Pages that may have been written: Firecracker's own dirty bits, pages
    // a snapshot took from the log, and the log, read without clearing it.
    let mut cand = take_since_mark(kvm_vm);
    or_dirty_bitmap(&mut cand, &kvm_vm.guest_memory().take_dirty());
    let result = reset_memory_hot_from(kvm_vm, rp, hot, params, stats, &mut cand);
    if result.is_err() {
        // What was taken goes back (the log's pages with it, which only
        // costs a comparison), so a retried reset sees the pages.
        restore_since_mark(kvm_vm, &cand);
    }
    result
}

/// [`reset_memory_hot`] for the candidate pages `cand`, to which the dirty
/// log is added.
fn reset_memory_hot_from(
    kvm_vm: &KvmVm,
    rp: &ResetPoint,
    hot: &mut [Vec<u8>],
    params: &ResetParams,
    stats: &mut ResetStats,
    cand: &mut DirtyBitmap,
) -> Result<(), VmmError> {
    let page = host_page_size();
    let guest_memory = kvm_vm.guest_memory();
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
        write_bitmap(path, cand).map_err(|e| err(format!("{}: {e}", path.display())))?;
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
            // SAFETY: `dst` is the slot's memory, `npages` pages; the guest
            // is paused and device emulation is stopped.
            unsafe {
                reset_slot_hot(
                    dst,
                    npages,
                    first_page,
                    bits,
                    &mut log,
                    &mut hist_r[first_page..first_page + npages],
                    src,
                    stats,
                )
            }?;
            clears.push((slot_nr, npages, log));
        }
    }
    force_tlb_flush(&mut clears, any_logged);
    for (slot, npages, mut bits) in clears {
        if bits.iter().any(|w| *w != 0) {
            kvm_vm
                .clear_dirty_log(slot, &mut bits, npages)
                .map_err(VmError::GetDirtyLog)?;
        }
    }
    Ok(())
}

/// KVM flushes the VM's TLBs, stage 1 included, only when a clear
/// write-protects at least one page. The guest's page tables are back at
/// the mark, so translations cached from the cycle just run are stale and
/// must go: if the guest wrote anything (`any_logged`: the entry of
/// `clears` and the page of its first logged write), the clear
/// write-protects at least one page. (The plain reset always does.)
fn force_tlb_flush(clears: &mut [(u32, usize, Vec<u64>)], any_logged: Option<(usize, usize)>) {
    if let Some((i, p)) = any_logged
        && clears.iter().all(|(_, _, b)| b.iter().all(|w| *w == 0))
    {
        clears[i].2[p / 64] |= 1 << (p % 64);
    }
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
        // Every check before anything changes, so a refused mark leaves the
        // microVM as it was (drives not yet overlaid, an earlier mark kept).
        let kvm_vm = kvm_vm(self)?.clone();
        if !kvm_vm.tracks_dirty_pages() {
            return Err(err(
                "in-place reset needs dirty page tracking (track_dirty_pages)",
            ));
        }
        // Saving the state changes nothing, so it goes first: if it fails,
        // the microVM and an earlier mark are as they were.
        let vm_info = VmInfo::from(&*self);
        let mut state = self
            .save_state(&vm_info)
            .map_err(|e| err(format!("saving state: {e}")))?;
        let vcpus = std::mem::take(&mut state.vcpu_states)
            .into_iter()
            .map(Arc::new)
            .collect();

        // From here the earlier mark is gone: re-marking writes a drive's
        // overlay into its backing file. Each writable drive's backing file
        // stays as it is now, and writes go to an overlay (`io::overlay`).
        // A step failing from here on ends the overlays again, so a failed
        // mark leaves no mark and no overlay (R7).
        self.reset_point = None;
        let mut disks = Vec::new();
        let started = self
            .device_manager
            .for_each_writable_drive(|id, block| {
                block.start_overlay()?;
                disks.push(id.to_string());
                Ok(())
            })
            .map_err(err);
        if let Err(e) = started.and_then(|()| {
            if params.hot_pages {
                kvm_vm.enable_manual_dirty_log()?;
            }
            Ok(())
        }) {
            return Err(self.end_overlays(e));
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
        let base_dirty = match kvm_vm.take_dirty_bitmap() {
            Ok(base_dirty) => base_dirty,
            Err(e) => return Err(self.end_overlays(e.into())),
        };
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
            incomplete: false,
        }));
        Ok(())
    }

    /// A mark failed with `cause`: write every drive's overlay into its
    /// backing file and drop it. Returns `cause`, with the drives that could
    /// not be ended named.
    fn end_overlays(&mut self, cause: VmmError) -> VmmError {
        let mut failed = Vec::new();
        let _ = self.device_manager.for_each_writable_drive(|_, block| {
            if let Err(e) = block.end_overlay() {
                failed.push(e);
            }
            Ok(())
        });
        if failed.is_empty() {
            cause
        } else {
            err(format!(
                "{cause}; ending the overlays: {}",
                failed.join("; ")
            ))
        }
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

    /// What can be decided without touching anything, before a reset starts
    /// (R7: a refused reset changes nothing): every drive and device is as
    /// the mark left it.
    fn check_reset_ready(&self, rp: &ResetPoint) -> Result<(), String> {
        self.device_manager.check_resettable()?;
        self.device_manager
            .check_reset_virtio_to(&rp.state.device_states)?;
        self.device_manager.for_each_writable_drive(|id, block| {
            if !rp.disks.iter().any(|d| d == id) {
                return Err(format!("drive {id} was not marked"));
            }
            if block.overlay_bytes().is_none() {
                return Err(format!("drive {id} has no overlay"));
            }
            Ok(())
        })
    }

    fn reset_paused(&mut self, params: &ResetParams) -> Result<ResetStats, VmmError> {
        if self.instance_info.state != VmState::Paused {
            return Err(err("the VM must be paused"));
        }
        let rp = self
            .reset_point
            .as_ref()
            .ok_or_else(|| err("no reset point is marked"))?;
        self.check_reset_ready(rp).map_err(err)?;
        // From here the reset changes the microVM; until it has succeeded
        // the microVM is partly reset and must not be resumed (R7).
        if let Some(rp) = self.reset_point.as_mut() {
            rp.incomplete = true;
        }
        let stats = self.reset_apply(params)?;
        if let Some(rp) = self.reset_point.as_mut() {
            rp.incomplete = false;
        }
        Ok(stats)
    }

    fn reset_apply(&mut self, params: &ResetParams) -> Result<ResetStats, VmmError> {
        let rp = self
            .reset_point
            .as_ref()
            .ok_or_else(|| err("no reset point is marked"))?;
        let kvm_vm = kvm_vm(self)?.clone();
        let mut stats = ResetStats::default();
        // Drive I/O still in flight (Async engine) would complete into the
        // memory and queues being put back: wait for it and drop it first.
        let t0 = Instant::now();
        self.device_manager
            .for_each_drive(|_, block| block.drain_for_reset())
            .map_err(err)?;
        // Memory. Device writes to queue rings are reported to the dirty
        // bitmap only when committed.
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
        let mut disk_bytes = 0u64;
        self.device_manager
            .for_each_writable_drive(|id, block| {
                if !rp.disks.iter().any(|d| d == id) {
                    return Err(format!("drive {id} was not marked"));
                }
                disk_bytes += block.reset_overlay()?;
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

#[cfg(kani)]
#[allow(dead_code)] // Avoid warning when using stubs.
mod verification {
    use super::pristine::verification::{
        any_memory, any_pristine, page_size, refetch_model, run_model, word,
    };
    use super::*;
    use crate::utils::sys;

    /// `refetch_err` without formatting the error, which CBMC cannot do in
    /// reasonable time.
    fn refetch_err_stub(_e: std::io::Error) -> VmmError {
        std::mem::forget(_e);
        VmmError::Reset(String::new())
    }

    /// `put_back` writes exactly `len` bytes, the source's.
    #[kani::proof]
    #[kani::unwind(17)]
    fn verify_put_back() {
        let mut dst: [u8; 16] = kani::any();
        let before = dst;
        let bytes: [u8; 16] = kani::any();
        let len: usize = kani::any_where(|l| *l <= 16);
        let zero: bool = kani::any();
        let source = if zero {
            Source::Zero
        } else {
            Source::Bytes(&bytes[..len])
        };
        // SAFETY: `dst` holds `len` bytes, as does a `Bytes` source.
        unsafe { put_back(dst.as_mut_ptr(), len, &source) };
        for i in 0..16 {
            let want = match (i < len, zero) {
                (false, _) => before[i],
                (true, true) => 0,
                (true, false) => bytes[i],
            };
            assert_eq!(dst[i], want);
        }
        kani::cover!(len == 16 && !zero, "copies all");
    }

    /// The plain reset of one slot writes only the slot, puts back every
    /// page whose bit is set as it was at the mark, and leaves the others.
    #[kani::proof]
    #[kani::stub(refetch_err, refetch_err_stub)]
    #[kani::stub(Pristine::refetch, refetch_model)]
    #[kani::stub(Pristine::run, run_model)]
    #[kani::unwind(3)]
    #[kani::stub(crate::arch::host_page_size, page_size)]
    #[kani::stub(sys::madvise_dontneed, sys::stubs::madvise_dontneed)]
    #[kani::stub(sys::munmap, sys::stubs::munmap)]
    fn verify_reset_slot() {
        const N: usize = 2;
        let mut src = any_pristine(N);
        let first: usize = kani::any_where(|f| *f < N);
        let npages: usize = kani::any_where(|n| *n >= 1 && *n <= N - first);
        // Always `N` pages: memory of a symbolic length makes CBMC's problem
        // far too large. The slot is the first `npages`.
        let mut mem = any_memory(N);
        let before = mem.clone();
        let words: [u64; 1] = kani::any();
        let mut stats = ResetStats::default();
        // SAFETY: `mem` is `npages` aligned pages that nothing else uses.
        let res = unsafe {
            reset_slot(
                mem.as_mut_ptr().cast(),
                npages,
                first,
                &words,
                &mut src,
                &mut stats,
            )
        };
        for q in npages..N {
            assert_eq!(mem[q], before[q]);
        }
        if res.is_ok() {
            let mut set = 0;
            for q in 0..npages {
                if bit(&words, q) {
                    set += 1;
                    assert_eq!(word(src.page(first + q).unwrap()), mem[q]);
                } else {
                    assert_eq!(mem[q], before[q]);
                }
            }
            assert_eq!(stats.pages, set);
        }
        kani::cover!(res.is_ok() && stats.refetched > 0, "refetches");
        kani::cover!(res.is_ok() && stats.pages > 1, "puts back a run");
        // Dropping a `VmmError` is too large for CBMC.
        std::mem::forget(res);
    }

    /// The hot-set reset of one slot writes only the slot, leaves every
    /// page whose bit is set as it was at the mark and the others alone,
    /// shifts each page's history, and write-protects again exactly the
    /// logged pages that are not hot.
    #[kani::proof]
    #[kani::stub(refetch_err, refetch_err_stub)]
    #[kani::stub(Pristine::refetch, refetch_model)]
    #[kani::stub(Pristine::run, run_model)]
    #[kani::unwind(9)]
    #[kani::stub(crate::arch::host_page_size, page_size)]
    #[kani::stub(sys::madvise_dontneed, sys::stubs::madvise_dontneed)]
    #[kani::stub(sys::munmap, sys::stubs::munmap)]
    fn verify_reset_slot_hot() {
        const N: usize = 2;
        let mut src = any_pristine(N);
        let first: usize = kani::any_where(|f| *f < N);
        let npages: usize = kani::any_where(|n| *n >= 1 && *n <= N - first);
        // Always `N` pages: memory of a symbolic length makes CBMC's problem
        // far too large. The slot is the first `npages`.
        let mut mem = any_memory(N);
        let before = mem.clone();
        // Two words: the second lies past the slot.
        let bits: [u64; 2] = kani::any();
        let log_before: [u64; 2] = kani::any();
        let mut log = log_before;
        let hist_before: [u8; N] = kani::any();
        let mut hist = hist_before;
        let mut stats = ResetStats::default();
        // SAFETY: `mem` is `npages` aligned pages that nothing else uses.
        let res = unsafe {
            reset_slot_hot(
                mem.as_mut_ptr().cast(),
                npages,
                first,
                &bits,
                &mut log,
                &mut hist[..npages],
                &mut src,
                &mut stats,
            )
        };
        for q in npages..N {
            assert_eq!(mem[q], before[q]);
        }
        if res.is_ok() {
            assert_eq!(log[1], 0);
            for q in 0..npages {
                let b = 1u64 << q;
                if bits[0] & b != 0 {
                    assert_eq!(word(src.page(first + q).unwrap()), mem[q]);
                    assert_eq!(hist[q] >> 1, hist_before[q] & 0x7f);
                } else {
                    assert_eq!(mem[q], before[q]);
                    assert_eq!(hist[q], hist_before[q] << 1);
                }
                let protect = log[0] & b != 0;
                assert_eq!(protect, log_before[0] & b != 0 && hist[q] == 0);
            }
            assert_eq!(log[0] >> npages, 0);
        }
        kani::cover!(
            res.is_ok() && stats.compared > 0 && stats.hot > 0,
            "keeps a hot page"
        );
        kani::cover!(res.is_ok() && log[0] != 0, "protects a cold page");
        kani::cover!(res.is_ok() && stats.refetched > 0, "refetches");
        // Dropping a `VmmError` is too large for CBMC.
        std::mem::forget(res);
    }

    /// If the guest wrote anything, some clear write-protects a page, which
    /// flushes the TLBs; nothing else is added.
    #[kani::proof]
    #[kani::unwind(3)]
    fn verify_force_tlb_flush() {
        let before: [[u64; 1]; 2] = kani::any();
        let mut clears: Vec<(u32, usize, Vec<u64>)> =
            before.iter().map(|b| (0, 64, b.to_vec())).collect();
        let any_logged: Option<(usize, usize)> = if kani::any() {
            Some((kani::any_where(|i| *i < 2), kani::any_where(|p| *p < 64)))
        } else {
            None
        };
        force_tlb_flush(&mut clears, any_logged);
        let set = |c: &[(u32, usize, Vec<u64>)]| c.iter().any(|(_, _, b)| b[0] != 0);
        if any_logged.is_some() {
            assert!(set(&clears));
        }
        let added: u32 = clears
            .iter()
            .zip(&before)
            .map(|((_, _, b), was)| {
                assert_eq!(b[0] & was[0], was[0]);
                (b[0] ^ was[0]).count_ones()
            })
            .sum();
        assert!(added <= 1);
        kani::cover!(added == 1, "forces a flush");
    }
}
