// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A copy-on-write overlay over a drive's backing file, for in-place reset
//! (`crate::reset`).
//!
//! While a reset point is marked, the backing file holds the drive as it
//! was at the mark and is not written. Every write goes to the overlay, a
//! sparse unnamed file in the backing file's directory, at the same offset,
//! and sets a bit per 4 KiB chunk it touches. A read takes each chunk from
//! the overlay if its bit is set, else from the backing file. A reset
//! clears the bits: the overlay's blocks stay allocated and are reused, and
//! the data in them is never read again.
//!
//! A write that covers only part of a chunk not yet in the overlay first
//! copies that chunk's bytes from the backing file, so a chunk in the
//! overlay is always whole. Linux guests write in 4 KiB blocks, so this is
//! rare.

use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::Path;

use crate::utils::sys;

/// Bytes per tracked chunk.
pub const CHUNK: u64 = 4096;

/// See the module documentation.
#[derive(Debug)]
pub struct Overlay {
    /// The overlay file, as long as the drive and sparse.
    pub(crate) file: File,
    /// The drive's size in bytes.
    size: u64,
    /// Bit `i` set: chunk `i` is in the overlay.
    dirty: Vec<u64>,
    /// Indices of the `dirty` words that may be nonzero, so clearing costs
    /// what was written rather than the drive's size.
    touched: Vec<usize>,
    /// Chunks an asynchronous write covers whole that is still in flight
    /// (`begin_write`), once per write. They are not in the overlay until
    /// the write succeeds, so a failed write leaves them reading the
    /// backing file; a write that covers one in part does not copy it up
    /// over the bytes in flight.
    pending: Vec<u64>,
}

/// An unnamed file in `dir`, or, where the filesystem has no `O_TMPFILE`, a
/// named one unlinked at once.
fn tmpfile_in(dir: &Path) -> io::Result<File> {
    let cdir = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
    let err = match sys::open_tmpfile(&cdir) {
        // SAFETY: `fd` was just opened and nothing else owns it.
        Ok(fd) => return Ok(unsafe { File::from_raw_fd(fd) }),
        Err(e) => e,
    };
    if !matches!(err, libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL) {
        return Err(io::Error::from_raw_os_error(err));
    }
    for n in 0..64u32 {
        let path = dir.join(format!(".fc-overlay-{}-{n}", std::process::id()));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                std::fs::remove_file(&path)?;
                return Ok(file);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from(ErrorKind::AlreadyExists))
}

/// Bytes `copy_range` moves through memory at a time where the kernel
/// cannot copy, and `zero_range` writes at a time.
#[cfg(not(kani))]
const BOUNCE: usize = 1 << 20;
/// Small under Kani, so the harnesses stay tractable.
#[cfg(kani)]
const BOUNCE: usize = 2;

/// Copy `len` bytes at `offset` from `src` to the same offset of `dst`.
fn copy_range(src: &File, dst: &File, offset: u64, len: u64) -> io::Result<()> {
    let (mut done, mut buf) = (0u64, Vec::new());
    while done < len {
        let mut off_in = libc::loff_t::try_from(offset + done)
            .map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
        let mut off_out = off_in;
        let want = usize::try_from(len - done)
            .unwrap_or(usize::MAX)
            .min(1 << 30);
        match sys::copy_file_range(
            src.as_raw_fd(),
            &mut off_in,
            dst.as_raw_fd(),
            &mut off_out,
            want,
        ) {
            Ok(0) => return Err(io::Error::from(ErrorKind::UnexpectedEof)),
            Ok(n) => done += n as u64,
            Err(libc::EINTR) => {}
            // Filesystems, or pairs of them, that cannot copy in the kernel.
            Err(libc::EXDEV | libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL) => {
                if buf.is_empty() {
                    buf = vec![0u8; BOUNCE];
                }
                let n = usize::try_from(len - done)
                    .unwrap_or(usize::MAX)
                    .min(buf.len());
                sys::pread_exact(src.as_raw_fd(), &mut buf[..n], offset + done)?;
                sys::pwrite_all(dst.as_raw_fd(), &buf[..n], offset + done)?;
                done += n as u64;
            }
            Err(e) => return Err(io::Error::from_raw_os_error(e)),
        }
    }
    Ok(())
}

/// Write zeros over `len` bytes at `offset` of `file`: punch a hole, or
/// write them where holes cannot be punched.
fn zero_range(file: &File, offset: u64, len: u64) -> io::Result<()> {
    let punched = u32::try_from(len)
        .ok()
        .map(|len| super::sync_io::file_discard_range(file, (offset, len)));
    if let Some(Ok(_)) = punched {
        return Ok(());
    }
    let zeros = vec![0u8; usize::try_from(len.min(BOUNCE as u64)).unwrap()];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(zeros.len() as u64);
        sys::pwrite_all(
            file.as_raw_fd(),
            &zeros[..usize::try_from(n).unwrap()],
            offset + done,
        )?;
        done += n;
    }
    Ok(())
}

/// `words` in ascending order, each once.
fn sorted_unique(words: &[usize]) -> Vec<usize> {
    let mut words = words.to_vec();
    words.sort_unstable();
    words.dedup();
    words
}

impl Overlay {
    /// An empty overlay for a drive of `size` bytes, in `dir`: the
    /// directory of the drive's backing file, as Firecracker opened it.
    /// (Not found from the open file: `/proc/self/fd` gives the path from
    /// the host's root, which a jailed Firecracker cannot reach.)
    pub fn create(dir: &Path, size: u64) -> io::Result<Self> {
        Self::over(tmpfile_in(dir)?, size)
    }

    /// An empty overlay in `file`, which is made `size` bytes long.
    fn over(file: File, size: u64) -> io::Result<Self> {
        sys::ftruncate(file.as_raw_fd(), size).map_err(io::Error::from_raw_os_error)?;
        let words = usize::try_from(size.div_ceil(CHUNK).div_ceil(64))
            .map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
        Ok(Self {
            file,
            size,
            dirty: vec![0; words],
            touched: Vec::new(),
            pending: Vec::new(),
        })
    }

    /// The drive's size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    fn is_dirty(&self, chunk: u64) -> bool {
        let chunk = usize::try_from(chunk).unwrap();
        self.dirty[chunk / 64] >> (chunk % 64) & 1 == 1
    }

    fn mark(&mut self, chunk: u64) {
        let chunk = usize::try_from(chunk).unwrap();
        let word = &mut self.dirty[chunk / 64];
        if *word == 0 {
            self.touched.push(chunk / 64);
        }
        *word |= 1 << (chunk % 64);
    }

    /// Mark every chunk `offset..offset + len` touches.
    fn mark_range(&mut self, offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        for chunk in offset / CHUNK..=(offset + len - 1) / CHUNK {
            self.mark(chunk);
        }
    }

    /// Chunks in the overlay.
    pub fn dirty_chunks(&self) -> u64 {
        self.touched
            .iter()
            .map(|w| u64::from(self.dirty[*w].count_ones()))
            .sum()
    }

    /// Forget every write: the drive reads as the backing file again.
    /// Returns how many bytes were in the overlay.
    pub fn clear(&mut self) -> u64 {
        let bytes = self.dirty_runs().iter().map(|(_, len)| len).sum();
        // Not `drain`, whose tail-moving drop is too large for Kani.
        for &w in &self.touched {
            self.dirty[w] = 0;
        }
        self.touched.clear();
        bytes
    }

    /// Split `offset..offset + len` into runs that each come wholly from
    /// the overlay (`true`) or the backing file: (offset, length, in overlay).
    pub fn runs(&self, offset: u64, len: u64) -> Vec<(u64, u64, bool)> {
        let mut runs: Vec<(u64, u64, bool)> = Vec::new();
        let end = offset + len;
        let mut pos = offset;
        while pos < end {
            let chunk = pos / CHUNK;
            let next = ((chunk + 1) * CHUNK).min(end);
            let dirty = self.is_dirty(chunk);
            match runs.last_mut() {
                Some((_, run_len, d)) if *d == dirty => *run_len += next - pos,
                _ => runs.push((pos, next - pos, dirty)),
            }
            pos = next;
        }
        runs
    }

    /// The dirty byte ranges of the whole drive: (offset, length).
    pub fn dirty_runs(&self) -> Vec<(u64, u64)> {
        let mut runs = Vec::new();
        self.for_each_dirty_run(|start, len| runs.push((start, len)));
        runs
    }

    /// Call `f` with each dirty byte range of the drive, in order, adjacent
    /// chunks merged: (offset, length).
    fn for_each_dirty_run(&self, mut f: impl FnMut(u64, u64)) {
        // The run being extended, passed on once a chunk does not continue it.
        let mut open: Option<(u64, u64)> = None;
        for w in sorted_unique(&self.touched) {
            let mut bits = self.dirty[w];
            while bits != 0 {
                let bit = u64::from(bits.trailing_zeros());
                bits &= bits - 1;
                let start = (w as u64 * 64 + bit) * CHUNK;
                let len = CHUNK.min(self.size - start);
                open = match open {
                    Some((s, l)) if s + l == start => Some((s, l + len)),
                    Some((s, l)) => {
                        f(s, l);
                        Some((start, len))
                    }
                    None => Some((start, len)),
                };
            }
        }
        if let Some((s, l)) = open {
            f(s, l);
        }
    }

    /// Copy chunk `chunk` from `base` into the overlay and mark it.
    fn copy_up(&mut self, base: &File, chunk: u64) -> io::Result<()> {
        let start = chunk * CHUNK;
        copy_range(base, &self.file, start, CHUNK.min(self.size - start))?;
        self.mark(chunk);
        Ok(())
    }

    /// Before writing `len` bytes at `offset` into the overlay: copy up
    /// any chunk the write covers only in part and that is not in the
    /// overlay yet.
    pub fn prepare_write(&mut self, base: &File, offset: u64, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        let end = offset + len;
        let (first, last) = (offset / CHUNK, (end - 1) / CHUNK);
        let head_partial = !offset.is_multiple_of(CHUNK);
        let tail_partial = end < ((last + 1) * CHUNK).min(self.size);
        if head_partial && !self.is_dirty(first) && !self.pending.contains(&first) {
            self.copy_up(base, first)?;
        }
        if tail_partial && !self.is_dirty(last) && !self.pending.contains(&last) {
            self.copy_up(base, last)?;
        }
        Ok(())
    }

    /// After `prepare_write` of a write that completes later (the Async
    /// engine): hold the chunks it touches that are not in the overlay, so
    /// they are marked only if it succeeds (`end_write`). Returns the
    /// chunks held, to give back to `end_write`.
    pub fn begin_write(&mut self, offset: u64, len: u64) -> Vec<u64> {
        let mut held = Vec::new();
        if len > 0 {
            for chunk in offset / CHUNK..=(offset + len - 1) / CHUNK {
                if !self.is_dirty(chunk) {
                    self.pending.push(chunk);
                    held.push(chunk);
                }
            }
        }
        held
    }

    /// The write `begin_write` held `held` for has completed, with `ok`
    /// whether it wrote all its bytes: mark what it wrote if it did.
    pub fn end_write(&mut self, offset: u64, len: u64, held: &[u64], ok: bool) {
        for chunk in held {
            if let Some(i) = self.pending.iter().position(|c| c == chunk) {
                self.pending.swap_remove(i);
            }
        }
        if ok {
            self.mark_range(offset, len);
        }
    }

    /// After writing `len` bytes at `offset` into the overlay.
    pub fn finish_write(&mut self, offset: u64, len: u64) {
        self.mark_range(offset, len);
    }

    /// Discard `len` bytes at `offset`: they read as zeros from now on.
    pub fn discard(&mut self, base: &File, offset: u64, len: u64) -> io::Result<()> {
        self.prepare_write(base, offset, len)?;
        zero_range(&self.file, offset, len)?;
        self.mark_range(offset, len);
        Ok(())
    }

    /// Write every chunk in the overlay into `dst` at its offset. Returns
    /// the bytes written.
    pub fn copy_dirty_to(&self, dst: &File) -> io::Result<u64> {
        let mut bytes = 0;
        for (offset, len) in self.dirty_runs() {
            copy_range(&self.file, dst, offset, len)?;
            bytes += len;
        }
        Ok(bytes)
    }

    /// Make the overlay's writes durable.
    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_data()
    }
}

/// Write the drive's current contents (`base`, with `overlay` over it) to
/// a new file at `path`, replacing any file there. The backing file is
/// reflinked where the filesystem can, else copied with its holes kept;
/// then the overlay's chunks are written over it. Returns the bytes taken
/// from the overlay.
pub fn write_out(
    base: &File,
    overlay: Option<&Overlay>,
    size: u64,
    path: &Path,
    sync: bool,
) -> io::Result<u64> {
    let dst = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    let bytes = write_out_to(base, overlay, size, &dst)?;
    if sync {
        dst.sync_all()?;
    }
    Ok(bytes)
}

/// [`write_out`] into the empty file `dst`.
fn write_out_to(base: &File, overlay: Option<&Overlay>, size: u64, dst: &File) -> io::Result<u64> {
    let os_err = io::Error::from_raw_os_error;
    if sys::ficlone(dst.as_raw_fd(), base.as_raw_fd()).is_err() {
        sys::ftruncate(dst.as_raw_fd(), size).map_err(os_err)?;
        let mut offset = 0u64;
        while offset < size {
            let data = match sys::seek_data(base.as_raw_fd(), offset) {
                Ok(data) => data,
                Err(libc::ENXIO) => break,
                // No SEEK_DATA (a block device): copy it all.
                Err(libc::EINVAL) => {
                    copy_range(base, dst, offset, size - offset)?;
                    break;
                }
                Err(e) => return Err(os_err(e)),
            };
            if data >= size {
                break;
            }
            let hole = sys::seek_hole(base.as_raw_fd(), data)
                .map_err(os_err)?
                .min(size);
            // A hole the kernel reports at or before its data would not
            // move the loop on.
            if hole <= data {
                return Err(io::Error::from(ErrorKind::InvalidData));
            }
            copy_range(base, dst, data, hole - data)?;
            offset = hole;
        }
    }
    sys::ftruncate(dst.as_raw_fd(), size).map_err(os_err)?;
    match overlay {
        Some(overlay) => overlay.copy_dirty_to(dst),
        None => Ok(0),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileExt;

    use vmm_sys_util::tempfile::TempFile;

    use super::*;

    const SIZE: u64 = 10 * CHUNK + 512;

    fn base() -> (TempFile, File) {
        let tmp = TempFile::new().unwrap();
        let file = tmp.as_file().try_clone().unwrap();
        let data: Vec<u8> = (0..SIZE).map(|i| (i / 512 % 0x80) as u8 | 0x80).collect();
        file.write_all_at(&data, 0).unwrap();
        (tmp, file)
    }

    /// A whole-chunk write marks its chunks only when it succeeds, and a
    /// write that covers one in part meanwhile does not copy it up.
    #[test]
    fn test_end_write_marks_only_on_success() {
        let (_tmp, base) = base();
        let mut ov = Overlay::create(&dir(), SIZE).unwrap();
        ov.prepare_write(&base, CHUNK, CHUNK).unwrap();
        let held = ov.begin_write(CHUNK, CHUNK);
        assert_eq!(held, vec![1]);
        assert!(!ov.is_dirty(1));
        ov.prepare_write(&base, CHUNK + 512, 512).unwrap();
        assert!(!ov.is_dirty(1));
        ov.end_write(CHUNK, CHUNK, &held, false);
        assert!(!ov.is_dirty(1));
        assert!(ov.pending.is_empty());

        let held = ov.begin_write(CHUNK, CHUNK);
        ov.end_write(CHUNK, CHUNK, &held, true);
        assert!(ov.is_dirty(1));
        assert!(ov.pending.is_empty());
    }

    /// The directory test drives are made in.
    fn dir() -> std::path::PathBuf {
        std::env::temp_dir()
    }

    /// The drive as the overlay presents it.
    fn view(base: &File, ov: &Overlay, offset: u64, len: u64) -> Vec<u8> {
        let mut out = vec![0u8; usize::try_from(len).unwrap()];
        let mut at = 0;
        for (off, run, dirty) in ov.runs(offset, len) {
            let n = usize::try_from(run).unwrap();
            let src = if dirty { &ov.file } else { base };
            src.read_exact_at(&mut out[at..at + n], off).unwrap();
            at += n;
        }
        out
    }

    fn write(base: &File, ov: &mut Overlay, offset: u64, data: &[u8]) {
        ov.prepare_write(base, offset, data.len() as u64).unwrap();
        ov.file.write_all_at(data, offset).unwrap();
        ov.finish_write(offset, data.len() as u64);
    }

    #[test]
    fn test_overlay_partial_writes_and_clear() {
        let (_tmp, base) = base();
        let before = view(&base, &Overlay::create(&dir(), SIZE).unwrap(), 0, SIZE);
        let mut ov = Overlay::create(&dir(), SIZE).unwrap();
        let mut expect = before.clone();

        // A sector in the middle of chunk 1, a write across chunks 3-5, and
        // the short last chunk.
        for (offset, len, byte) in [
            (CHUNK + 512, 512, 1u8),
            (3 * CHUNK + 100, 2 * CHUNK, 2),
            (10 * CHUNK, 512, 3),
        ] {
            let len = usize::try_from(len).unwrap();
            let data = vec![byte; len];
            write(&base, &mut ov, offset, &data);
            let o = usize::try_from(offset).unwrap();
            expect[o..o + len].copy_from_slice(&data);
        }
        assert_eq!(view(&base, &ov, 0, SIZE), expect);
        assert_eq!(ov.dirty_chunks(), 1 + 3 + 1);
        // The backing file is untouched.
        let mut raw = vec![0u8; usize::try_from(SIZE).unwrap()];
        base.read_exact_at(&mut raw, 0).unwrap();
        assert_eq!(raw, before);

        assert_eq!(ov.clear(), 4 * CHUNK + 512);
        assert_eq!(ov.dirty_chunks(), 0);
        assert_eq!(view(&base, &ov, 0, SIZE), before);
    }

    #[test]
    fn test_overlay_discard_and_runs() {
        let (_tmp, base) = base();
        let mut ov = Overlay::create(&dir(), SIZE).unwrap();
        ov.discard(&base, 2 * CHUNK + 1024, CHUNK).unwrap();
        let got = view(&base, &ov, 2 * CHUNK, 2 * CHUNK);
        let mut raw = vec![0u8; usize::try_from(2 * CHUNK).unwrap()];
        base.read_exact_at(&mut raw, 2 * CHUNK).unwrap();
        raw[1024..1024 + usize::try_from(CHUNK).unwrap()].fill(0);
        assert_eq!(got, raw);
        assert_eq!(
            ov.runs(CHUNK, 4 * CHUNK),
            vec![
                (CHUNK, CHUNK, false),
                (2 * CHUNK, 2 * CHUNK, true),
                (4 * CHUNK, CHUNK, false)
            ]
        );
        assert_eq!(ov.dirty_runs(), vec![(2 * CHUNK, 2 * CHUNK)]);
    }

    #[test]
    fn test_write_out() {
        let (_tmp, base) = base();
        let mut ov = Overlay::create(&dir(), SIZE).unwrap();
        write(&base, &mut ov, 5 * CHUNK, &vec![9u8; 512]);
        let out = TempFile::new().unwrap();
        let bytes = write_out(&base, Some(&ov), SIZE, out.as_path(), false).unwrap();
        assert_eq!(bytes, CHUNK);
        let mut got = vec![0u8; usize::try_from(SIZE).unwrap()];
        File::open(out.as_path())
            .unwrap()
            .read_exact_at(&mut got, 0)
            .unwrap();
        assert_eq!(got, view(&base, &ov, 0, SIZE));
        assert_eq!(std::fs::metadata(out.as_path()).unwrap().len(), SIZE);

        // Flattening into the backing file gives the same drive.
        ov.copy_dirty_to(&base).unwrap();
        ov.clear();
        assert_eq!(view(&base, &ov, 0, SIZE), got);
    }
}

/// Kani harnesses for the overlay's chunk tracking and its file I/O, with
/// the system calls stubbed (`crate::utils::sys::stubs`). Files are
/// descriptors only the stubs see: a harness forgets them, as closing one
/// is a foreign call.
#[cfg(kani)]
#[allow(dead_code)] // Avoid warning when using stubs.
pub(crate) mod verification {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::devices::virtio::block::virtio::io::sync_io;

    /// A file only the stubs see.
    pub(crate) fn any_file() -> File {
        // SAFETY: the descriptor is only passed to stubbed calls, and the
        // harness forgets the `File`.
        unsafe { File::from_raw_fd(kani::any_where(|fd| *fd >= 0)) }
    }

    /// An overlay of a drive of `size` bytes, at most 64 chunks, with any
    /// chunks in it.
    pub(crate) fn any_overlay(size: u64) -> Overlay {
        let chunks = size.div_ceil(CHUNK);
        assert!(chunks <= 64);
        let mask = if chunks == 64 {
            u64::MAX
        } else {
            (1 << chunks) - 1
        };
        let word = kani::any::<u64>() & mask;
        // Room for a few more words, so that marking chunks never grows the
        // vector: CBMC handles growing a vector a symbolic number of times
        // badly (it ran out of memory, or crashed).
        let mut touched = Vec::with_capacity(4);
        if word != 0 {
            touched.push(0);
        }
        Overlay {
            file: any_file(),
            size,
            // Always one word, even for an empty drive (where `over` makes
            // none): a vector whose length depends on `size` makes CBMC's
            // problem far too large. Nothing reads a word past the drive.
            dirty: vec![word],
            touched,
            pending: Vec::new(),
        }
    }

    /// The drive size the `copy_range` model checks copies against.
    static SIZE: AtomicU64 = AtomicU64::new(0);

    /// Model of `copy_range` for harnesses of its callers: every copy lies
    /// within the drive; it may fail.
    fn copy_range_within(_src: &File, _dst: &File, offset: u64, len: u64) -> io::Result<()> {
        assert!(offset <= SIZE.load(Ordering::Relaxed));
        assert!(len <= SIZE.load(Ordering::Relaxed) - offset);
        if kani::any() {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(sys::stubs::any_errno()))
        }
    }

    /// Words the harnesses that stub `sorted_unique` use: `0..WORDS`.
    const WORDS: usize = 2;

    /// Model of `sorted_unique`, whose std sort is far too large for CBMC,
    /// for words below `WORDS`: each such word that occurs, in order.
    fn sorted_unique_model(words: &[usize]) -> Vec<usize> {
        assert!(words.iter().all(|w| *w < WORDS));
        let mut out = Vec::with_capacity(WORDS);
        for w in 0..WORDS {
            if words.iter().any(|x| *x == w) {
                out.push(w);
            }
        }
        out
    }

    /// Model of `Overlay::copy_dirty_to` for `write_out_to`'s harness: it
    /// copies the overlay's bytes or fails. `verify_mark_and_clear` and
    /// `verify_copy_range` cover its parts.
    fn copy_dirty_to_model(ov: &Overlay, _dst: &File) -> io::Result<u64> {
        if kani::any() {
            Ok(kani::any_where(|n| *n <= ov.size))
        } else {
            Err(io::Error::from_raw_os_error(libc::EIO))
        }
    }

    /// Model of `sync_io::file_discard_range`: punches the hole or fails.
    fn file_discard_range(_file: &File, range: (u64, u32)) -> io::Result<u32> {
        if kani::any() {
            Ok(range.1)
        } else {
            Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
        }
    }

    /// Model of `sys::open_tmpfile` for a filesystem with `O_TMPFILE`: the
    /// named fallback opens a path, which Kani cannot run.
    fn open_tmpfile(_dir: &std::ffi::CStr) -> sys::SysResult<std::os::fd::RawFd> {
        if kani::any() {
            Ok(kani::any_where(|fd| *fd >= 0))
        } else {
            Err(kani::any_where(|e: &i32| {
                *e > 0 && !matches!(*e, libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL)
            }))
        }
    }

    /// The runs of a range tile it exactly, in order, alternate between the
    /// overlay and the backing file, and each run's chunks are all where
    /// the run says.
    #[kani::proof]
    #[kani::solver(cadical)]
    #[kani::unwind(5)]
    fn verify_runs() {
        let size: u64 = kani::any_where(|s| *s <= 3 * CHUNK);
        let ov = any_overlay(size);
        let offset: u64 = kani::any_where(|o| *o <= size);
        let len: u64 = kani::any_where(|l| *l <= size - offset);
        let runs = ov.runs(offset, len);
        let mut pos = offset;
        for (i, &(start, run_len, in_overlay)) in runs.iter().enumerate() {
            assert_eq!(start, pos);
            assert!(run_len > 0);
            if i > 0 {
                assert_ne!(runs[i - 1].2, in_overlay);
            }
            for chunk in start / CHUNK..=(start + run_len - 1) / CHUNK {
                assert_eq!(ov.is_dirty(chunk), in_overlay);
            }
            pos += run_len;
        }
        assert_eq!(pos, offset + len);
        kani::cover!(runs.len() == 3, "three runs");
        std::mem::forget(ov);
    }

    /// Marking a write sets the bit of every chunk it touches, in whichever
    /// word, and keeps `touched` listing every nonzero word, which is what
    /// lets `clear` forget them all.
    #[kani::proof]
    #[kani::unwind(4)]
    fn verify_mark() {
        // Three words of chunks, the last chunk short: a write may cross a
        // word boundary.
        let size: u64 = 129 * CHUNK + 512;
        let mut ov = Overlay {
            file: any_file(),
            size,
            dirty: vec![0; 3],
            // Room for every word, so marking never grows the vector.
            touched: Vec::with_capacity(8),
            pending: Vec::new(),
        };
        let offset: u64 = kani::any_where(|o| *o < size);
        let len: u64 = kani::any_where(|l| *l <= CHUNK + 1 && *l <= size - offset);
        ov.finish_write(offset, len);
        let chunk: u64 = kani::any_where(|c| *c < size.div_ceil(CHUNK));
        let touches = len > 0 && chunk * CHUNK < offset + len && offset < (chunk + 1) * CHUNK;
        assert_eq!(ov.is_dirty(chunk), touches);
        for w in 0..3 {
            if ov.dirty[w] != 0 {
                // Not `contains`: std's search for integers is too large for
                // CBMC.
                assert!(ov.touched.iter().any(|t| *t == w));
            }
        }
        kani::cover!(ov.touched.len() == 2, "crosses a word");
        std::mem::forget(ov);
    }

    /// Any bitmap of two words, the last chunk short, with up to one chunk
    /// dirty in each word (enough for a run across the word boundary, two
    /// runs, and the short last chunk), and `touched` listing both words
    /// in any order, one of them twice.
    fn any_two_words() -> Overlay {
        let size: u64 = 65 * CHUNK + 512;
        let mut dirty = vec![0u64; 2];
        for word in &mut dirty {
            if kani::any() {
                *word |= 1 << kani::any_where(|b: &u32| *b < 64);
            }
        }
        dirty[1] &= 0b11;
        let mut touched = Vec::with_capacity(4);
        for w in [kani::any_where(|w: &usize| *w < 2), 0, 1] {
            touched.push(w);
        }
        Overlay {
            file: any_file(),
            size,
            dirty,
            touched,
            pending: Vec::new(),
        }
    }

    /// The dirty runs are exactly the dirty chunks, merged into runs that
    /// do not touch, in order and within the drive, whatever order
    /// `touched` lists words in and however often. Checked on each run as
    /// it is produced: a vector of them makes CBMC's problem far too large.
    #[kani::proof]
    #[kani::stub(sorted_unique, sorted_unique_model)]
    #[kani::unwind(5)]
    fn verify_dirty_runs() {
        let ov = any_two_words();
        let chunk: u64 = kani::any_where(|c| *c < ov.size.div_ceil(CHUNK));
        let (mut end, mut n, mut listed, mut last_short) = (None::<u64>, 0, false, false);
        let mut total = 0;
        ov.for_each_dirty_run(|start, len| {
            // In order, not touching the previous run (it would have been
            // merged), starting on a chunk.
            assert!(end.is_none_or(|e| start > e));
            assert!(start.is_multiple_of(CHUNK));
            assert!(len > 0 && start + len <= ov.size);
            // Whole chunks, but for the drive's short last one.
            assert!(len.is_multiple_of(CHUNK) || start + len == ov.size);
            listed |= start <= chunk * CHUNK && chunk * CHUNK < start + len;
            last_short |= start + len == ov.size;
            end = Some(start + len);
            n += 1;
            total += len;
        });
        assert_eq!(ov.is_dirty(chunk), listed);
        kani::cover!(n == 2, "two runs");
        kani::cover!(n == 1 && total == 2 * CHUNK, "merges two chunks");
        kani::cover!(last_short, "short last chunk");
        std::mem::forget(ov);
    }

    /// Model of `Overlay::dirty_runs` for `clear`'s harness: at most one
    /// run. `verify_dirty_runs` covers the real one.
    fn dirty_runs_model(_ov: &Overlay) -> Vec<(u64, u64)> {
        let mut runs = Vec::with_capacity(1);
        if kani::any() {
            runs.push((0, kani::any_where(|l| *l <= CHUNK)));
        }
        runs
    }

    /// `clear` forgets every chunk and returns the bytes `dirty_runs` lists.
    #[kani::proof]
    #[kani::stub(Overlay::dirty_runs, dirty_runs_model)]
    #[kani::unwind(5)]
    fn verify_clear() {
        let mut ov = any_two_words();
        let bytes = ov.clear();
        assert!(bytes <= CHUNK);
        assert!(ov.dirty.iter().all(|w| *w == 0));
        assert!(ov.touched.is_empty());
        assert_eq!(ov.dirty_chunks(), 0);
        kani::cover!(bytes > 0, "clears");
        std::mem::forget(ov);
    }

    /// Before a write, every chunk it covers in part is in the overlay
    /// (copied up from within the drive); no chunk leaves the overlay.
    #[kani::proof]
    #[kani::solver(cadical)]
    #[kani::unwind(5)]
    #[kani::stub(copy_range, copy_range_within)]
    fn verify_prepare_write() {
        let size: u64 = kani::any_where(|s| *s <= 3 * CHUNK);
        SIZE.store(size, Ordering::Relaxed);
        let base = any_file();
        let mut ov = any_overlay(size);
        let was = ov.dirty.first().copied().unwrap_or(0);
        let offset: u64 = kani::any_where(|o| *o <= size);
        let len: u64 = kani::any_where(|l| *l <= size - offset);
        let res = ov.prepare_write(&base, offset, len);
        let now = ov.dirty.first().copied().unwrap_or(0);
        assert_eq!(now & was, was);
        if res.is_ok() && len > 0 {
            let end = offset + len;
            if !offset.is_multiple_of(CHUNK) {
                assert!(ov.is_dirty(offset / CHUNK));
            }
            if !end.is_multiple_of(CHUNK) && end < size {
                assert!(ov.is_dirty((end - 1) / CHUNK));
            }
        }
        kani::cover!(res.is_ok() && now != was, "copies up");
        std::mem::forget(ov);
        std::mem::forget(base);
    }

    /// `copy_range` terminates and handles every result the kernel gives,
    /// through `copy_file_range` or the bounce buffer.
    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(sys::copy_file_range, sys::stubs::copy_file_range)]
    #[kani::stub(sys::pread, sys::stubs::pread)]
    #[kani::stub(sys::pwrite, sys::stubs::pwrite)]
    fn verify_copy_range() {
        let (src, dst) = (any_file(), any_file());
        let offset: u64 = kani::any_where(|o| *o <= i64::MAX as u64 / 2);
        let len: u64 = kani::any_where(|l| *l <= BOUNCE as u64 + 1);
        let res = copy_range(&src, &dst, offset, len);
        kani::cover!(
            res.is_ok() && len > BOUNCE as u64,
            "copies more than a buffer"
        );
        std::mem::forget(src);
        std::mem::forget(dst);
    }

    /// `zero_range` writes within its range, a buffer at a time, where it
    /// cannot punch a hole.
    ///
    /// The bound covers the worst case: at most three buffers, each written
    /// one byte per call, plus one `EINTR`.
    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::stub(sync_io::file_discard_range, file_discard_range)]
    #[kani::stub(sys::pwrite, sys::stubs::pwrite)]
    fn verify_zero_range() {
        let file = any_file();
        let offset: u64 = kani::any_where(|o| *o <= i64::MAX as u64 / 2);
        let len: u64 = kani::any_where(|l| *l <= 2 * BOUNCE as u64 + 1);
        let res = zero_range(&file, offset, len);
        kani::cover!(
            res.is_ok() && len > BOUNCE as u64,
            "writes more than a buffer"
        );
        std::mem::forget(file);
    }

    /// Writing a drive out copies only within the drive, terminates
    /// whatever `SEEK_DATA` and `SEEK_HOLE` return, and copies the
    /// overlay's chunks over it.
    #[kani::proof]
    #[kani::stub(Overlay::copy_dirty_to, copy_dirty_to_model)]
    #[kani::solver(cadical)]
    #[kani::unwind(6)]
    #[kani::stub(copy_range, copy_range_within)]
    #[kani::stub(sys::ficlone, sys::stubs::ficlone)]
    #[kani::stub(sys::ftruncate, sys::stubs::ftruncate)]
    #[kani::stub(sys::seek_data, sys::stubs::seek_data)]
    #[kani::stub(sys::seek_hole, sys::stubs::seek_hole)]
    fn verify_write_out_to() {
        let size: u64 = kani::any_where(|s| *s <= 3);
        SIZE.store(size, Ordering::Relaxed);
        let (base, dst) = (any_file(), any_file());
        let overlay = if kani::any() {
            Some(any_overlay(size))
        } else {
            None
        };
        let res = write_out_to(&base, overlay.as_ref(), size, &dst);
        kani::cover!(res.is_ok() && size > 0, "writes out");
        std::mem::forget(overlay);
        std::mem::forget(base);
        std::mem::forget(dst);
    }

    /// The descriptor `O_TMPFILE` opens becomes the overlay's file.
    #[kani::proof]
    #[kani::stub(sys::open_tmpfile, open_tmpfile)]
    fn verify_tmpfile_in() {
        let res = tmpfile_in(Path::new("/tmp"));
        kani::cover!(res.is_ok(), "opens");
        std::mem::forget(res);
    }

    /// `ftruncate` that succeeds. On failure `over` only drops the file,
    /// whose `close` Kani cannot run.
    fn ftruncate_ok(_fd: std::os::fd::RawFd, _len: u64) -> sys::SysResult<()> {
        Ok(())
    }

    /// `over` sizes the file and the bitmap for the drive.
    #[kani::proof]
    #[kani::stub(sys::ftruncate, ftruncate_ok)]
    fn verify_over() {
        let size: u64 = kani::any_where(|s| *s <= 130 * CHUNK);
        let res = Overlay::over(any_file(), size);
        if let Ok(ov) = &res {
            assert_eq!(ov.size(), size);
            assert!(ov.dirty.len() as u64 * 64 * CHUNK >= size);
            assert_eq!(ov.dirty_chunks(), 0);
        }
        kani::cover!(res.is_ok() && size > 0, "creates");
        std::mem::forget(res);
    }
}
