// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A prototype "doorbell": a synchronous message channel from guest
//! userspace to a host process, one VM exit per call.
//!
//! The guest owns a 4 KiB page of its RAM (the message page) laid out as
//! `[u32 len][u32 status][payload]`. Writing the page's guest-physical
//! address (u64, little endian) to offset 0 of the device sends
//! `payload[..len]` to the host as one frame (`u32 len` then the bytes) on
//! a Unix stream socket, waits for one reply frame, and writes it back into
//! the page: `len` the reply's length, `status` [`STATUS_OK`].
//!
//! The wait is interruptible: the device polls in slices of
//! [`POLL_SLICE_MS`] and returns [`STATUS_RETRY`] when a slice ends with no
//! reply, or when a signal (Firecracker's vCPU kick, on pause) interrupts
//! it. The request stays outstanding, so the guest's next write to offset 0
//! waits for the same reply rather than sending again. That is what lets a
//! host pause (and reset) a VM whose guest waits for its next message.
//!
//! The device holds no guest-visible state, so an in-place reset needs
//! nothing from it. Prototype only: attached when `FC_POLICY_DOORBELL`
//! names a socket, at a fixed address ([`DOORBELL_ADDR`]), with no FDT
//! node; the guest maps it through `/dev/mem`.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Barrier};

use vm_memory::{Address, Bytes, GuestAddress};

use crate::logger::warn;
use crate::vstate::bus::BusDevice;
use crate::vstate::memory::GuestMemoryMmap;

/// Guest-physical address of the device: the last page of the 64-bit MMIO
/// region (only PCIe BARs are allocated there, from the bottom).
pub const DOORBELL_ADDR: u64 =
    crate::arch::MEM_64BIT_DEVICES_START + crate::arch::MEM_64BIT_DEVICES_SIZE - DOORBELL_LEN;
/// Length of the device's MMIO window.
pub const DOORBELL_LEN: u64 = 0x1000;
/// The reply is in the page.
pub const STATUS_OK: u32 = 0;
/// No reply yet; write the address again to keep waiting.
pub const STATUS_RETRY: u32 = 1;
/// The host connection failed; the call did not complete.
pub const STATUS_ERROR: u32 = 2;
/// How long one wait for a reply lasts before [`STATUS_RETRY`].
pub const POLL_SLICE_MS: i32 = 10;
const PAGE: usize = 4096;
const HEADER: usize = 8;

/// See the module documentation.
#[derive(Debug)]
pub struct Doorbell {
    mem: GuestMemoryMmap,
    sock: UnixStream,
    /// A request was sent and its reply not yet delivered.
    pending: bool,
}

impl Doorbell {
    /// Connect to the host process at `path`.
    pub fn connect(mem: GuestMemoryMmap, path: &str) -> std::io::Result<Self> {
        Ok(Self {
            mem,
            sock: UnixStream::connect(path)?,
            pending: false,
        })
    }

    fn set_status(&self, page: GuestAddress, status: u32) {
        if let Err(err) = self.mem.write_obj(status, page.unchecked_add(4)) {
            warn!("doorbell: writing status: {err}");
        }
    }

    /// Wait up to one slice for the socket to be readable.
    fn readable(&self) -> std::io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd: self.sock.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid pollfd for one descriptor.
        let n = unsafe { libc::poll(&mut pfd, 1, POLL_SLICE_MS) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(err);
        }
        Ok(n > 0)
    }

    fn call(&mut self, page: GuestAddress) -> std::io::Result<u32> {
        if !self.pending {
            let len: u32 = self.mem.read_obj(page).map_err(std::io::Error::other)?;
            let len = (len as usize).min(PAGE - HEADER);
            let mut buf = vec![0u8; 4 + len];
            buf[..4].copy_from_slice(&u32::try_from(len).unwrap().to_le_bytes());
            self.mem
                .read_slice(&mut buf[4..], page.unchecked_add(HEADER as u64))
                .map_err(std::io::Error::other)?;
            self.sock.write_all(&buf)?;
            self.pending = true;
        }
        if !self.readable()? {
            return Ok(STATUS_RETRY);
        }
        let mut len = [0u8; 4];
        self.sock.read_exact(&mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        let mut buf = vec![0u8; len];
        self.sock.read_exact(&mut buf)?;
        self.pending = false;
        let keep = len.min(PAGE - HEADER);
        self.mem
            .write_slice(&buf[..keep], page.unchecked_add(HEADER as u64))
            .map_err(std::io::Error::other)?;
        self.mem
            .write_obj(u32::try_from(keep).unwrap(), page)
            .map_err(std::io::Error::other)?;
        Ok(STATUS_OK)
    }
}

impl BusDevice for Doorbell {
    fn write(&mut self, _base: u64, offset: u64, data: &[u8]) -> Option<Arc<Barrier>> {
        if offset != 0 || data.len() != 8 {
            return None;
        }
        let page = GuestAddress(u64::from_le_bytes(data.try_into().unwrap()));
        let status = match self.call(page) {
            Ok(status) => status,
            Err(err) => {
                warn!("doorbell: {err}");
                STATUS_ERROR
            }
        };
        self.set_status(page, status);
        None
    }

    fn read(&mut self, _base: u64, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }
}

static ATTACHED: std::sync::Mutex<Vec<Arc<std::sync::Mutex<Doorbell>>>> =
    std::sync::Mutex::new(Vec::new());

/// Attach a [`Doorbell`] to `vm` if `FC_POLICY_DOORBELL` names a socket.
pub fn attach_from_env(vm: &crate::vstate::vm::KvmVm) -> std::io::Result<()> {
    let Some(path) = std::env::var_os("FC_POLICY_DOORBELL") else {
        return Ok(());
    };
    let path = path.to_string_lossy().into_owned();
    let dev = Arc::new(std::sync::Mutex::new(Doorbell::connect(
        vm.guest_memory().clone(),
        &path,
    )?));
    vm.common
        .mmio_bus
        .insert(dev.clone(), DOORBELL_ADDR, DOORBELL_LEN)
        .map_err(std::io::Error::other)?;
    // The bus holds devices weakly; the owner of a prototype device is the
    // process.
    ATTACHED.lock().unwrap().push(dev);
    crate::logger::info!("doorbell at {DOORBELL_ADDR:#x}, host {path}");
    Ok(())
}
