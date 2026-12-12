// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! vCPU fan-out (`pause_vcpus`/`resume_vcpus`/`reset_vcpus`) through the public API:
//! a reply read for one command must never be left behind for a later one.

#![cfg(target_arch = "aarch64")]
#![allow(clippy::tests_outside_test_module)]

use std::sync::mpsc::TryRecvError;
use std::thread;
use std::time::Duration;

use vmm::builder::build_microvm_for_boot;
use vmm::resources::VmResources;
use vmm::rpc_interface::{RuntimeApiController, VmmAction};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::instance_info::{InstanceInfo, VmState};
use vmm::vmm_config::machine_config::MachineConfig;
use vmm::vstate::memory::{Bytes, GuestAddress};
use vmm::{EventManager, FcExitCode};

/// Guest entry: PSCI SYSTEM_OFF (`mov x0, #8; movk x0, #0x8400, lsl #16; hvc #0`).
const SYSTEM_OFF: [u32; 3] = [0xD280_0100, 0xF2B0_8000, 0xD400_0002];
/// Where the test kernel (`test_pe.bin`, DRAM start + 2.5 MiB) is loaded.
const ENTRY: u64 = 0x8028_0000;

/// vCPU0's guest powers the machine off (PSCI SYSTEM_OFF; the vCPU thread
/// reports `Exited` on its own, unprompted). The user then pauses the VM.
/// Whatever `Pause` answers, the replies of the other vCPU must not be left
/// unread in its channel: the next command would read them as its own.
#[test]
fn test_pause_after_vcpu0_exit_leaves_no_stale_reply() {
    let mut event_manager = EventManager::new().unwrap();
    let boot: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    let cfg = MachineConfig {
        vcpu_count: 2,
        track_dirty_pages: true,
        ..MachineConfig::default()
    };
    let resources: VmResources = MockVmResources::new()
        .with_boot_source(boot)
        .with_vm_config(cfg)
        .into();
    let vmm = build_microvm_for_boot(
        &InstanceInfo::default(),
        &resources,
        &mut event_manager,
        &get_empty_filters(),
    )
    .unwrap();

    {
        let mut v = vmm.lock().unwrap();
        let mem = v.vm.as_kvm().unwrap().guest_memory().clone();
        for (i, insn) in SYSTEM_OFF.iter().enumerate() {
            mem.write_obj(*insn, GuestAddress(ENTRY + 4 * i as u64))
                .unwrap();
        }
        v.resume_vm().unwrap();
    }
    // Let vCPU0 run the stub and exit.
    thread::sleep(Duration::from_millis(500));

    let mut controller = RuntimeApiController::new(vmm.clone());
    let pause = controller.handle_request(VmmAction::Pause, &mut event_manager);
    // Give vCPU1 time to answer, if it was told to pause.
    thread::sleep(Duration::from_millis(500));
    let state = vmm.lock().unwrap().instance_info().state;

    let stale = {
        let v = vmm.lock().unwrap();
        let kvm_vm = v.vm.as_kvm().unwrap();
        let handles = kvm_vm.vcpus_handles();
        handles[1].response_receiver().try_recv()
    };
    let msg = format!(
        "Pause -> {:?}, state {:?}, vCPU1 channel after Pause: {:?}",
        pause.as_ref().map(|_| ()).map_err(|e| format!("{e:?}")),
        state,
        stale
    );
    println!("{msg}");
    assert_eq!(stale.err(), Some(TryRecvError::Empty), "{msg}");
    assert!(
        pause.is_ok() == (state == VmState::Paused),
        "Pause result and VM state disagree: {msg}"
    );
    vmm.lock().unwrap().stop(FcExitCode::Ok);
}
