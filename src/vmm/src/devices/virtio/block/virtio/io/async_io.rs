// Copyright 2021 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fmt::Debug;
use std::fs::File;
use std::os::fd::RawFd;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

use vm_memory::{Address, GuestMemoryBackend, GuestMemoryError};
use vmm_sys_util::eventfd::EventFd;

use super::overlay::Overlay;
use crate::devices::virtio::block::virtio::io::RequestError;
use crate::devices::virtio::block::virtio::{IO_URING_NUM_ENTRIES, PendingRequest};
use crate::io_uring::SQueueError;
use crate::io_uring::operation::{Cqe, OpCode, Operation};
use crate::io_uring::restriction::Restriction;
use crate::io_uring::{IoUring, IoUringError};
use crate::logger::log_dev_preview_warning;
use crate::vstate::memory::{GuestAddress, GuestMemoryExtension, GuestMemoryMmap};

#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum AsyncIoError {
    /// Not implemented
    NotImplemented,
    /// IO: {0}
    IO(std::io::Error),
    /// IoUring: {0}
    IoUring(IoUringError),
    /// Submit: {0}
    Submit(std::io::Error),
    /// SyncAll: {0}
    SyncAll(std::io::Error),
    /// EventFd: {0}
    EventFd(std::io::Error),
    /// GuestMemory: {0}
    GuestMemory(GuestMemoryError),
    /// In-place reset overlay: {0}
    Overlay(std::io::Error),
    /// I/O still in flight: {0} operations
    InFlight(u32),
}

/// Registered file slot of the backing file.
const BASE_FD: u32 = 0;
/// Registered file slot of the overlay, while there is one.
const OVERLAY_FD: u32 = 1;

#[derive(Debug)]
pub struct AsyncFileEngine {
    file: File,
    ring: IoUring<WrappedRequest>,
    completion_evt: EventFd,
    /// While an in-place reset point is marked, the writes since the mark
    /// (see [`Overlay`]), registered with the ring as [`OVERLAY_FD`].
    overlay: Option<Overlay>,
}

/// A read split into one operation per run of chunks: the request ends
/// when the last part completes.
#[derive(Debug)]
struct Split {
    /// Parts not yet completed.
    remaining: AtomicU32,
    /// Bytes read by the completed parts.
    bytes: AtomicU32,
    /// The first error a part returned (a negative errno), else 0.
    error: AtomicI32,
    req: std::sync::Mutex<Option<PendingRequest>>,
}

impl Split {
    /// Record one part's result: the bytes it read, or a negative errno.
    /// Returns the request's result, the bytes of all parts or the first
    /// error, when this was the last part; `None` before.
    fn complete(&self, part: Result<u32, i32>) -> Option<i32> {
        match part {
            Ok(n) => {
                self.bytes.fetch_add(n, Ordering::AcqRel);
            }
            Err(errno) => {
                let _ = self
                    .error
                    .compare_exchange(0, errno, Ordering::AcqRel, Ordering::Acquire);
            }
        }
        if self.remaining.fetch_sub(1, Ordering::AcqRel) != 1 {
            return None;
        }
        let error = self.error.load(Ordering::Acquire);
        Some(if error != 0 {
            error
        } else {
            i32::try_from(self.bytes.load(Ordering::Acquire)).unwrap_or(i32::MAX)
        })
    }
}

/// One operation of a split read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Part {
    /// Offset of its bytes in the request's guest buffer.
    at: u32,
    /// Its length.
    len: u32,
    /// Where it reads in the file.
    file_offset: u64,
    /// Whether it reads the overlay (else the backing file).
    in_overlay: bool,
}

/// The operations of a read of `count` bytes at `offset` whose bytes come
/// in `runs` (offset, length, in overlay): one per run, each reading its
/// own bytes of the guest buffer. Panics if the runs do not tile the
/// request exactly, in order, so no part outside it is ever submitted.
fn split_parts(offset: u64, count: u32, runs: &[(u64, u64, bool)]) -> Vec<Part> {
    let mut parts = Vec::with_capacity(runs.len());
    let mut at = 0u32;
    for &(run_offset, run_len, in_overlay) in runs {
        // Every run starts where the last one ended and stays within the
        // request; `Overlay::runs` makes them so.
        assert_eq!(run_offset, offset + u64::from(at));
        let len = u32::try_from(run_len).unwrap();
        assert!(len > 0 && len <= count - at);
        parts.push(Part {
            at,
            len,
            file_offset: run_offset,
            in_overlay,
        });
        at += len;
    }
    assert_eq!(at, count);
    parts
}

#[derive(Debug)]
enum Slot {
    Whole(PendingRequest),
    Part(Arc<Split>),
}

#[derive(Debug)]
pub struct WrappedRequest {
    addr: Option<GuestAddress>,
    slot: Slot,
    /// For a write into the overlay: (offset, length, chunks held by
    /// `Overlay::begin_write`), settled when it completes.
    overlay_write: Option<(u64, u64, Vec<u64>)>,
}

impl WrappedRequest {
    fn new(req: PendingRequest) -> Self {
        WrappedRequest {
            addr: None,
            slot: Slot::Whole(req),
            overlay_write: None,
        }
    }

    fn new_with_dirty_tracking(addr: GuestAddress, req: PendingRequest) -> Self {
        WrappedRequest {
            addr: Some(addr),
            slot: Slot::Whole(req),
            overlay_write: None,
        }
    }

    fn take_req(self) -> PendingRequest {
        match self.slot {
            Slot::Whole(req) => req,
            Slot::Part(split) => split.req.lock().unwrap().take().unwrap(),
        }
    }
}

impl AsyncFileEngine {
    fn new_ring(
        files: Vec<&File>,
        completion_fd: RawFd,
    ) -> Result<IoUring<WrappedRequest>, IoUringError> {
        IoUring::new(
            u32::from(IO_URING_NUM_ENTRIES),
            files,
            vec![
                // Make sure we only allow operations on pre-registered fds.
                Restriction::RequireFixedFds,
                // Allowlist of opcodes.
                Restriction::AllowOpCode(OpCode::Read),
                Restriction::AllowOpCode(OpCode::Write),
                Restriction::AllowOpCode(OpCode::Fsync),
            ],
            Some(completion_fd),
        )
    }

    pub fn from_file(file: File) -> Result<AsyncFileEngine, AsyncIoError> {
        log_dev_preview_warning("Async file IO", Option::None);

        let completion_evt = EventFd::new(libc::EFD_NONBLOCK).map_err(AsyncIoError::EventFd)?;
        let ring = Self::new_ring(vec![&file], completion_evt.as_raw_fd())
            .map_err(AsyncIoError::IoUring)?;

        Ok(AsyncFileEngine {
            file,
            ring,
            completion_evt,
            overlay: None,
        })
    }

    /// Update the backing file. An overlay over the old file is dropped
    /// with its writes: they belong to a different drive.
    pub fn update_file(&mut self, file: File) -> Result<(), AsyncIoError> {
        let ring = Self::new_ring(vec![&file], self.completion_evt.as_raw_fd())
            .map_err(AsyncIoError::IoUring)?;

        self.file = file;
        self.ring = ring;
        self.overlay = None;
        Ok(())
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    /// The overlay, while a reset point is marked.
    pub fn overlay(&self) -> Option<&Overlay> {
        self.overlay.as_ref()
    }

    /// Start sending writes to an overlay over the drive's current
    /// contents (`size` bytes), as `SyncFileEngine::start_overlay` does.
    /// No operation may be in flight: the ring is made anew with the
    /// overlay registered.
    pub fn start_overlay(&mut self, size: u64, dir: &Path) -> Result<(), AsyncIoError> {
        if let Some(overlay) = self.overlay.as_mut() {
            overlay
                .copy_dirty_to(&self.file)
                .map_err(AsyncIoError::Overlay)?;
            self.file.sync_data().map_err(AsyncIoError::SyncAll)?;
            overlay.clear();
            return Ok(());
        }
        if self.ring.num_ops() != 0 {
            return Err(AsyncIoError::InFlight(self.ring.num_ops()));
        }
        let overlay = Overlay::create(dir, size).map_err(AsyncIoError::Overlay)?;
        self.ring = Self::new_ring(
            vec![&self.file, &overlay.file],
            self.completion_evt.as_raw_fd(),
        )
        .map_err(AsyncIoError::IoUring)?;
        self.overlay = Some(overlay);
        Ok(())
    }

    /// As `SyncFileEngine::end_overlay`. The ring keeps the overlay's file
    /// registered, unused, until the next `start_overlay` makes a new ring.
    pub fn end_overlay(&mut self) -> Result<(), AsyncIoError> {
        if let Some(overlay) = self.overlay.as_ref() {
            if self.ring.num_ops() != 0 {
                return Err(AsyncIoError::InFlight(self.ring.num_ops()));
            }
            overlay
                .copy_dirty_to(&self.file)
                .map_err(AsyncIoError::Overlay)?;
            self.file.sync_data().map_err(AsyncIoError::SyncAll)?;
            self.overlay = None;
        }
        Ok(())
    }

    /// Drop the overlay's writes (an in-place reset). Returns their bytes.
    pub fn reset_overlay(&mut self) -> Option<u64> {
        self.overlay.as_mut().map(Overlay::clear)
    }

    /// Operations submitted and not yet taken off the ring.
    pub fn in_flight(&self) -> u32 {
        self.ring.num_ops()
    }

    pub fn completion_evt(&self) -> &EventFd {
        &self.completion_evt
    }

    pub fn push_read(
        &mut self,
        offset: u64,
        mem: &GuestMemoryMmap,
        addr: GuestAddress,
        count: u32,
        req: PendingRequest,
    ) -> Result<(), RequestError<AsyncIoError>> {
        let buf = match mem.get_slice(addr, count as usize) {
            Ok(slice) => slice.ptr_guard_mut().as_ptr(),
            Err(err) => {
                return Err(RequestError {
                    req,
                    error: AsyncIoError::GuestMemory(err),
                });
            }
        };

        let runs = match &self.overlay {
            Some(overlay) => overlay.runs(offset, u64::from(count)),
            None => vec![(offset, u64::from(count), false)],
        };
        if let [(_, _, in_overlay)] = runs[..] {
            let fd = if in_overlay { OVERLAY_FD } else { BASE_FD };
            let wrapped_user_data = WrappedRequest::new_with_dirty_tracking(addr, req);
            return self
                .ring
                .push(Operation::read(
                    fd,
                    buf as usize,
                    count,
                    offset,
                    wrapped_user_data,
                ))
                .map_err(|(io_uring_error, data)| RequestError {
                    req: data.take_req(),
                    error: AsyncIoError::IoUring(io_uring_error),
                });
        }

        // The read spans the overlay and the backing file: one operation per
        // run, all or none, so a full ring throttles the request whole.
        let parts = u32::try_from(runs.len()).unwrap();
        let pending = self.ring.pending_sqes().unwrap_or(u32::MAX);
        if self.ring.num_ops() + parts > u32::from(IO_URING_NUM_ENTRIES) {
            return Err(RequestError {
                req,
                error: AsyncIoError::IoUring(IoUringError::FullCQueue),
            });
        }
        if pending.saturating_add(parts) > u32::from(IO_URING_NUM_ENTRIES) {
            return Err(RequestError {
                req,
                error: AsyncIoError::IoUring(IoUringError::SQueue(SQueueError::FullQueue)),
            });
        }
        let split = Arc::new(Split {
            remaining: AtomicU32::new(parts),
            bytes: AtomicU32::new(0),
            error: AtomicI32::new(0),
            req: std::sync::Mutex::new(Some(req)),
        });
        for part in split_parts(offset, count, &runs) {
            let wrapped = WrappedRequest {
                addr: Some(addr.unchecked_add(u64::from(part.at))),
                slot: Slot::Part(Arc::clone(&split)),
                overlay_write: None,
            };
            let fd = if part.in_overlay { OVERLAY_FD } else { BASE_FD };
            // The kernel writes `part.len` bytes at `buf + part.at`, within
            // the request's `count` bytes of guest memory (`split_parts`).
            let op = Operation::read(
                fd,
                buf as usize + part.at as usize,
                part.len,
                part.file_offset,
                wrapped,
            );
            if let Err((err, _)) = self.ring.push(op) {
                // Not expected after the checks above; the parts pushed
                // complete and end the request with this error.
                crate::logger::error!("pushing part of a split read: {err}");
                if split.complete(Err(-libc::EIO)).is_some() {
                    // No part was pushed: the request fails here.
                    return Err(RequestError {
                        req: split.req.lock().unwrap().take().unwrap(),
                        error: AsyncIoError::IoUring(err),
                    });
                }
            }
        }
        Ok(())
    }

    pub fn push_write(
        &mut self,
        offset: u64,
        mem: &GuestMemoryMmap,
        addr: GuestAddress,
        count: u32,
        req: PendingRequest,
    ) -> Result<(), RequestError<AsyncIoError>> {
        let buf = match mem.get_slice(addr, count as usize) {
            Ok(slice) => slice.ptr_guard_mut().as_ptr(),
            Err(err) => {
                return Err(RequestError {
                    req,
                    error: AsyncIoError::GuestMemory(err),
                });
            }
        };

        // With an overlay the write goes there; a chunk it covers in part is
        // copied up first, here. The chunks are marked when the write
        // completes successfully (`do_pop`), so a failed write leaves them
        // reading the backing file. A read submitted before then reads the
        // old data, which the guest may not rely on.
        let fd = match self.overlay.as_mut() {
            Some(overlay) => {
                if let Err(err) = overlay.prepare_write(&self.file, offset, u64::from(count)) {
                    return Err(RequestError {
                        req,
                        error: AsyncIoError::Overlay(err),
                    });
                }
                OVERLAY_FD
            }
            None => BASE_FD,
        };

        let mut wrapped_user_data = WrappedRequest::new(req);
        if let Some(overlay) = self.overlay.as_mut() {
            let held = overlay.begin_write(offset, u64::from(count));
            wrapped_user_data.overlay_write = Some((offset, u64::from(count), held));
        }

        self.ring
            .push(Operation::write(
                fd,
                buf as usize,
                count,
                offset,
                wrapped_user_data,
            ))
            .map_err(|(io_uring_error, mut data)| {
                if let (Some(overlay), Some((offset, len, held))) =
                    (self.overlay.as_mut(), data.overlay_write.take())
                {
                    overlay.end_write(offset, len, &held, false);
                }
                RequestError {
                    req: data.take_req(),
                    error: AsyncIoError::IoUring(io_uring_error),
                }
            })
    }

    pub fn push_flush(&mut self, req: PendingRequest) -> Result<(), RequestError<AsyncIoError>> {
        let wrapped_user_data = WrappedRequest::new(req);
        // The backing file is not written while the overlay is in place.
        let fd = if self.overlay.is_some() {
            OVERLAY_FD
        } else {
            BASE_FD
        };

        self.ring
            .push(Operation::fsync(fd, wrapped_user_data))
            .map_err(|(io_uring_error, data)| RequestError {
                req: data.take_req(),
                error: AsyncIoError::IoUring(io_uring_error),
            })
    }

    pub fn discard(&mut self, _range: (u64, u32)) -> Result<u32, AsyncIoError> {
        Err(AsyncIoError::NotImplemented)
    }

    pub fn kick_submission_queue(&mut self) -> Result<(), AsyncIoError> {
        self.ring
            .submit()
            .map(|_| ())
            .map_err(AsyncIoError::IoUring)
    }

    pub fn drain(&mut self, discard_cqes: bool) -> Result<(), AsyncIoError> {
        self.ring
            .submit_and_wait_all()
            .map_err(AsyncIoError::IoUring)?;

        if discard_cqes {
            // Drain the completion queue so that we may deallocate the user_data fields.
            while self.do_pop()?.is_some() {}
            self.clear_completion_evt();
        }

        Ok(())
    }

    /// Wait for every operation in flight and drop its result, for an
    /// in-place reset: the requests belong to the guest's discarded
    /// timeline. Guest memory the reads wrote is still marked dirty, so the
    /// reset puts it back.
    pub fn drain_for_reset(&mut self, mem: &GuestMemoryMmap) -> Result<(), AsyncIoError> {
        self.ring
            .submit_and_wait_all()
            .map_err(AsyncIoError::IoUring)?;
        while self.pop(mem)?.is_some() {}
        self.clear_completion_evt();
        Ok(())
    }

    pub fn drain_and_flush(&mut self, discard_cqes: bool) -> Result<(), AsyncIoError> {
        self.drain(discard_cqes)?;

        // Sync data out to physical media on host.
        // We don't need to call flush first since all the ops are performed through io_uring
        // and Rust shouldn't manage any data in its internal buffers.
        match &self.overlay {
            Some(overlay) => overlay.sync().map_err(AsyncIoError::SyncAll)?,
            None => self.file.sync_all().map_err(AsyncIoError::SyncAll)?,
        }

        Ok(())
    }

    fn do_pop(&mut self) -> Result<Option<Cqe<WrappedRequest>>, AsyncIoError> {
        let Some(cqe) = self.ring.pop().map_err(AsyncIoError::IoUring)? else {
            return Ok(None);
        };
        // A write into the overlay marks its chunks only if it wrote all its bytes.
        let wrote = cqe.result().ok();
        let overlay = self.overlay.as_mut();
        Ok(Some(cqe.map_user_data(|mut wrapped| {
            if let (Some(overlay), Some((offset, len, held))) =
                (overlay, wrapped.overlay_write.take())
            {
                overlay.end_write(
                    offset,
                    len,
                    &held,
                    wrote.is_some_and(|n| u64::from(n) == len),
                );
            }
            wrapped
        })))
    }

    /// Read the completion eventfd, so it holds no count for a completion
    /// already taken off the ring.
    fn clear_completion_evt(&self) {
        // Nonblocking: an eventfd with no count fails with EAGAIN.
        let _ = self.completion_evt.read();
    }

    pub fn pop(
        &mut self,
        mem: &GuestMemoryMmap,
    ) -> Result<Option<Cqe<PendingRequest>>, AsyncIoError> {
        loop {
            let Some(cqe) = self.do_pop()? else {
                return Ok(None);
            };
            let res = cqe.result();
            let count = cqe.count();
            let wrapped = cqe.user_data();
            if let Some(addr) = wrapped.addr {
                mem.mark_dirty(addr, count as usize);
            }
            match wrapped.slot {
                Slot::Whole(req) => {
                    // `Cqe::result` keeps the negative errno as the OS error.
                    let raw = match res {
                        Ok(n) => i32::try_from(n).unwrap_or(i32::MAX),
                        Err(err) => err.raw_os_error().unwrap_or(-libc::EIO),
                    };
                    return Ok(Some(Cqe::new(raw, req)));
                }
                Slot::Part(split) => {
                    let part = res.map_err(|err| err.raw_os_error().unwrap_or(-libc::EIO));
                    if let Some(raw) = split.complete(part) {
                        let req = split.req.lock().unwrap().take().unwrap();
                        return Ok(Some(Cqe::new(raw, req)));
                    }
                }
            }
        }
    }
}

#[cfg(kani)]
#[allow(dead_code)] // Avoid warning when using stubs.
mod verification {
    use super::*;

    /// The parts of a split read, from the overlay's runs, tile the guest
    /// buffer exactly: `push_read` hands the kernel `buf + at` for `len`
    /// bytes, so every byte the kernel writes is within the request's
    /// `count` bytes of guest memory.
    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_split_parts() {
        // Any runs that tile the request, as `Overlay::runs` returns them
        // (`verify_runs` proves it does): three, of any lengths. Going through
        // `Overlay::runs`, or a symbolic number of runs, ran CBMC out of
        // memory; fewer runs are a prefix of these.
        let offset: u64 = kani::any_where(|o| *o <= u64::MAX / 2);
        let lens: [u32; 3] = kani::any();
        let mut runs = Vec::with_capacity(3);
        let mut count = 0u32;
        for (i, &len) in lens.iter().enumerate() {
            kani::assume(len > 0 && len <= u32::MAX / 4);
            runs.push((offset + u64::from(count), u64::from(len), i % 2 == 1));
            count += len;
        }
        let parts = split_parts(offset, count, &runs);
        assert_eq!(parts.len(), runs.len());
        let mut at = 0;
        for (part, run) in parts.iter().zip(&runs) {
            assert_eq!(part.at, at);
            assert!(part.len > 0 && part.len <= count - part.at);
            assert_eq!(part.file_offset, offset + u64::from(part.at));
            assert_eq!(part.in_overlay, run.2);
            at += part.len;
        }
        assert_eq!(at, count);
        kani::cover!(parts.len() == 3, "three parts");
    }

    /// A split request completes exactly once, on its last part, with the
    /// bytes of all parts or the first error.
    #[kani::proof]
    #[kani::unwind(4)]
    fn verify_split_complete() {
        let n: u32 = kani::any_where(|n| (1..=3).contains(n));
        let split = Split {
            remaining: AtomicU32::new(n),
            bytes: AtomicU32::new(0),
            error: AtomicI32::new(0),
            req: std::sync::Mutex::new(None),
        };
        let (mut bytes, mut first_err) = (0u32, None);
        for i in 0..n {
            let part: Result<u32, i32> = if kani::any() {
                Ok(kani::any_where(|b| *b <= 1 << 20))
            } else {
                Err(-kani::any_where(|e: &i32| *e > 0 && *e < 4096))
            };
            match part {
                Ok(b) => bytes += b,
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
            let done = split.complete(part);
            if i + 1 < n {
                assert_eq!(done, None);
            } else {
                assert_eq!(
                    done,
                    Some(first_err.unwrap_or(i32::try_from(bytes).unwrap()))
                );
            }
        }
        kani::cover!(n == 3 && first_err.is_some(), "fails a part");
    }
}
