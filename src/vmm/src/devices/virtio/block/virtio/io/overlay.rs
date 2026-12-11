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
use std::os::unix::fs::FileExt;
use std::path::Path;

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
}

/// An unnamed file in `dir`, or, where the filesystem has no `O_TMPFILE`, a
/// named one unlinked at once.
fn tmpfile_in(dir: &Path) -> io::Result<File> {
    let cdir = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
    // SAFETY: `cdir` is a valid C string; the result is checked.
    let fd = unsafe {
        libc::open(
            cdir.as_ptr(),
            libc::O_TMPFILE | libc::O_RDWR | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd >= 0 {
        // SAFETY: `fd` was just opened and nothing else owns it.
        return Ok(unsafe { File::from_raw_fd(fd) });
    }
    let err = io::Error::last_os_error();
    if !matches!(
        err.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL)
    ) {
        return Err(err);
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

/// The directory holding the open file `file`.
fn dir_of(file: &File) -> io::Result<std::path::PathBuf> {
    let real = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    Ok(real
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .to_path_buf())
}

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
        // SAFETY: both fds are valid open files; the offsets are ours.
        let n = unsafe {
            libc::copy_file_range(
                src.as_raw_fd(),
                &mut off_in,
                dst.as_raw_fd(),
                &mut off_out,
                want,
                0,
            )
        };
        if n > 0 {
            done += n.unsigned_abs() as u64;
            continue;
        }
        if n == 0 {
            return Err(io::Error::from(ErrorKind::UnexpectedEof));
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            // Filesystems, or pairs of them, that cannot copy in the kernel.
            Some(libc::EXDEV | libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL) => {
                if buf.is_empty() {
                    buf = vec![0u8; 1 << 20];
                }
                let n = usize::try_from(len - done)
                    .unwrap_or(usize::MAX)
                    .min(buf.len());
                src.read_exact_at(&mut buf[..n], offset + done)?;
                dst.write_all_at(&buf[..n], offset + done)?;
                done += n as u64;
            }
            _ => return Err(err),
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
    let zeros = vec![0u8; usize::try_from(len.min(1 << 20)).unwrap()];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(zeros.len() as u64);
        file.write_all_at(&zeros[..usize::try_from(n).unwrap()], offset + done)?;
        done += n;
    }
    Ok(())
}

impl Overlay {
    /// An empty overlay for a drive of `size` bytes backed by `base`, in
    /// `base`'s directory.
    pub fn create(base: &File, size: u64) -> io::Result<Self> {
        let file = tmpfile_in(&dir_of(base)?)?;
        file.set_len(size)?;
        let words = usize::try_from(size.div_ceil(CHUNK).div_ceil(64))
            .map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
        Ok(Self {
            file,
            size,
            dirty: vec![0; words],
            touched: Vec::new(),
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
        for w in self.touched.drain(..) {
            self.dirty[w] = 0;
        }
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
        let mut words = self.touched.clone();
        words.sort_unstable();
        words.dedup();
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for w in words {
            let mut bits = self.dirty[w];
            while bits != 0 {
                let bit = u64::from(bits.trailing_zeros());
                bits &= bits - 1;
                let start = (w as u64 * 64 + bit) * CHUNK;
                let len = CHUNK.min(self.size - start);
                match runs.last_mut() {
                    Some((s, l)) if *s + *l == start => *l += len,
                    _ => runs.push((start, len)),
                }
            }
        }
        runs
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
        if head_partial && !self.is_dirty(first) {
            self.copy_up(base, first)?;
        }
        if tail_partial && !self.is_dirty(last) {
            self.copy_up(base, last)?;
        }
        Ok(())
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

/// `FICLONE` from linux/fs.h: `_IOW(0x94, 9, int)`.
const FICLONE: libc::c_ulong = 0x4004_9409;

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
    // SAFETY: both fds are valid open files; the result is checked.
    let cloned = unsafe { libc::ioctl(dst.as_raw_fd(), FICLONE as _, base.as_raw_fd()) } == 0;
    if !cloned {
        dst.set_len(size)?;
        let mut offset = 0u64;
        while offset < size {
            let off = libc::off_t::try_from(offset)
                .map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
            // SAFETY: `base` is a valid fd; the result is checked.
            let data = unsafe { libc::lseek(base.as_raw_fd(), off, libc::SEEK_DATA) };
            if data < 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::ENXIO) => break,
                    // No SEEK_DATA (a block device): copy it all.
                    Some(libc::EINVAL) => {
                        copy_range(base, &dst, offset, size - offset)?;
                        break;
                    }
                    _ => return Err(err),
                }
            }
            // SAFETY: as above.
            let hole = unsafe { libc::lseek(base.as_raw_fd(), data, libc::SEEK_HOLE) };
            if hole < 0 {
                return Err(io::Error::last_os_error());
            }
            // Both are non-negative: checked above.
            let (data, hole) = (data.cast_unsigned(), hole.cast_unsigned().min(size));
            if data >= size {
                break;
            }
            copy_range(base, &dst, data, hole - data)?;
            offset = hole;
        }
    }
    dst.set_len(size)?;
    let bytes = match overlay {
        Some(overlay) => overlay.copy_dirty_to(&dst)?,
        None => 0,
    };
    if sync {
        dst.sync_all()?;
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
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
        let before = view(&base, &Overlay::create(&base, SIZE).unwrap(), 0, SIZE);
        let mut ov = Overlay::create(&base, SIZE).unwrap();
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
        let mut ov = Overlay::create(&base, SIZE).unwrap();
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
        let mut ov = Overlay::create(&base, SIZE).unwrap();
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
