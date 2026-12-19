// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! vhost-user-fs F9: no backend reply and no guest register sequence makes Firecracker panic.
//! Each input is a backend (features, protocol features, config, and a failure at one exchange)
//! and a sequence of register accesses on the device over MMIO or PCI, optionally after a valid
//! driver initialisation. The device's backend bound is 10 ms, so that stalls, short replies and
//! a backend that stops reading cost milliseconds instead of the 5 s `BACKEND_TIMEOUT`.

#![no_main]

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use vmm::Kvm;
use vmm::devices::virtio::fs::VhostUserFs;
use vmm::devices::virtio::transport::mmio::{IrqTrigger, MmioTransport};
use vmm::devices::virtio::transport::pci::device::VirtioPciDevice;
use vmm::pci::{PciDevice, PciSBDF};
use vmm::vmm_config::fs::FsDeviceConfig;
use vmm::vmm_config::machine_config::HugePageConfig;
use vmm::vstate::bus::BusDevice;
use vmm::vstate::memory::{GuestAddress, MemfdBacking};
use vmm::vstate::vm::KvmVm;

#[path = "../../tests/fs_backend/mod.rs"]
mod fs_backend;
use fs_backend::{Behaviour, FakeBackend, Fault};

/// The device's bound on the connect and the configuration exchanges.
const TIMEOUT: Duration = Duration::from_millis(10);
/// Guest memory, shared from a memfd as the backend needs it.
const MEM_SIZE: usize = 0x40000;
/// The size of the PCI device's BAR.
const BAR_SIZE: u64 = 0x80000;

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn byte(&mut self) -> u8 {
        let (&b, rest) = self.0.split_first().unwrap_or((&0, &[]));
        self.0 = rest;
        b
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.byte(), self.byte(), self.byte(), self.byte()])
    }
    fn u64(&mut self) -> u64 {
        u64::from(self.u32()) | (u64::from(self.u32()) << 32)
    }
}

/// One KVM VM with shared guest memory, for every PCI input: PCI activation hands the backend
/// the VM's memory. It has no interrupt controller, as in the PCI transport's unit tests, so
/// MSI-X route updates fail and are logged.
fn vm() -> Arc<KvmVm> {
    static VM: OnceLock<Arc<KvmVm>> = OnceLock::new();
    VM.get_or_init(|| {
        let mut vm = KvmVm::new(Kvm::new(vec![]).unwrap()).unwrap();
        let mut backing = MemfdBacking::new(MEM_SIZE as u64, HugePageConfig::None).unwrap();
        let regions = backing
            .allocate(&[(GuestAddress(0), MEM_SIZE)], false, HugePageConfig::None)
            .unwrap();
        vm.register_dram_memory_regions(regions).unwrap();
        Arc::new(vm)
    })
    .clone()
}

/// The device's registers, over either transport.
enum Transport {
    Mmio(MmioTransport),
    Pci(Box<VirtioPciDevice>),
}

impl Transport {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        match self {
            Transport::Mmio(t) => t.read(0, offset, data),
            Transport::Pci(t) => t.read_bar(0, offset, data),
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        match self {
            Transport::Mmio(t) => {
                t.write(0, offset, data);
            }
            Transport::Pci(t) => {
                t.write_bar(0, offset, data);
            }
        }
    }

    fn write_u32(&mut self, offset: u64, value: u32) {
        self.write(offset, &value.to_le_bytes());
    }

    fn write_u16(&mut self, offset: u64, value: u16) {
        self.write(offset, &value.to_le_bytes());
    }

    /// A driver's initialisation, with queue 0 ready, up to FEATURES_OK, and then DRIVER_OK if
    /// asked, which activates the device.
    fn init_driver(&mut self, driver_ok: bool) {
        match self {
            Transport::Mmio(_) => {
                self.write_u32(0x70, 1);
                self.write_u32(0x70, 3);
                self.write_u32(0x24, 1);
                self.write_u32(0x20, 1);
                self.write_u32(0x70, 11);
                self.write_u32(0x30, 0);
                self.write_u32(0x38, 16);
                self.write_u32(0x80, 0x1000);
                self.write_u32(0x90, 0x2000);
                self.write_u32(0xa0, 0x3000);
                self.write_u32(0x44, 1);
                if driver_ok {
                    self.write_u32(0x70, 15);
                }
            }
            Transport::Pci(_) => {
                // Common configuration: status, then VERSION_1 in the high feature word.
                self.write(0x14, &[1]);
                self.write(0x14, &[3]);
                self.write_u32(0x08, 1);
                self.write_u32(0x0c, 1);
                self.write(0x14, &[11]);
                // MSI-X vector 0 for config changes and 1 for queue 0, which activation needs
                // for the queue's call eventfd.
                self.write_u16(0x10, 0);
                self.write_u16(0x16, 0);
                self.write_u16(0x1a, 1);
                self.write_u16(0x18, 16);
                self.write_u32(0x20, 0x1000);
                self.write_u32(0x28, 0x2000);
                self.write_u32(0x30, 0x3000);
                self.write_u16(0x1c, 1);
                if driver_ok {
                    self.write(0x14, &[15]);
                }
            }
        }
    }
}

/// A register offset: mostly the common configuration and device configuration, sometimes
/// anywhere in the PCI BAR, such as the MSI-X table.
fn offset(input: &mut Input, pci: bool) -> u64 {
    let b = input.byte();
    if !pci {
        return u64::from(b) * 4 % 0x200;
    }
    match b % 4 {
        0 => u64::from(input.byte()) % 0x38,
        1 => 0x4000 + u64::from(input.byte()) % 0x30,
        2 => 0x8000 + u64::from(input.byte()) * 4,
        _ => u64::from(input.u32()) % BAR_SIZE,
    }
}

fn fuzz(data: &[u8]) {
    let mut input = Input(data);
    let flags = input.byte();
    let pci = flags & 8 != 0;
    let mut features = input.u64();
    let mut protocol_features = input.u64();
    // Mostly valid backends, so that inputs reach activation.
    if flags & 1 != 0 {
        features |= fs_backend::VERSION_1 | fs_backend::PROTOCOL_FEATURES;
        protocol_features |= fs_backend::PROTOCOL_MQ | fs_backend::PROTOCOL_CONFIG;
    }
    let config = if flags & 2 != 0 {
        fs_backend::config(b"share", u32::from(input.byte() % 10))
    } else {
        // Any length, including short ones, which wait for the bound.
        let len = usize::from(input.byte() % 64);
        (0..len).map(|_| input.byte()).collect()
    };
    let fault_byte = input.byte();
    let at = usize::from(fault_byte / 6 % 16);
    let fault = match fault_byte % 6 {
        0 => None,
        1 => Some((at, Fault::Close)),
        2 => Some((at, Fault::Malformed)),
        3 => Some((at, Fault::Stall)),
        4 => Some((at, Fault::Short)),
        _ => Some((at, Fault::StopReading)),
    };
    let backend = FakeBackend::start(Behaviour {
        features,
        protocol_features,
        config,
        fault,
    });
    let device = VhostUserFs::new_for_fuzzing(
        FsDeviceConfig {
            fs_id: "fuzz".to_string(),
            socket: backend.path.clone(),
        },
        TIMEOUT,
    );
    if let Ok(device) = device {
        let num_queues = vmm::devices::virtio::device::VirtioDevice::num_queues(&device);
        let device = Arc::new(Mutex::new(device));
        let mut t = if pci {
            let vm = vm();
            let msix = KvmVm::create_msix_group(vm.clone(), (num_queues + 1) as u16).unwrap();
            Transport::Pci(Box::new(VirtioPciDevice::new(
                "fuzz".to_string(),
                &vm,
                device,
                Arc::new(msix),
                PciSBDF::new(0, 0, 1, 0),
            )))
        } else {
            Transport::Mmio(MmioTransport::new(
                vmm::test_utils::shared_mem(MEM_SIZE),
                Arc::new(IrqTrigger::new()),
                device,
                true,
            ))
        };
        if flags & 4 != 0 {
            t.init_driver(flags & 0x10 != 0);
        }
        // Register accesses: a byte for read or write and the width, the offset, then a value.
        while !input.0.is_empty() {
            let op = input.byte();
            let offset = offset(&mut input, pci);
            let width = [1, 2, 4, 8][usize::from(op >> 1) % 4];
            let width = if pci { width } else { 4 };
            if op & 1 == 0 {
                let mut buf = [0u8; 8];
                t.read(offset, &mut buf[..width]);
            } else {
                let value = input.u64().to_le_bytes();
                t.write(offset, &value[..width]);
            }
        }
    }
    backend.wait_closed();
}

fuzz_target!(|data: &[u8]| fuzz(data));
