// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The guest memory an in-place reset goes back to.
//!
//! Copying all of guest memory at the mark costs a private copy the size of
//! the guest, and reading it forces every untouched page in. Most pages
//! need no copy: the mark reads `/proc/self/pagemap` and copies only the
//! pages it cannot get back another way.
//!
//! - Memory restored from a snapshot file with the File backend is a
//!   `MAP_PRIVATE` mapping of that file. A page the guest has not written
//!   still reads from the file, so it is taken back from a read-only shared
//!   mapping of the same file: page cache, no private memory. Only pages
//!   that were written (copied on write) before the mark are copied. The
//!   snapshot file must not change while the reset point is in use, as the
//!   guest's own mapping already needs.
//! - Anonymous memory (a booted microVM): a page that was never touched reads
//!   as zero, so only the pages present (or swapped out) are copied.
//! - Memory served by a userfaultfd handler, when the handler serves a page
//!   from the snapshot again after Firecracker removes it
//!   (`MarkParams::uffd_refetch`): a page the handler has not served yet is
//!   not copied. The first reset that finds such a page written drops it
//!   with `MADV_DONTNEED` and reads it back, so the handler serves it from
//!   the snapshot again, and keeps that copy for later resets
//!   ([`Pristine::refetch`]).
//! - Everything else (shared memfd, hugetlbfs, UFFD without refetch, no
//!   pagemap access) is copied in full.
//!
//! A copied page that is all zero is recorded as zero instead of kept.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

use vm_memory::GuestMemoryRegion;

use crate::arch::host_page_size;
use crate::utils::{sys, u64_to_usize};
use crate::vstate::memory::GuestRegionMmapExt;

/// pagemap entry: page present in RAM.
const PM_PRESENT: u64 = 1 << 63;
/// pagemap entry: page swapped out.
const PM_SWAP: u64 = 1 << 62;
/// pagemap entry: page is file-backed or shared anonymous.
const PM_FILE: u64 = 1 << 61;
/// `index` value for a page that comes from the region's base, not a copy.
const FROM_BASE: u32 = u32::MAX;
/// `index` value for a page that was all zero at the mark.
const ZERO_PAGE: u32 = u32::MAX - 1;

/// How guest memory served by a userfaultfd handler is captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UffdMode {
    /// No userfaultfd.
    None,
    /// Copy everything: the handler does not serve a removed page again.
    CopyAll,
    /// Copy only the pages the handler has served; give the others back.
    Refetch,
}

/// Where pages that were not copied at the mark come from.
#[derive(Debug)]
enum Base {
    /// The page reads as zero.
    Zero,
    /// A read-only shared mapping of the snapshot file region.
    File(ReadOnlyMap),
    /// The userfaultfd handler, after the page is removed.
    Uffd,
}

/// A read-only `MAP_SHARED` mapping, unmapped on drop.
#[derive(Debug)]
struct ReadOnlyMap {
    ptr: *const u8,
    len: usize,
}

// SAFETY: the mapping is read-only and owned by this value; sharing a
// pointer to it between threads is sound.
unsafe impl Send for ReadOnlyMap {}
// SAFETY: as above.
unsafe impl Sync for ReadOnlyMap {}

impl ReadOnlyMap {
    fn new(file: &File, offset: u64, len: usize) -> std::io::Result<Self> {
        let ptr = sys::mmap_read_shared(file.as_raw_fd(), offset, len)
            .map_err(std::io::Error::from_raw_os_error)?;
        Ok(Self { ptr, len })
    }
}

impl Drop for ReadOnlyMap {
    fn drop(&mut self) {
        // SAFETY: `ptr`/`len` are this value's own mapping.
        unsafe { sys::munmap(self.ptr, self.len) };
    }
}

/// Where a run of pages goes back to (see [`Pristine::run`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Source<'a> {
    /// These bytes: the run's pages, contiguous.
    Bytes(&'a [u8]),
    /// All zero.
    Zero,
    /// Hand the pages back to the userfaultfd handler (`MADV_DONTNEED`).
    Refetch,
}

/// One guest memory region as it was at the mark.
#[derive(Debug)]
pub(crate) struct Pristine {
    page: usize,
    /// The pages copied at the mark, `page` bytes each.
    copies: Vec<u8>,
    /// Per page of the region: its index in `copies`, `FROM_BASE` or
    /// `ZERO_PAGE`.
    index: Vec<u32>,
    base: Base,
    zero: Vec<u8>,
}

/// How the region's memory is backed, for choosing what to copy.
enum Backing<'a> {
    /// `MAP_PRIVATE` of a file, at this offset.
    PrivateFile(&'a File, u64),
    /// `MAP_PRIVATE` anonymous.
    Anonymous,
    /// `MAP_PRIVATE` anonymous, served by a handler that refetches.
    Uffd,
    /// Anything else: copy everything.
    Other,
}

fn backing(region: &GuestRegionMmapExt, uffd: UffdMode) -> Backing<'_> {
    let flags = region.inner.flags();
    let page = host_page_size();
    if uffd == UffdMode::CopyAll
        || flags & libc::MAP_PRIVATE == 0
        || flags & libc::MAP_HUGETLB != 0
        || !u64_to_usize(region.len()).is_multiple_of(page)
    {
        return Backing::Other;
    }
    match (region.inner.file_offset(), uffd) {
        (None, UffdMode::Refetch) => Backing::Uffd,
        (Some(_), UffdMode::Refetch) => Backing::Other,
        (Some(fo), _) => Backing::PrivateFile(fo.file(), fo.start()),
        (None, _) => Backing::Anonymous,
    }
}

/// Read the pagemap entries of `npages` pages from host address `addr`.
fn pagemap(addr: usize, npages: usize) -> std::io::Result<Vec<u64>> {
    let file = File::open("/proc/self/pagemap")?;
    let page = host_page_size();
    let mut raw = vec![0u8; npages * 8];
    file.read_exact_at(&mut raw, (addr / page * 8) as u64)?;
    Ok(raw
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| u64::from_le_bytes(*c))
        .collect())
}

/// Whether the `len` bytes at `ptr` are all zero.
///
/// # Safety
///
/// `ptr` must be valid for reads of `len` bytes, 8-byte aligned, and `len` a
/// multiple of 8.
unsafe fn is_zero(ptr: *const u8, len: usize) -> bool {
    // SAFETY: the caller's contract.
    let words = unsafe { std::slice::from_raw_parts(ptr.cast::<u64>(), len / 8) };
    words.iter().all(|w| *w == 0)
}

impl Pristine {
    /// Record `region` as it is now. The vCPUs must be paused and device
    /// emulation stopped.
    pub(crate) fn capture(region: &GuestRegionMmapExt, uffd: UffdMode) -> Self {
        let page = host_page_size();
        let npages = u64_to_usize(region.len()) / page;
        let mut out = Pristine {
            page,
            copies: Vec::new(),
            index: vec![FROM_BASE; npages],
            base: Base::Zero,
            zero: vec![0; page],
        };
        let base_ptr = region.inner.as_ptr() as usize;
        let present = |e: &u64| e & (PM_PRESENT | PM_SWAP) != 0;
        // Which pages to copy; `None` copies them all.
        let copy: Option<Vec<bool>> = match backing(region, uffd) {
            Backing::Other => None,
            Backing::PrivateFile(file, offset) => {
                match (
                    ReadOnlyMap::new(file, offset, npages * page),
                    pagemap(base_ptr, npages),
                ) {
                    (Ok(map), Ok(entries)) => {
                        out.base = Base::File(map);
                        // The pages the guest holds privately; the rest still
                        // read from the file.
                        Some(
                            entries
                                .iter()
                                .map(|e| present(e) && e & PM_FILE == 0)
                                .collect(),
                        )
                    }
                    _ => None,
                }
            }
            Backing::Anonymous => pagemap(base_ptr, npages)
                .ok()
                .map(|entries| entries.iter().map(present).collect()),
            Backing::Uffd => pagemap(base_ptr, npages).ok().map(|entries| {
                out.base = Base::Uffd;
                entries.iter().map(present).collect()
            }),
        };
        let wanted = |p: usize| copy.as_ref().is_none_or(|c| c[p]);
        let ncopies = (0..npages).filter(|p| wanted(*p)).count();
        // Untouched capacity is never written, so it costs no memory.
        out.copies = vec![0u8; ncopies * page];
        let mut next = 0usize;
        for (i, (slot, plugged)) in region.slots().enumerate() {
            let src = slot.slice.ptr_guard().as_ptr();
            // SAFETY: `src` is the slot's memory, `slot.slice.len()` bytes,
            // page aligned; the guest is paused.
            unsafe {
                out.capture_slot(
                    src,
                    slot.slice.len() / page,
                    i * region.slot_size / page,
                    plugged,
                    &wanted,
                    &mut next,
                )
            };
        }
        out.copies.truncate(next * page);
        out.copies.shrink_to_fit();
        out
    }

    /// Record one memory slot of `npages` pages at `src`, the region's pages
    /// from `first`: each page `wanted` copies is copied into `copies` at
    /// page `*next` (and `*next` moves on), unless it is all zero.
    ///
    /// # Safety
    ///
    /// `src` must be valid for reads of `npages` pages and 8-byte aligned,
    /// and not written while this runs (the guest paused). `copies` must
    /// have room for every page `wanted` copies, and `index` must cover
    /// pages `first..first + npages`.
    unsafe fn capture_slot(
        &mut self,
        src: *const u8,
        npages: usize,
        first: usize,
        plugged: bool,
        wanted: &dyn Fn(usize) -> bool,
        next: &mut usize,
    ) {
        let page = self.page;
        for p in 0..npages {
            if !plugged {
                // Unplugged memory reads as zero.
                self.index[first + p] = ZERO_PAGE;
                continue;
            }
            if !wanted(first + p) {
                continue;
            }
            // SAFETY: page `p` is within the slot, page aligned; the
            // caller's contract.
            if unsafe { is_zero(src.add(p * page), page) } {
                self.index[first + p] = ZERO_PAGE;
                continue;
            }
            assert!((*next + 1) * page <= self.copies.len());
            // SAFETY: as above, and `copies` has room for page `*next`,
            // checked just above.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src.add(p * page),
                    self.copies.as_mut_ptr().add(*next * page),
                    page,
                );
            }
            self.index[first + p] = u32::try_from(*next).unwrap();
            *next += 1;
        }
    }

    /// Page `p` of the region as it was at the mark, or `None` if it must be
    /// handed back to the userfaultfd handler instead.
    pub(crate) fn page(&self, p: usize) -> Option<&[u8]> {
        match self.run(p, 1).0 {
            Source::Bytes(b) => Some(b),
            Source::Zero => Some(&self.zero),
            Source::Refetch => None,
        }
    }

    /// The longest run of at most `max` pages from page `p` that go back to
    /// the same kind of source, contiguously, and its length.
    pub(crate) fn run(&self, p: usize, max: usize) -> (Source<'_>, usize) {
        let page = self.page;
        let end = (p + max).min(self.index.len());
        let mut k = 1;
        match (self.index[p], &self.base) {
            (ZERO_PAGE, _) | (FROM_BASE, Base::Zero) => {
                while p + k < end && self.reads_zero(p + k) {
                    k += 1;
                }
                (Source::Zero, k)
            }
            (FROM_BASE, Base::File(map)) => {
                while p + k < end && self.index[p + k] == FROM_BASE {
                    k += 1;
                }
                assert!((p + k) * page <= map.len);
                // SAFETY: pages `p..p + k` lie within the read-only mapping.
                let bytes = unsafe { std::slice::from_raw_parts(map.ptr.add(p * page), k * page) };
                (Source::Bytes(bytes), k)
            }
            (FROM_BASE, Base::Uffd) => {
                while p + k < end && self.index[p + k] == FROM_BASE {
                    k += 1;
                }
                (Source::Refetch, k)
            }
            (i, _) => {
                while p + k < end && self.index[p + k] == i + u32::try_from(k).unwrap() {
                    k += 1;
                }
                let i = i as usize;
                (Source::Bytes(&self.copies[i * page..(i + k) * page]), k)
            }
        }
    }

    /// Fetch pages `p..p + k`, which go back to the userfaultfd handler,
    /// once: drop them from guest memory at `dst` (their first page), read
    /// them back, which makes the handler serve them from the snapshot, and
    /// keep that copy, so later resets copy them back instead.
    ///
    /// # Safety
    ///
    /// `dst` must be the page-aligned host address of page `p` of this
    /// region's guest memory, valid for `k` pages and not otherwise in use
    /// (the guest paused, device emulation stopped).
    pub(crate) unsafe fn refetch(
        &mut self,
        p: usize,
        k: usize,
        dst: *mut u8,
    ) -> std::io::Result<()> {
        let page = self.page;
        // SAFETY: the caller's contract; the range is guest memory.
        unsafe { sys::madvise_dontneed(dst, k * page) }
            .map_err(std::io::Error::from_raw_os_error)?;
        for j in 0..k {
            assert_eq!(self.index[p + j], FROM_BASE);
            // Reading the page faults it in from the handler.
            // SAFETY: the caller's contract.
            let src = unsafe { dst.add(j * page) };
            // SAFETY: as above; `src` is page aligned.
            if unsafe { is_zero(src, page) } {
                self.index[p + j] = ZERO_PAGE;
                continue;
            }
            // SAFETY: as above.
            self.index[p + j] = self.keep_copy(unsafe { std::slice::from_raw_parts(src, page) });
        }
        Ok(())
    }

    /// Keep a copy of the page `bytes`; returns its number in `copies`.
    fn keep_copy(&mut self, bytes: &[u8]) -> u32 {
        let next = self.copies.len() / self.page;
        self.copies.extend_from_slice(bytes);
        u32::try_from(next).unwrap()
    }

    fn reads_zero(&self, p: usize) -> bool {
        self.index[p] == ZERO_PAGE
            || (self.index[p] == FROM_BASE && matches!(self.base, Base::Zero))
    }

    /// Pages copied at the mark.
    pub(crate) fn copied_pages(&self) -> usize {
        self.copies.len() / self.page
    }

    /// Pages in the region.
    pub(crate) fn pages(&self) -> usize {
        self.index.len()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use vm_memory::GuestAddress;
    use vmm_sys_util::tempfile::TempFile;

    use super::*;
    use crate::vmm_config::machine_config::HugePageConfig;
    use crate::vstate::memory;

    const PAGES: usize = 16;

    fn anonymous_region() -> GuestRegionMmapExt {
        let page = host_page_size();
        let region = memory::anonymous(
            &[(GuestAddress(0), PAGES * page)],
            true,
            HugePageConfig::None,
        )
        .unwrap()
        .remove(0);
        GuestRegionMmapExt::dram_from_mmap_region(region, 0)
    }

    fn write_page(region: &GuestRegionMmapExt, p: usize, byte: u8) {
        let page = host_page_size();
        // SAFETY: page `p` is within the region, which nothing else uses.
        unsafe { std::ptr::write_bytes(region.inner.as_ptr().add(p * page), byte, page) };
    }

    fn read_page(region: &GuestRegionMmapExt, p: usize) -> Vec<u8> {
        let page = host_page_size();
        // SAFETY: as above.
        unsafe { std::slice::from_raw_parts(region.inner.as_ptr().add(p * page), page) }.to_vec()
    }

    #[test]
    fn test_anonymous_copies_only_nonzero_touched_pages() {
        let page = host_page_size();
        let region = anonymous_region();
        write_page(&region, 3, 0xab);
        write_page(&region, 7, 0xcd);
        // Read only: present, but the zero page.
        assert_eq!(read_page(&region, 9), vec![0; page]);
        // Written, then zeroed again.
        write_page(&region, 11, 1);
        write_page(&region, 11, 0);
        let pristine = Pristine::capture(&region, UffdMode::None);
        assert_eq!(pristine.pages(), PAGES);
        assert_eq!(pristine.copied_pages(), 2);
        assert_eq!(pristine.page(3).unwrap(), vec![0xab; page]);
        assert_eq!(pristine.page(7).unwrap(), vec![0xcd; page]);
        for p in [0, 9, 11] {
            assert_eq!(pristine.page(p).unwrap(), vec![0; page]);
        }
        // Later writes do not change what was captured.
        write_page(&region, 3, 1);
        write_page(&region, 0, 2);
        assert_eq!(pristine.page(3).unwrap(), vec![0xab; page]);
        assert_eq!(pristine.page(0).unwrap(), vec![0; page]);
    }

    #[test]
    fn test_runs() {
        let page = host_page_size();
        let region = anonymous_region();
        for p in [2, 3, 4, 8] {
            write_page(&region, p, u8::try_from(p).unwrap());
        }
        let pristine = Pristine::capture(&region, UffdMode::None);
        assert_eq!(pristine.run(0, PAGES), (Source::Zero, 2));
        let (src, k) = pristine.run(2, PAGES);
        assert_eq!(k, 3);
        let Source::Bytes(bytes) = src else {
            panic!("expected bytes")
        };
        assert_eq!(&bytes[page..2 * page], vec![3; page].as_slice());
        assert_eq!(pristine.run(5, PAGES), (Source::Zero, 3));
        // `max` caps a run.
        assert_eq!(pristine.run(2, 2).1, 2);
        assert_eq!(pristine.run(9, PAGES), (Source::Zero, PAGES - 9));
    }

    #[test]
    fn test_file_copies_only_written_pages() {
        let page = host_page_size();
        let file = TempFile::new().unwrap();
        let contents: Vec<u8> = (0..PAGES)
            .flat_map(|p| vec![u8::try_from(p).unwrap() + 1; page])
            .collect();
        file.as_file().write_all(&contents).unwrap();
        let region = memory::snapshot_file(
            file.as_file().try_clone().unwrap(),
            &[(GuestAddress(0), PAGES * page)],
            true,
            HugePageConfig::None,
        )
        .unwrap()
        .remove(0);
        let region = GuestRegionMmapExt::dram_from_mmap_region(region, 0);
        // Page 2 read (still the file's), page 5 written (a private copy),
        // page 6 written with zeros.
        assert_eq!(read_page(&region, 2), vec![3; page]);
        write_page(&region, 5, 0xee);
        write_page(&region, 6, 0);
        let pristine = Pristine::capture(&region, UffdMode::None);
        assert_eq!(pristine.copied_pages(), 1);
        assert_eq!(pristine.page(5).unwrap(), vec![0xee; page]);
        assert_eq!(pristine.page(6).unwrap(), vec![0; page]);
        for p in [0, 2, PAGES - 1] {
            assert_eq!(
                pristine.page(p).unwrap(),
                vec![u8::try_from(p).unwrap() + 1; page]
            );
        }
        // Pages 0..5 come back from the file as one run.
        assert_eq!(pristine.run(0, PAGES).1, 5);
        // The guest writing more pages later does not change the view.
        write_page(&region, 2, 9);
        assert_eq!(pristine.page(2).unwrap(), vec![3; page]);
    }

    #[test]
    fn test_uffd_modes() {
        let page = host_page_size();
        let region = anonymous_region();
        write_page(&region, 1, 7);
        // Without refetch, everything is read (zero pages are not kept).
        let all = Pristine::capture(&region, UffdMode::CopyAll);
        assert_eq!(all.copied_pages(), 1);
        assert_eq!(all.page(0).unwrap(), vec![0; page]);
        // With refetch, a page not served yet goes back to the handler (a
        // fresh region: copying everything above read every page in).
        let region = anonymous_region();
        write_page(&region, 1, 7);
        let lazy = Pristine::capture(&region, UffdMode::Refetch);
        assert_eq!(lazy.copied_pages(), 1);
        assert_eq!(lazy.page(1).unwrap(), vec![7; page]);
        assert!(lazy.page(0).is_none());
        assert_eq!(lazy.run(2, PAGES), (Source::Refetch, PAGES - 2));
        // Refetching keeps what the memory reads after the drop (here, with
        // no handler, zero; page 3 is written first to show it is dropped).
        let mut lazy = lazy;
        write_page(&region, 3, 5);
        // SAFETY: page 2 of `region`, which nothing else uses.
        unsafe { lazy.refetch(2, 2, region.inner.as_ptr().add(2 * page)) }.unwrap();
        assert_eq!(lazy.page(3).unwrap(), vec![0; page]);
        assert_eq!(read_page(&region, 3), vec![0; page]);
        assert_eq!(lazy.copied_pages(), 1);
    }
}

/// Kani harnesses for the pointer work here, and generators for those in
/// `crate::reset`. Pages are [`PAGE`] bytes under Kani (stub
/// `host_page_size` with [`page_size`]), and guest memory is a `Vec<u64>`
/// of one word per page, so it has the alignment the real memory has.
#[cfg(kani)]
#[allow(dead_code)] // Avoid warning when using stubs.
pub(crate) mod verification {
    use std::os::fd::FromRawFd;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use super::*;

    /// Bytes per page under Kani.
    pub(crate) const PAGE: usize = 8;

    /// Stub for `crate::arch::host_page_size`.
    pub(crate) fn page_size() -> usize {
        PAGE
    }

    /// `npages` pages of guest memory with any contents.
    pub(crate) fn any_memory(npages: usize) -> Vec<u64> {
        let mut mem = Vec::with_capacity(npages);
        for _ in 0..npages {
            mem.push(kani::any());
        }
        mem
    }

    /// A page's bytes as one word, to compare pages without `memcmp`
    /// loops.
    pub(crate) fn word(page: &[u8]) -> u64 {
        u64::from_ne_bytes(page.try_into().unwrap())
    }

    /// Any `len` bytes, at most four pages, with room for four more pages
    /// so that `refetch` never grows the vector: CBMC handles growing a
    /// vector a symbolic number of times badly.
    fn any_bytes(len: usize) -> Vec<u8> {
        let bytes: [u8; 4 * PAGE] = kani::any();
        let mut v = Vec::with_capacity(len + 4 * PAGE);
        v.extend_from_slice(&bytes[..len]);
        v
    }

    /// A read-only map of `len` bytes, as `ReadOnlyMap::new` makes with the
    /// stubbed `mmap_read_shared`. Dropping it needs `sys::munmap` stubbed.
    fn any_map(len: usize) -> ReadOnlyMap {
        let mem = any_bytes(len);
        ReadOnlyMap {
            ptr: mem.leak().as_ptr(),
            len,
        }
    }

    /// Any record of a region of `npages` pages: each page copied, zero, or
    /// from any of the bases. There are always `npages` copies, whether or
    /// not every one is used: copies of a symbolic length make CBMC's
    /// problem far too large.
    pub(crate) fn any_pristine(npages: usize) -> Pristine {
        let kind = kani::any::<u8>() % 3;
        any_pristine_on(npages, kind)
    }

    /// As `any_pristine`, with the base of kind `kind`: 0 zero, 1 a file
    /// map, 2 the userfaultfd handler.
    pub(crate) fn any_pristine_on(npages: usize, kind: u8) -> Pristine {
        let ncopies = npages;
        let mut index = Vec::with_capacity(npages);
        for _ in 0..npages {
            let i: u32 =
                kani::any_where(|i| *i == FROM_BASE || *i == ZERO_PAGE || (*i as usize) < ncopies);
            index.push(i);
        }
        let base = match kind {
            0 => Base::Zero,
            1 => Base::File(any_map(npages * PAGE)),
            _ => Base::Uffd,
        };
        Pristine {
            page: PAGE,
            copies: any_bytes(ncopies * PAGE),
            index,
            base,
            zero: vec![0; PAGE],
        }
    }

    /// `is_zero` reads exactly the words it is given.
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_is_zero() {
        // Three words, of which `is_zero` reads the first `n`: memory of a
        // symbolic length makes CBMC's problem far too large.
        let n: usize = kani::any_where(|n| *n <= 3);
        let mem = any_memory(3);
        // SAFETY: `mem` holds three aligned words.
        let zero = unsafe { is_zero(mem.as_ptr().cast(), n * 8) };
        assert_eq!(zero, mem[..n].iter().all(|w| *w == 0));
        kani::cover!(zero && n > 0, "zero");
        kani::cover!(!zero, "not zero");
    }

    /// A run lies within the region and `max`, its bytes come from memory
    /// the record owns, and it reads what its pages read one at a time.
    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::stub(sys::munmap, sys::stubs::munmap)]
    fn verify_run() {
        const N: usize = 3;
        let pristine = any_pristine(N);
        let p: usize = kani::any_where(|p| *p < N);
        let max: usize = kani::any_where(|m| (1..=N).contains(m));
        let (source, k) = pristine.run(p, max);
        assert!(k >= 1 && k <= max && p + k <= N);
        for j in 0..k {
            match (&source, pristine.run(p + j, 1).0) {
                (Source::Bytes(bytes), Source::Bytes(one)) => {
                    assert_eq!(bytes.len(), k * PAGE);
                    assert_eq!(word(&bytes[j * PAGE..(j + 1) * PAGE]), word(one));
                }
                (Source::Zero, Source::Zero) | (Source::Refetch, Source::Refetch) => {}
                _ => panic!("a run mixes sources"),
            }
        }
        kani::cover!(matches!(source, Source::Bytes(_)) && k > 1, "bytes run");
        kani::cover!(matches!(source, Source::Zero) && k > 1, "zero run");
        kani::cover!(matches!(source, Source::Refetch) && k > 1, "refetch run");
    }

    /// Capturing a slot reads only the slot and writes only `copies`, and
    /// records each copied page as it was.
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_capture_slot() {
        const N: usize = 3;
        let mem = any_memory(N);
        let wanted: [bool; N + 1] = kani::any();
        let plugged: bool = kani::any();
        let first: usize = kani::any_where(|f| *f <= 1);
        let ncopies = (first..first + N).filter(|p| wanted[*p]).count();
        let mut pristine = Pristine {
            page: PAGE,
            copies: vec![0; ncopies * PAGE],
            index: vec![FROM_BASE; N + 1],
            base: Base::Zero,
            zero: vec![0; PAGE],
        };
        let mut next = 0;
        // SAFETY: `mem` is `N` aligned pages; `copies` has room for every
        // page wanted; `index` covers `first..first + N`.
        unsafe {
            pristine.capture_slot(
                mem.as_ptr().cast(),
                N,
                first,
                plugged,
                &|p| wanted[p],
                &mut next,
            )
        };
        assert!(next <= ncopies);
        for q in 0..N {
            let page = pristine.page(first + q).unwrap();
            if !plugged {
                assert_eq!(word(page), 0);
            } else if wanted[first + q] {
                assert_eq!(word(page), mem[q]);
            }
        }
        kani::cover!(next == 2, "copies two pages");
    }

    /// Refetching drops and reads back only its own pages, and afterwards
    /// the record holds them as they were read back.
    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::stub(sys::madvise_dontneed, sys::stubs::madvise_dontneed)]
    #[kani::stub(Pristine::keep_copy, keep_copy_model)]
    fn verify_refetch() {
        const N: usize = 2;
        let p: usize = kani::any_where(|p| *p < N);
        let k: usize = kani::any_where(|k| *k >= 1 && *k <= N - p);
        // A fixed number of copies, as in `any_pristine`.
        let ncopies = N;
        let mut index = Vec::with_capacity(N);
        for q in 0..N {
            index.push(if (p..p + k).contains(&q) {
                FROM_BASE
            } else {
                kani::any_where(|i| *i == ZERO_PAGE || (*i as usize) < ncopies)
            });
        }
        let mut pristine = Pristine {
            page: PAGE,
            copies: any_bytes(ncopies * PAGE),
            index,
            base: Base::Uffd,
            zero: vec![0; PAGE],
        };
        let mut mem = any_memory(N);
        // SAFETY: pages `p..p + k` of `mem`, which nothing else uses.
        let res = unsafe { pristine.refetch(p, k, mem.as_mut_ptr().add(p).cast()) };
        if res.is_ok() {
            // Each refetched page is a zero page and read back as zero, or
            // kept as it was read back. Checked against what `keep_copy`
            // was given: reading `copies` back makes CBMC's problem too
            // large; `verify_keep_copy` covers the append.
            for q in p..p + k {
                match pristine.index[q] {
                    ZERO_PAGE => assert_eq!(mem[q], 0),
                    c => {
                        let c = c as usize - ncopies;
                        assert!(c < KEPT_COUNT.load(Ordering::Relaxed));
                        assert_eq!(KEPT[c].load(Ordering::Relaxed), mem[q]);
                    }
                }
            }
        }
        kani::cover!(res.is_ok() && k > 1, "refetches a run");
        kani::cover!(
            res.is_ok() && KEPT_COUNT.load(Ordering::Relaxed) > 0,
            "keeps a page"
        );
    }

    /// Pages `keep_copy_model` was given, as words, and how many.
    static KEPT: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    static KEPT_COUNT: AtomicUsize = AtomicUsize::new(0);

    /// Model of `Pristine::keep_copy` for `refetch`'s harness: records the
    /// page and numbers it after the existing copies.
    fn keep_copy_model(pristine: &mut Pristine, bytes: &[u8]) -> u32 {
        assert_eq!(bytes.len(), pristine.page);
        let n = KEPT_COUNT.fetch_add(1, Ordering::Relaxed);
        KEPT[n].store(word(bytes), Ordering::Relaxed);
        u32::try_from(pristine.copies.len() / pristine.page + n).unwrap()
    }

    /// `keep_copy` appends the page and returns its number.
    #[kani::proof]
    #[kani::unwind(3)]
    fn verify_keep_copy() {
        let page: [u8; PAGE] = kani::any();
        let mut pristine = Pristine {
            page: PAGE,
            copies: any_bytes(2 * PAGE),
            index: Vec::new(),
            base: Base::Zero,
            zero: vec![0; PAGE],
        };
        let n = pristine.keep_copy(&page);
        assert_eq!(n, 2);
        assert_eq!(pristine.copies.len(), 3 * PAGE);
        assert_eq!(word(&pristine.copies[2 * PAGE..]), word(&page));
        kani::cover!(word(&page) != 0, "keeps a page");
    }

    /// Model of `Pristine::run` for harnesses of its callers: the same
    /// source for page `p`, as a run of one page, which every caller must
    /// handle. `verify_run` covers the real one, including that each page of
    /// a longer run reads as it does alone.
    pub(crate) fn run_model(pristine: &Pristine, p: usize, max: usize) -> (Source<'_>, usize) {
        assert!(max >= 1 && p < pristine.index.len());
        let page = pristine.page;
        let source = match (pristine.index[p], &pristine.base) {
            (ZERO_PAGE, _) | (FROM_BASE, Base::Zero) => Source::Zero,
            (FROM_BASE, Base::File(map)) => {
                assert!((p + 1) * page <= map.len);
                // SAFETY: page `p` lies within the read-only mapping.
                Source::Bytes(unsafe { std::slice::from_raw_parts(map.ptr.add(p * page), page) })
            }
            (FROM_BASE, Base::Uffd) => Source::Refetch,
            (i, _) => {
                let i = i as usize;
                Source::Bytes(&pristine.copies[i * page..(i + 1) * page])
            }
        };
        (source, 1)
    }

    /// Model of `Pristine::refetch` for harnesses of its callers: it writes
    /// only pages `p..p + k` at `dst`, which must all go back to the
    /// handler, and reads them back as zero pages. It never fails: the
    /// callers only pass a failure up with `?`, and building that error
    /// makes CBMC's problem too large. `verify_refetch` covers the real
    /// one, failures included.
    pub(crate) unsafe fn refetch_model(
        pristine: &mut Pristine,
        p: usize,
        k: usize,
        dst: *mut u8,
    ) -> std::io::Result<()> {
        for j in 0..k {
            assert_eq!(pristine.index[p + j], FROM_BASE);
            pristine.index[p + j] = ZERO_PAGE;
        }
        // SAFETY: the caller's contract, which this checks.
        unsafe { std::ptr::write_bytes(dst, 0, k * pristine.page) };
        Ok(())
    }

    /// A map is unmapped with the length it was mapped with.
    #[kani::proof]
    #[kani::stub(sys::mmap_read_shared, sys::stubs::mmap_read_shared)]
    #[kani::stub(sys::munmap, sys::stubs::munmap)]
    fn verify_read_only_map() {
        // SAFETY: the descriptor is only passed to the stubbed calls, and
        // the `File` is forgotten, not closed.
        let file = unsafe { File::from_raw_fd(kani::any_where(|fd| *fd >= 0)) };
        let len: usize = kani::any_where(|l| *l <= 16);
        let map = ReadOnlyMap::new(&file, 0, len);
        if let Ok(map) = &map {
            assert_eq!(map.len, len);
        }
        kani::cover!(map.is_ok() && len > 0, "maps");
        drop(map);
        std::mem::forget(file);
    }
}
