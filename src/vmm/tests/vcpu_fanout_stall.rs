// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil repro (target vcpu-gic-fanout-reset, group g2): a vCPU thread that answers a
//! pause request later than `RECV_TIMEOUT_SEC` leaves its reply, and the replies of the
//! other vCPUs, queued in the response channels. The next fan-out reads those leftovers as
//! its own answers.
//!
//! Front door: `VmmAction::Pause` / `VmmAction::Resume` on a running two-vCPU microVM
//! (real KVM vCPU threads). The stall is a signal handler that sleeps on the vCPU 0 thread
//! (a vCPU thread stalled for longer than 30 s, e.g. by the host scheduler or a SIGSTOP of
//! that thread under a debugger).

#![allow(clippy::tests_outside_test_module, clippy::undocumented_unsafe_blocks)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vmm::builder::build_microvm_for_boot;
use vmm::resources::VmResources;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::instance_info::{InstanceInfo, VmState};
use vmm::{EventManager, FcExitCode, RECV_TIMEOUT_SEC, Vmm};

/// How long the vCPU 0 thread stays inside the signal handler.
const STALL_SECS: u32 = 36;

static ENTERED: AtomicBool = AtomicBool::new(false);

extern "C" fn stall(_: libc::c_int) {
    ENTERED.store(true, Ordering::SeqCst);
    let mut ts = libc::timespec {
        tv_sec: libc::time_t::from(STALL_SECS.cast_signed()),
        tv_nsec: 0,
    };
    // nanosleep is async-signal-safe. The kick signal of a Pause interrupts it, so sleep
    // again for the remaining time until the whole stall has passed.
    unsafe { while libc::nanosleep(&ts, &mut ts) != 0 {} }
}

fn act(vmm: &Arc<Mutex<Vmm>>, action: VmmAction) -> Result<VmmData, String> {
    let mut controller = RuntimeApiController::new(vmm.clone());
    let mut event_manager = EventManager::new().unwrap();
    controller
        .handle_request(action, &mut event_manager)
        .map_err(|e| format!("{e:?}"))
}

fn state(vmm: &Arc<Mutex<Vmm>>) -> VmState {
    vmm.lock().unwrap().instance_info().state
}

fn two_vcpu_vmm() -> (Arc<Mutex<Vmm>>, EventManager) {
    let mut event_manager = EventManager::new().unwrap();
    let boot: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    let mut resources: VmResources = MockVmResources::new()
        .with_boot_source(boot)
        .with_vm_config(MockVmConfig::new().with_dirty_page_tracking().into())
        .into();
    resources.machine_config.vcpu_count = 2;
    let vmm = build_microvm_for_boot(
        &InstanceInfo::default(),
        &resources,
        &mut event_manager,
        &get_empty_filters(),
    )
    .unwrap();
    vmm.lock().unwrap().resume_vm().unwrap();
    (vmm, event_manager)
}

/// Thread id of the vCPU thread with the given index.
fn vcpu_tid(index: u8) -> libc::pid_t {
    let want = format!("fc_vcpu {index}");
    for entry in std::fs::read_dir("/proc/self/task").unwrap() {
        let path = entry.unwrap().path();
        let comm = std::fs::read_to_string(path.join("comm")).unwrap_or_default();
        if comm.trim_end() == want {
            return path.file_name().unwrap().to_str().unwrap().parse().unwrap();
        }
    }
    panic!("no thread named {want}");
}

/// A pause that times out because vCPU 0 is stalled must not poison later pause/resume
/// requests: once the vCPU is responsive again, Pause then Resume succeed and the VM is
/// running (R7: the recorded VM state matches the vCPUs).
#[test]
fn test_stale_vcpu_replies_do_not_poison_later_requests() {
    let (vmm, _evmgr) = two_vcpu_vmm();
    assert_eq!(state(&vmm), VmState::Running);

    // Stall the vCPU 0 thread.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = stall as extern "C" fn(libc::c_int) as usize;
        assert_eq!(libc::sigaction(libc::SIGUSR2, &sa, std::ptr::null_mut()), 0);
        let pid = libc::getpid();
        assert_eq!(
            libc::syscall(libc::SYS_tgkill, pid, vcpu_tid(0), libc::SIGUSR2),
            0
        );
    }
    let stalled_at = Instant::now();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        ENTERED.load(Ordering::SeqCst),
        "setup: the stall handler did not run"
    );

    // Pause while vCPU 0 is stalled: vCPU 0 does not answer within RECV_TIMEOUT_SEC.
    let first = act(&vmm, VmmAction::Pause);
    assert!(
        first.is_err(),
        "setup: the pause should time out against the stalled vCPU ({first:?})"
    );
    assert!(stalled_at.elapsed() >= RECV_TIMEOUT_SEC);
    assert_eq!(state(&vmm), VmState::Running);

    // vCPU 0 wakes up, handles the queued Pause and answers.
    std::thread::sleep(
        Duration::from_secs(u64::from(STALL_SECS) + 2).saturating_sub(stalled_at.elapsed()),
    );

    // Retry: both vCPUs are responsive now.
    let second = act(&vmm, VmmAction::Pause);
    assert!(second.is_ok(), "retried pause failed: {second:?}");
    assert_eq!(state(&vmm), VmState::Paused);

    // Intended behaviour: a Resume of a healthy, paused VM succeeds. On the current code the
    // reply to the earlier, timed-out Pause is still queued, is read as the answer to Resume,
    // and Resume fails although both vCPUs did resume.
    let resume = act(&vmm, VmmAction::Resume);
    let after = state(&vmm);
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    assert!(
        resume.is_ok() && after == VmState::Running,
        "Resume of a healthy paused VM failed after an earlier timed-out Pause: \
         {resume:?}, VM state {after:?}"
    );
}
