// Copyright 2020 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

mod dist_regs;
mod icc_regs;
pub mod its_regs;
mod redist_regs;

use its_regs::{ItsRegisterState, its_save_tables};
use kvm_ioctls::DeviceFd;

use crate::arch::aarch64::gic::GicError;
use crate::arch::aarch64::gic::regs::{GicState, GicVcpuState};

/// Save the state of the GIC device.
pub fn save_state(
    gic_device: &DeviceFd,
    its_device: &DeviceFd,
    mpidrs: &[u64],
) -> Result<GicState, GicError> {
    // Flush redistributors pending tables to guest RAM.
    super::save_pending_tables(gic_device)?;
    // Flush ITS tables into guest memory.
    its_save_tables(its_device)?;

    let mut vcpu_states = Vec::with_capacity(mpidrs.len());
    for mpidr in mpidrs {
        vcpu_states.push(GicVcpuState {
            rdist: redist_regs::get_redist_regs(gic_device, *mpidr)?,
            icc: icc_regs::get_icc_regs(gic_device, *mpidr)?,
        })
    }

    let its_state = ItsRegisterState::save(its_device)?;

    Ok(GicState {
        dist: dist_regs::get_dist_regs(gic_device)?,
        gic_vcpu_states: vcpu_states,
        its_state: Some(its_state),
    })
}

/// Disable and clear the pending and active state of every SGI, PPI and SPI,
/// so that [`restore_state`] on a GIC that has run (an in-place reset) does
/// not keep interrupts the state has inactive: an interrupt the guest was
/// handling when paused would otherwise stay active, and its line dead.
pub fn clear_irq_state(gic_device: &DeviceFd, mpidrs: &[u64]) -> Result<(), GicError> {
    dist_regs::clear_dist_irqs(gic_device)?;
    for mpidr in mpidrs {
        redist_regs::clear_redist_irqs(gic_device, *mpidr)?;
    }
    Ok(())
}

/// For each vCPU in `mpidrs`, the SGIs and PPIs that are active now.
pub fn active_sgi_ppi(gic_device: &DeviceFd, mpidrs: &[u64]) -> Result<Vec<u32>, GicError> {
    mpidrs
        .iter()
        .map(|mpidr| redist_regs::active_sgi_ppi(gic_device, *mpidr))
        .collect()
}

/// Restore the distributor, redistributor and CPU interface registers of
/// `state`, not the ITS.
pub fn restore_irq_state(
    gic_device: &DeviceFd,
    mpidrs: &[u64],
    state: &GicState,
) -> Result<(), GicError> {
    dist_regs::set_dist_regs(gic_device, &state.dist)?;

    if mpidrs.len() != state.gic_vcpu_states.len() {
        return Err(GicError::InconsistentVcpuCount);
    }
    for (mpidr, vcpu_state) in mpidrs.iter().zip(&state.gic_vcpu_states) {
        redist_regs::set_redist_regs(gic_device, *mpidr, &vcpu_state.rdist)?;
        icc_regs::set_icc_regs(gic_device, *mpidr, &vcpu_state.icc)?;
    }
    Ok(())
}

/// Restore the state of the GIC device.
pub fn restore_state(
    gic_device: &DeviceFd,
    its_device: &DeviceFd,
    mpidrs: &[u64],
    state: &GicState,
) -> Result<(), GicError> {
    restore_irq_state(gic_device, mpidrs, state)?;
    state
        .its_state
        .as_ref()
        .ok_or(GicError::MissingItsState)?
        .restore(its_device)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::undocumented_unsafe_blocks)]

    use kvm_ioctls::Kvm;

    use super::*;
    use crate::arch::aarch64::gic::{GICVersion, create_gic};

    #[test]
    fn test_vm_save_restore_state() {
        let kvm = Kvm::new().unwrap();
        let vm = kvm.create_vm().unwrap();
        let gic = create_gic(&vm, 1, Some(GICVersion::GICV3)).expect("Cannot create gic");
        let gic_fd = gic.device_fd();
        let its_fd = gic.its_fd().unwrap();

        let mpidr = vec![1];
        let res = save_state(gic_fd, its_fd, &mpidr);
        // We will receive an error if trying to call before creating vcpu.
        assert_eq!(
            format!("{:?}", res.unwrap_err()),
            "DeviceAttribute(Error(22), false, 5)"
        );

        let kvm = Kvm::new().unwrap();
        let vm = kvm.create_vm().unwrap();
        let _vcpu = vm.create_vcpu(0).unwrap();
        let gic = create_gic(&vm, 1, Some(GICVersion::GICV3)).expect("Cannot create gic");
        let gic_fd = gic.device_fd();
        let its_fd = gic.its_fd().unwrap();

        let vm_state = save_state(gic_fd, its_fd, &mpidr).unwrap();
        let val: u32 = 0;
        let gicd_statusr_off = 0x0010u64;
        let mut gic_dist_attr = kvm_bindings::kvm_device_attr {
            group: kvm_bindings::KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            attr: gicd_statusr_off,
            addr: &val as *const u32 as u64,
            flags: 0,
        };
        unsafe {
            gic_fd.get_device_attr(&mut gic_dist_attr).unwrap();
        }

        // The second value from the list of distributor registers is the value of the GICD_STATUSR
        // register. We assert that the one saved in the bitmap is the same with the one we
        // obtain with KVM_GET_DEVICE_ATTR.
        let gicd_statusr = &vm_state.dist[1];

        assert_eq!(gicd_statusr.chunks[0], val);
        assert_eq!(vm_state.dist.len(), 12);
        restore_state(gic_fd, its_fd, &mpidr, &vm_state).unwrap();
        restore_state(gic_fd, its_fd, &[1, 2], &vm_state).unwrap_err();
    }

    #[test]
    fn test_clear_irq_state_then_restore_drops_active_spi() {
        let kvm = Kvm::new().unwrap();
        let vm = kvm.create_vm().unwrap();
        let _vcpu = vm.create_vcpu(0).unwrap();
        let gic = create_gic(&vm, 1, Some(GICVersion::GICV3)).expect("Cannot create gic");
        let gic_fd = gic.device_fd();
        let its_fd = gic.its_fd().unwrap();
        let mpidr = vec![0];
        let state = save_state(gic_fd, its_fd, &mpidr).unwrap();

        // Make SPI 34 active and pending, as if the guest was handling it.
        let gicd_isactiver_spi = 0x0300u64 + 4;
        let gicd_ispendr_spi = 0x0200u64 + 4;
        let access = |off: u64, val: &u32, set: bool| {
            let mut attr = kvm_bindings::kvm_device_attr {
                group: kvm_bindings::KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
                attr: off,
                addr: val as *const u32 as u64,
                flags: 0,
            };
            if set {
                gic_fd.set_device_attr(&attr).unwrap();
            } else {
                unsafe { gic_fd.get_device_attr(&mut attr).unwrap() };
            }
        };
        access(gicd_isactiver_spi, &0b100, true);
        access(gicd_ispendr_spi, &0b100, true);

        // Writing the saved state alone leaves the bits set.
        restore_state(gic_fd, its_fd, &mpidr, &state).unwrap();
        let active = 0u32;
        access(gicd_isactiver_spi, &active, false);
        assert_eq!(active, 0b100);

        // The ITS has not been touched since the save; then it has. (KVM
        // normalizes some fields on write, so compare with a fresh save.)
        let its_state = ItsRegisterState::save(its_fd).unwrap();
        assert!(its_state.matches(its_fd).unwrap());
        // As if the guest had queued a command since the mark.
        let mut marked = ItsRegisterState::save(its_fd).unwrap();
        marked.cwriter += 0x20;
        assert!(!marked.matches(its_fd).unwrap());

        clear_irq_state(gic_fd, &mpidr).unwrap();
        restore_state(gic_fd, its_fd, &mpidr, &state).unwrap();
        let (active, pending) = (0u32, 0u32);
        access(gicd_isactiver_spi, &active, false);
        access(gicd_ispendr_spi, &pending, false);
        assert_eq!((active, pending), (0, 0));
    }
}
