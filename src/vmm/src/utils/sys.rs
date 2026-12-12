// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Thin wrappers over the system calls in-place reset (`crate::reset`) and
//! the drive overlay make, each returning the errno on failure.
//!
//! They exist so that the code calling them can be verified with Kani: Kani
//! cannot run or stub a foreign function, but it can stub these. Under Kani
//! each is replaced by a model of the kernel (the `stubs` module) that
//! touches the first and last byte of every buffer it is given, so that a
//! harness fails if the caller passes memory it does not own, and that
//! returns any result the kernel could.

use std::ffi::CStr;
use std::os::fd::RawFd;

// KVM_CLEAR_DIRTY_LOG and KVM_ENABLE_CAP on the VM fd: kvm-ioctls has no
// wrapper for the first on aarch64; these are the uapi definitions.
#[allow(missing_docs)]
mod dirty_log_ioctls {
    use kvm_bindings::{KVMIO, kvm_clear_dirty_log, kvm_enable_cap};
    vmm_sys_util::ioctl_iow_nr!(KVM_ENABLE_CAP, KVMIO, 0xa3, kvm_enable_cap);
    vmm_sys_util::ioctl_iowr_nr!(KVM_CLEAR_DIRTY_LOG, KVMIO, 0xc0, kvm_clear_dirty_log);
}

/// The result of a system call: its value, or the errno.
pub(crate) type SysResult<T> = Result<T, i32>;

fn errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// `open(dir, O_TMPFILE | O_RDWR | O_CLOEXEC, 0600)`: an unnamed file in
/// `dir`. The caller owns the descriptor returned.
pub(crate) fn open_tmpfile(dir: &CStr) -> SysResult<RawFd> {
    // SAFETY: `dir` is a valid C string; the result is checked.
    let fd = unsafe {
        libc::open(
            dir.as_ptr(),
            libc::O_TMPFILE | libc::O_RDWR | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 { Err(errno()) } else { Ok(fd) }
}

/// `copy_file_range`, advancing both offsets by the bytes copied.
pub(crate) fn copy_file_range(
    fd_in: RawFd,
    off_in: &mut libc::loff_t,
    fd_out: RawFd,
    off_out: &mut libc::loff_t,
    len: usize,
) -> SysResult<usize> {
    // Made as a raw system call, not through libc's `copy_file_range`. In
    // the static musl release build that call ended up as a reference to
    // an undefined weak symbol (std uses `copy_file_range` as a weak
    // symbol), which the linker resolved by replacing the call with a
    // `nop`: the "result" was whatever was in the return register, the
    // source descriptor, taken as a byte count.
    // SAFETY: the offsets are valid for reads and writes; the result is
    // checked.
    let n = unsafe {
        libc::syscall(
            libc::SYS_copy_file_range,
            fd_in,
            std::ptr::from_mut(off_in),
            fd_out,
            std::ptr::from_mut(off_out),
            len,
            0u32,
        )
    };
    usize::try_from(n).map_err(|_| errno())
}

/// `pread` of `buf.len()` bytes at `offset`.
pub(crate) fn pread(fd: RawFd, buf: &mut [u8], offset: u64) -> SysResult<usize> {
    let off = libc::off_t::try_from(offset).map_err(|_| libc::EINVAL)?;
    // SAFETY: `buf` is valid for writes of its length; the result is checked.
    let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), off) };
    usize::try_from(n).map_err(|_| errno())
}

/// `pwrite` of `buf` at `offset`.
pub(crate) fn pwrite(fd: RawFd, buf: &[u8], offset: u64) -> SysResult<usize> {
    let off = libc::off_t::try_from(offset).map_err(|_| libc::EINVAL)?;
    // SAFETY: `buf` is valid for reads of its length; the result is checked.
    let n = unsafe { libc::pwrite(fd, buf.as_ptr().cast(), buf.len(), off) };
    usize::try_from(n).map_err(|_| errno())
}

/// Fill `buf` from `offset`, retrying short reads and `EINTR`.
pub(crate) fn pread_exact(fd: RawFd, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    let mut done = 0;
    // Each call's result, declared out of the loop so that its loop
    // contract (Kani) can name everything the loop writes.
    #[allow(unused_assignments)]
    let mut res: SysResult<usize> = Ok(0);
    #[cfg_attr(kani, kani::loop_invariant(done <= buf.len()))]
    #[cfg_attr(kani, kani::loop_modifies(&done, &res, &stubs::EINTR_LEFT, std::ptr::slice_from_raw_parts(buf.as_ptr(), buf.len())))]
    while done < buf.len() {
        res = pread(fd, &mut buf[done..], offset + done as u64);
        match res {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => done += n,
            Err(libc::EINTR) => {}
            Err(e) => return Err(std::io::Error::from_raw_os_error(e)),
        }
    }
    Ok(())
}

/// Write all of `buf` at `offset`, retrying short writes and `EINTR`.
pub(crate) fn pwrite_all(fd: RawFd, buf: &[u8], offset: u64) -> std::io::Result<()> {
    let mut done = 0;
    // As in `pread_exact`.
    #[allow(unused_assignments)]
    let mut res: SysResult<usize> = Ok(0);
    #[cfg_attr(kani, kani::loop_invariant(done <= buf.len()))]
    #[cfg_attr(kani, kani::loop_modifies(&done, &res, &stubs::EINTR_LEFT))]
    while done < buf.len() {
        res = pwrite(fd, &buf[done..], offset + done as u64);
        match res {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => done += n,
            Err(libc::EINTR) => {}
            Err(e) => return Err(std::io::Error::from_raw_os_error(e)),
        }
    }
    Ok(())
}

/// `read` into `buf`.
pub(crate) fn read(fd: RawFd, buf: &mut [u8]) -> SysResult<usize> {
    // SAFETY: `buf` is valid for writes of its length; the result is checked.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    usize::try_from(n).map_err(|_| errno())
}

/// `ioctl(dst, FICLONE, src)`: make `dst` a reflink of `src`.
pub(crate) fn ficlone(dst: RawFd, src: RawFd) -> SysResult<()> {
    /// `FICLONE` from linux/fs.h: `_IOW(0x94, 9, int)`.
    const FICLONE: libc::c_ulong = 0x4004_9409;
    // SAFETY: FICLONE takes the source descriptor by value; the result is
    // checked.
    let ret = unsafe { libc::ioctl(dst, FICLONE as _, src) };
    if ret < 0 { Err(errno()) } else { Ok(()) }
}

/// `lseek(fd, offset, SEEK_DATA)`: the first data byte at or after
/// `offset`; `ENXIO` if there is none.
pub(crate) fn seek_data(fd: RawFd, offset: u64) -> SysResult<u64> {
    seek(fd, offset, libc::SEEK_DATA)
}

/// `lseek(fd, offset, SEEK_HOLE)`: the first hole at or after `offset`
/// (the end of the file counts as one).
pub(crate) fn seek_hole(fd: RawFd, offset: u64) -> SysResult<u64> {
    seek(fd, offset, libc::SEEK_HOLE)
}

fn seek(fd: RawFd, offset: u64, whence: libc::c_int) -> SysResult<u64> {
    let off = libc::off_t::try_from(offset).map_err(|_| libc::EINVAL)?;
    // SAFETY: lseek has no memory effects; the result is checked.
    let ret = unsafe { libc::lseek(fd, off, whence) };
    u64::try_from(ret).map_err(|_| errno())
}

/// `ftruncate(fd, len)`.
pub(crate) fn ftruncate(fd: RawFd, len: u64) -> SysResult<()> {
    let len = libc::off_t::try_from(len).map_err(|_| libc::EINVAL)?;
    // SAFETY: no memory effects; the result is checked.
    if unsafe { libc::ftruncate(fd, len) } < 0 {
        Err(errno())
    } else {
        Ok(())
    }
}

/// A fresh read-only `MAP_SHARED | MAP_NORESERVE` mapping of `len` bytes
/// of `fd` at `offset`. The caller owns it (see [`munmap`]).
pub(crate) fn mmap_read_shared(fd: RawFd, offset: u64, len: usize) -> SysResult<*const u8> {
    let off = libc::off_t::try_from(offset).map_err(|_| libc::EINVAL)?;
    // SAFETY: a new mapping at an address the kernel picks touches no
    // existing memory; the result is checked.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED | libc::MAP_NORESERVE,
            fd,
            off,
        )
    };
    if ptr == libc::MAP_FAILED {
        Err(errno())
    } else {
        Ok(ptr.cast())
    }
}

/// `munmap(ptr, len)`.
///
/// # Safety
///
/// `ptr..ptr + len` must be a mapping the caller owns and no longer uses.
pub(crate) unsafe fn munmap(ptr: *const u8, len: usize) {
    // SAFETY: the caller's contract.
    unsafe { libc::munmap(ptr.cast_mut().cast(), len) };
}

/// `madvise(ptr, len, MADV_DONTNEED)`: drop the pages; the next access
/// faults them in again.
///
/// # Safety
///
/// `ptr..ptr + len` must be page-aligned memory the caller owns and does not
/// otherwise use while this runs: its contents may change.
pub(crate) unsafe fn madvise_dontneed(ptr: *mut u8, len: usize) -> SysResult<()> {
    // SAFETY: the caller's contract.
    if unsafe { libc::madvise(ptr.cast(), len, libc::MADV_DONTNEED) } != 0 {
        Err(errno())
    } else {
        Ok(())
    }
}

/// `KVM_CLEAR_DIRTY_LOG` for pages `0..npages` of `slot`: clear the bits
/// set in `bitmap` from the dirty log, write-protecting those pages again.
/// Refused with `EINVAL` if `bitmap` holds fewer than `npages` bits.
pub(crate) fn kvm_clear_dirty_log(
    vm_fd: RawFd,
    slot: u32,
    bitmap: &mut [u64],
    npages: usize,
) -> SysResult<()> {
    if npages.div_ceil(64) > bitmap.len() {
        return Err(libc::EINVAL);
    }
    let mut arg = kvm_bindings::kvm_clear_dirty_log {
        slot,
        num_pages: u32::try_from(npages).map_err(|_| libc::EINVAL)?,
        first_page: 0,
        ..Default::default()
    };
    arg.__bindgen_anon_1.dirty_bitmap = bitmap.as_mut_ptr().cast();
    // SAFETY: `arg` points at `bitmap`, checked above to hold its
    // `num_pages` bits, and both outlive the call.
    unsafe { clear_dirty_log_ioctl(vm_fd, &arg) }
}

/// The `KVM_CLEAR_DIRTY_LOG` ioctl itself.
///
/// # Safety
///
/// `arg`'s bitmap must be valid for reads of `num_pages` bits, rounded up
/// to whole `u64`s (the kernel reads it in longs).
unsafe fn clear_dirty_log_ioctl(
    vm_fd: RawFd,
    arg: &kvm_bindings::kvm_clear_dirty_log,
) -> SysResult<()> {
    // SAFETY: the caller's contract; the result is checked.
    let ret = unsafe { libc::ioctl(vm_fd, dirty_log_ioctls::KVM_CLEAR_DIRTY_LOG() as _, arg) };
    if ret != 0 { Err(errno()) } else { Ok(()) }
}

/// `KVM_ENABLE_CAP` with `cap`, which the kernel only reads.
pub(crate) fn kvm_enable_cap(vm_fd: RawFd, cap: &kvm_bindings::kvm_enable_cap) -> SysResult<()> {
    // SAFETY: `cap` is a valid, fully initialised struct that outlives the
    // call; the result is checked.
    let ret = unsafe { libc::ioctl(vm_fd, dirty_log_ioctls::KVM_ENABLE_CAP() as _, cap) };
    if ret != 0 { Err(errno()) } else { Ok(()) }
}

/// Models of the calls above for Kani harnesses, used with
/// `#[kani::stub(sys::<name>, sys::stubs::<name>)]`. Each touches the first
/// and last byte of every buffer the real call would read or write, so
/// Kani's pointer checks fail if the caller hands over memory it does not
/// own, and returns any result the kernel could. A buffer the kernel writes
/// gets an arbitrary byte at an arbitrary position.
#[cfg(kani)]
#[allow(clippy::missing_safety_doc, clippy::undocumented_unsafe_blocks)]
pub(crate) mod stubs {
    use super::*;

    /// Check that `len` bytes at `ptr` are one allocation: dereference the
    /// first and the last.
    pub(crate) unsafe fn touch_read(ptr: *const u8, len: usize) {
        if len > 0 {
            let _ = unsafe { std::ptr::read_volatile(ptr) };
            let _ = unsafe { std::ptr::read_volatile(ptr.add(len - 1)) };
        }
    }

    /// As [`touch_read`], for memory the kernel writes: one arbitrary byte
    /// changes.
    pub(crate) unsafe fn touch_write(ptr: *mut u8, len: usize) {
        if len > 0 {
            unsafe { touch_read(ptr, len) };
            // No closures (`any_where`) in the stubs: CBMC cannot abstract a
            // loop with a loop contract that calls one.
            let i: usize = kani::any();
            kani::assume(i < len);
            unsafe { ptr.add(i).write(kani::any()) };
        }
    }

    /// Whether a call may still fail with `EINTR`: once per harness, so the
    /// retry loops are exercised but stay bounded.
    pub(crate) static EINTR_LEFT: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(true);

    /// Any errno: `EINTR` at most once, else any other.
    pub(crate) fn any_errno() -> i32 {
        if kani::any() && EINTR_LEFT.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return libc::EINTR;
        }
        let e: i32 = kani::any();
        kani::assume(e > 0 && e < 4096 && e != libc::EINTR);
        e
    }

    pub(crate) fn open_tmpfile(_dir: &CStr) -> SysResult<RawFd> {
        if kani::any() {
            Ok(kani::any_where(|fd: &RawFd| *fd >= 0))
        } else {
            Err(any_errno())
        }
    }

    pub(crate) fn copy_file_range(
        _fd_in: RawFd,
        off_in: &mut libc::loff_t,
        _fd_out: RawFd,
        off_out: &mut libc::loff_t,
        len: usize,
    ) -> SysResult<usize> {
        if kani::any() {
            return Err(any_errno());
        }
        let n: usize = kani::any_where(|n| *n <= len);
        *off_in += libc::loff_t::try_from(n).unwrap();
        *off_out += libc::loff_t::try_from(n).unwrap();
        Ok(n)
    }

    pub(crate) fn pread(_fd: RawFd, buf: &mut [u8], _offset: u64) -> SysResult<usize> {
        if kani::any() {
            return Err(any_errno());
        }
        let n: usize = kani::any();
        kani::assume(n <= buf.len());
        unsafe { touch_write(buf.as_mut_ptr(), n) };
        Ok(n)
    }

    pub(crate) fn pwrite(_fd: RawFd, buf: &[u8], _offset: u64) -> SysResult<usize> {
        if kani::any() {
            return Err(any_errno());
        }
        let n: usize = kani::any();
        kani::assume(n <= buf.len());
        unsafe { touch_read(buf.as_ptr(), n) };
        Ok(n)
    }

    pub(crate) fn read(_fd: RawFd, buf: &mut [u8]) -> SysResult<usize> {
        if kani::any() {
            return Err(any_errno());
        }
        let n: usize = kani::any_where(|n| *n <= buf.len());
        unsafe { touch_write(buf.as_mut_ptr(), n) };
        Ok(n)
    }

    pub(crate) fn ficlone(_dst: RawFd, _src: RawFd) -> SysResult<()> {
        if kani::any() {
            Ok(())
        } else {
            Err(any_errno())
        }
    }

    /// The first data byte at or after `offset`, or `ENXIO`.
    pub(crate) fn seek_data(_fd: RawFd, offset: u64) -> SysResult<u64> {
        match kani::any::<u8>() {
            0 => Err(libc::ENXIO),
            1 => Err(any_errno()),
            _ => {
                let d: u64 = kani::any();
                kani::assume(d >= offset);
                Ok(d)
            }
        }
    }

    /// The first hole after the data byte `offset`: past it.
    pub(crate) fn seek_hole(_fd: RawFd, offset: u64) -> SysResult<u64> {
        if kani::any() {
            let h: u64 = kani::any();
            kani::assume(h > offset);
            Ok(h)
        } else {
            Err(any_errno())
        }
    }

    pub(crate) fn ftruncate(_fd: RawFd, _len: u64) -> SysResult<()> {
        if kani::any() {
            Ok(())
        } else {
            Err(any_errno())
        }
    }

    /// A mapping is a fresh allocation of `len` bytes, leaked: `munmap`
    /// does not free it, so a use after unmapping is not caught here.
    pub(crate) fn mmap_read_shared(_fd: RawFd, _offset: u64, len: usize) -> SysResult<*const u8> {
        if kani::any() {
            let mem: Vec<u8> = vec![kani::any(); len];
            Ok(mem.leak().as_ptr())
        } else {
            Err(any_errno())
        }
    }

    pub(crate) unsafe fn munmap(ptr: *const u8, len: usize) {
        unsafe { touch_read(ptr, len) };
    }

    /// The pages are dropped and fault in again with any contents (a
    /// userfaultfd handler serves them).
    pub(crate) unsafe fn madvise_dontneed(ptr: *mut u8, len: usize) -> SysResult<()> {
        if kani::any() {
            unsafe { touch_write(ptr, len) };
            Ok(())
        } else {
            Err(any_errno())
        }
    }

    /// The kernel reads the `num_pages` bits of the bitmap, in `u64`s.
    pub(crate) unsafe fn clear_dirty_log_ioctl(
        _vm_fd: RawFd,
        arg: &kvm_bindings::kvm_clear_dirty_log,
    ) -> SysResult<()> {
        let bytes = (arg.num_pages as usize).div_ceil(64) * 8;
        unsafe { touch_read(arg.__bindgen_anon_1.dirty_bitmap.cast(), bytes) };
        if kani::any() {
            Ok(())
        } else {
            Err(any_errno())
        }
    }

    pub(crate) fn kvm_enable_cap(
        _vm_fd: RawFd,
        _cap: &kvm_bindings::kvm_enable_cap,
    ) -> SysResult<()> {
        if kani::any() {
            Ok(())
        } else {
            Err(any_errno())
        }
    }
}

#[cfg(kani)]
#[allow(dead_code)] // Avoid warning when using stubs.
mod verification {
    use super::*;

    /// The bitmap handed to `KVM_CLEAR_DIRTY_LOG` always holds the pages
    /// it names: a short one is refused before the ioctl.
    #[kani::proof]
    #[kani::unwind(4)]
    #[kani::stub(clear_dirty_log_ioctl, stubs::clear_dirty_log_ioctl)]
    fn verify_kvm_clear_dirty_log() {
        let words: usize = kani::any_where(|w| *w <= 3);
        let mut bitmap = vec![0u64; words];
        let npages: usize = kani::any_where(|n| *n <= 64 * 4);
        let res = kvm_clear_dirty_log(0, 0, &mut bitmap, npages);
        if npages.div_ceil(64) > words {
            assert_eq!(res, Err(libc::EINVAL));
        }
        kani::cover!(res.is_ok() && npages > 64, "clears more than one word");
        kani::cover!(res == Err(libc::EINVAL), "refuses a short bitmap");
    }

    /// `pread_exact` fills exactly the buffer or fails, whatever the kernel
    /// returns (short reads, `EINTR`, end of file), for a buffer of any
    /// length up to 4 KiB: the loop contract stands in for any number of
    /// short reads.
    #[kani::proof]
    #[kani::stub(pread, stubs::pread)]
    fn verify_pread_exact() {
        let mut buf = [0u8; 4096];
        let len: usize = kani::any_where(|l| *l <= buf.len());
        // Offsets are file offsets (`off_t`).
        let offset: u64 = kani::any_where(|o| *o <= i64::MAX as u64 / 2);
        let res = pread_exact(0, &mut buf[..len], offset);
        kani::cover!(res.is_ok() && len == 4096, "fills a page");
        kani::cover!(res.is_err(), "fails");
    }

    /// As [`verify_pread_exact`], for `pwrite_all`.
    #[kani::proof]
    #[kani::stub(pwrite, stubs::pwrite)]
    fn verify_pwrite_all() {
        let buf: [u8; 4096] = kani::any();
        let len: usize = kani::any_where(|l| *l <= buf.len());
        let offset: u64 = kani::any_where(|o| *o <= i64::MAX as u64 / 2);
        let res = pwrite_all(0, &buf[..len], offset);
        kani::cover!(res.is_ok() && len == 4096, "writes a page");
        kani::cover!(res.is_err(), "fails");
    }
}
