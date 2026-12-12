// Reproduction: vcpu-gic-fanout-reset, group g4 (c14).
//
// A mark taken before the guest set up LPIs must, after a reset, leave the
// redistributor as it was at the mark (R3: GIC state restored): LPIs disabled
// and GICR_PROPBASER / GICR_PENDBASER as at the mark. KVM ignores PROPBASER and
// PENDBASER writes, and (on most kernels) EnableLPIs=0 writes, once the guest
// enabled LPIs, so `reset_device` leaves them as the guest set them.
#![cfg(target_arch = "aarch64")]
#![allow(clippy::tests_outside_test_module, clippy::undocumented_unsafe_blocks)]

use std::sync::{Arc, Mutex};

use kvm_bindings::{KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, kvm_device_attr};
use vmm::rpc_interface::{RuntimeApiController, VmmAction};
use vmm::test_utils::dirty_tracking_vmm;
use vmm::vmm_config::snapshot::{MarkParams, ResetParams};
use vmm::{EventManager, FcExitCode, Vmm};

const GICR_CTLR: u64 = 0x0000;
const GICR_PROPBASER: u64 = 0x0070;
const GICR_PENDBASER: u64 = 0x0078;
const ENABLE_LPIS: u32 = 1;

fn act(vmm: &Arc<Mutex<Vmm>>, action: VmmAction) {
    let mut controller = RuntimeApiController::new(vmm.clone());
    let mut event_manager = EventManager::new().unwrap();
    controller
        .handle_request(action, &mut event_manager)
        .unwrap_or_else(|e| panic!("{e:?}"));
}

/// Access a 32-bit redistributor register of vCPU 0 the way KVM exposes the
/// redistributor to userspace (the same attribute interface Firecracker's own
/// save/restore code uses).
fn rd(vmm: &Arc<Mutex<Vmm>>, offset: u64) -> u32 {
    let vmm = vmm.lock().unwrap();
    let gic = vmm.vm.as_kvm().unwrap().get_irqchip();
    let mut val = 0u32;
    let attr = kvm_device_attr {
        group: KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        attr: offset, // vCPU 0: the MPIDR bits are zero
        addr: &mut val as *mut u32 as u64,
        flags: 0,
    };
    // SAFETY: `val` is a valid 4-byte location for the attribute.
    unsafe { gic.device_fd().get_device_attr(&mut attr.clone()).unwrap() };
    val
}

fn wr(vmm: &Arc<Mutex<Vmm>>, offset: u64, mut val: u32) {
    let vmm = vmm.lock().unwrap();
    let gic = vmm.vm.as_kvm().unwrap().get_irqchip();
    let attr = kvm_device_attr {
        group: KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        attr: offset, // vCPU 0: the MPIDR bits are zero
        addr: &mut val as *mut u32 as u64,
        flags: 0,
    };
    gic.device_fd().set_device_attr(&attr).unwrap();
}

fn lpi_regs(vmm: &Arc<Mutex<Vmm>>) -> [u32; 5] {
    [
        rd(vmm, GICR_CTLR),
        rd(vmm, GICR_PROPBASER),
        rd(vmm, GICR_PROPBASER + 4),
        rd(vmm, GICR_PENDBASER),
        rd(vmm, GICR_PENDBASER + 4),
    ]
}

#[test]
fn test_reset_undoes_lpi_setup_made_after_the_mark() {
    let (vmm, _evmgr) = dirty_tracking_vmm(None);
    act(&vmm, VmmAction::Pause);
    act(
        &vmm,
        VmmAction::MarkResetPoint(MarkParams {
            hot_pages: false,
            uffd_refetch: false,
        }),
    );
    let marked = lpi_regs(&vmm);
    assert_eq!(marked[0] & ENABLE_LPIS, 0, "LPIs enabled at the mark");

    // The guest, after the mark, sets up LPIs: table bases, then EnableLPIs.
    wr(&vmm, GICR_PROPBASER, 0x8001_000f);
    wr(&vmm, GICR_PROPBASER + 4, 0);
    wr(&vmm, GICR_PENDBASER, 0x8002_0000);
    wr(&vmm, GICR_PENDBASER + 4, 0);
    wr(&vmm, GICR_CTLR, ENABLE_LPIS);
    let guest = lpi_regs(&vmm);
    assert_eq!(guest[0] & ENABLE_LPIS, ENABLE_LPIS, "precondition: LPIs on");
    assert_ne!(guest, marked, "precondition: the guest changed the bases");

    act(&vmm, VmmAction::ResetToMark(ResetParams::default()));

    let after = lpi_regs(&vmm);
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    assert_eq!(
        after, marked,
        "[CTLR, PROPBASER lo/hi, PENDBASER lo/hi] after reset differ from the mark"
    );
}
