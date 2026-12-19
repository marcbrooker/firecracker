# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0
"""Tests for the vhost-user-fs device with a stock virtiofsd backend."""

import os
import signal
import subprocess
import time
from pathlib import Path

import pytest

from framework import utils_wait
from framework.vm_backend import VM_BACKEND_KVM, pin_vm_backend

# KVM-only: vhost-user devices are not supported on enclave VMs.
pytestmark = pin_vm_backend(VM_BACKEND_KVM)

# The dev container has no virtiofsd. `tools/devtool test` passes FC_TEST_*
# variables into the container, so FC_TEST_VIRTIOFSD can name one under the
# repository, which the container mounts.
VIRTIOFSD = os.environ.get(
    "FC_TEST_VIRTIOFSD", os.environ.get("VIRTIOFSD", "/usr/libexec/virtiofsd")
)
TAG = "share"
VIRTIO_ID_FS = "0x001a"
DEVICE_NEEDS_RESET = 0x40


class Virtiofsd:
    """A virtiofsd process serving `shared_dir` on a socket in the jail."""

    def __init__(self, chroot, shared_dir):
        self.socket_path = Path(chroot) / "fs.sock"
        self.log_path = Path(chroot) / "virtiofsd.log"
        with open(self.log_path, "wb") as log:
            self.proc = subprocess.Popen(
                [
                    VIRTIOFSD,
                    f"--socket-path={self.socket_path}",
                    f"--shared-dir={shared_dir}",
                    f"--tag={TAG}",
                    "--sandbox=none",
                ],
                stdout=log,
                stderr=subprocess.STDOUT,
            )
        utils_wait.wait_for_unix_socket_on_host("", self.socket_path)

    def kill(self):
        """Kill the backend without letting it close the connection cleanly."""
        self.proc.kill()
        self.proc.wait()
        self.socket_path.unlink(missing_ok=True)


def _boot_fs(factory, kernel, rootfs, pci, tmp_path, memory_devices):
    """Boot a VM with a virtio-fs share at /tmp/fs_mnt; return it and its backend."""
    if not os.path.exists(VIRTIOFSD):
        pytest.skip(f"no virtiofsd at {VIRTIOFSD}; set FC_TEST_VIRTIOFSD")
    shared = tmp_path / "share"
    shared.mkdir()
    vm = factory.build(kernel, rootfs, pci=pci)
    vm.spawn()
    # Dirty tracking lets in-place reset reach its device checks.
    vm.basic_config(mem_size_mib=1024, track_dirty_pages=not memory_devices)
    vm.add_net_iface()
    backend = Virtiofsd(vm.chroot(), shared)
    os.chown(backend.socket_path, vm.jailer.uid, vm.jailer.gid)
    vm.api.fs.put(fs_id=TAG, socket="/fs.sock")
    if memory_devices:
        vm.api.balloon.put(amount_mib=0, deflate_on_oom=True)
        vm.api.memory_hotplug.put(
            total_size_mib=1024, slot_size_mib=128, block_size_mib=2
        )
    vm.start()
    if vm.ssh.run("grep -qw virtiofs /proc/filesystems").returncode != 0:
        backend.kill()
        pytest.skip("guest kernel built without CONFIG_VIRTIO_FS (see ci.config)")
    vm.ssh.check_output(f"mkdir -p /tmp/fs_mnt && mount -t virtiofs {TAG} /tmp/fs_mnt")
    return vm, backend, shared


@pytest.fixture
def uvm_fs(microvm_factory, guest_kernel, rootfs, pci_enabled, tmp_path):
    """A VM with a virtio-fs share, a balloon and a virtio-mem device."""
    vm, backend, shared = _boot_fs(
        microvm_factory, guest_kernel, rootfs, pci_enabled, tmp_path, True
    )
    yield vm, backend, shared
    backend.kill()


@pytest.fixture
def uvm_fs_only(microvm_factory, guest_kernel, rootfs, pci_enabled, tmp_path):
    """A VM whose only device besides the network and root drive is the share."""
    vm, backend, shared = _boot_fs(
        microvm_factory, guest_kernel, rootfs, pci_enabled, tmp_path, False
    )
    yield vm, backend, shared
    backend.kill()


def _round_trip(vm, shared, name):
    """Write a file in the guest and check the host reads the same bytes, and back."""
    vm.ssh.check_output(
        f"dd if=/dev/urandom of=/tmp/fs_mnt/{name} bs=1M count=8 && sync"
    )
    guest = vm.ssh.check_output(f"md5sum /tmp/fs_mnt/{name}").stdout.split()[0]
    host = subprocess.check_output(["md5sum", shared / name], text=True).split()[0]
    assert guest == host
    (shared / f"{name}.host").write_text(name)
    assert vm.ssh.check_output(f"cat /tmp/fs_mnt/{name}.host").stdout == name


def _fs_status(vm):
    """Return the guest's view of the virtio-fs device status register."""
    out = vm.ssh.check_output(
        "for d in /sys/bus/virtio/devices/*; do "
        f'if [ "$(cat $d/device)" = {VIRTIO_ID_FS} ]; then cat $d/status; fi; done'
    ).stdout
    return int(out.strip(), 16)


def test_fs_mount_and_round_trip(uvm_fs):
    """F1: the guest mounts the share by tag, and data round-trips both ways."""
    vm, _, shared = uvm_fs
    _round_trip(vm, shared, "f1")
    assert vm.api.vm_config.get().json()["fs-devices"] == [
        {"fs_id": TAG, "socket": "/fs.sock"}
    ]


def test_fs_no_dax(uvm_fs):
    """F4: the device exposes no shared memory region, so a DAX mount fails."""
    vm, _, _ = uvm_fs
    rc, _, _ = vm.ssh.run(f"mkdir -p /m2 && mount -t virtiofs -o dax=always {TAG} /m2")
    assert rc != 0


def test_fs_with_balloon(uvm_fs):
    """F10: the share keeps working after balloon inflation and deflation."""
    vm, _, shared = uvm_fs
    vm.api.balloon.patch(amount_mib=256)
    time.sleep(2)
    _round_trip(vm, shared, "balloon")
    vm.api.balloon.patch(amount_mib=0)
    time.sleep(2)
    _round_trip(vm, shared, "deflated")


def test_fs_with_virtio_mem(uvm_fs):
    """F10: the share keeps working after a virtio-mem plug."""
    vm, _, shared = uvm_fs
    if vm.ssh.run("test -d /sys/bus/virtio/drivers/virtio_mem").returncode != 0:
        pytest.skip("guest kernel has no virtio-mem driver")
    vm.api.memory_hotplug.patch(requested_size_mib=512)
    time.sleep(2)
    _round_trip(vm, shared, "virtio_mem")


def test_fs_refusals(uvm_fs_only):
    """F6 and F10: no hotplug, no snapshot, no in-place reset; the VM keeps running."""
    vm, _, shared = uvm_fs_only
    with pytest.raises(RuntimeError, match="not supported after starting"):
        vm.api.fs.put(fs_id="late", socket="/fs.sock")
    vm.pause()
    with pytest.raises(RuntimeError, match=r"vhost-user-fs\(id: share\)"):
        vm.api.snapshot_create.put(snapshot_path="/s", mem_file_path="/m")
    # On PCI the reset refuses earlier: it supports only MMIO devices.
    refused = "Fs devices cannot be reset in place|only devices on the MMIO transport"
    with pytest.raises(RuntimeError, match=refused):
        vm.api.snapshot_reset_mark.put()
    vm.resume()
    _round_trip(vm, shared, "after_refusals")


def _wait_for_needs_reset(vm):
    for _ in range(50):
        if _fs_status(vm) & DEVICE_NEEDS_RESET:
            return
        time.sleep(0.1)
    assert _fs_status(vm) & DEVICE_NEEDS_RESET


def test_fs_backend_lost(uvm_fs):
    """F8: a killed backend is counted and logged, the guest sees DEVICE_NEEDS_RESET."""
    vm, backend, _ = uvm_fs
    assert not _fs_status(vm) & DEVICE_NEEDS_RESET
    backend.kill()
    _wait_for_needs_reset(vm)
    assert vm.flush_metrics()[f"fs_{TAG}"]["backend_lost"] == 1
    assert "hung up; the device needs a reset" in vm.log_data
    # Firecracker keeps serving the API and the guest.
    vm.api.vm_config.get()
    vm.ssh.check_output("true")


# Linux 6.14 and later abort a FUSE connection, virtio-fs included, when a
# request goes unanswered for this many seconds. The kernel checks every 15 s
# and never uses a shorter timeout.
FUSE_TIMEOUT_S = 15
FUSE_TIMEOUT_SYSCTL = "/proc/sys/fs/fuse/default_request_timeout"


def test_fs_backend_lost_recovery(uvm_fs_only):
    """F8: with a FUSE request timeout, requests the lost backend held end in an error.

    Firecracker cannot complete them, and the guest cannot abort a virtio-fs
    connection (no fusectl entry, no forced unmount), so the guest's request
    timeout is what ends them.
    """
    vm, backend, shared = uvm_fs_only
    if vm.ssh.run(f"test -e {FUSE_TIMEOUT_SYSCTL}").returncode != 0:
        pytest.skip("guest kernel has no FUSE request timeout (Linux 6.14 and later)")
    # The timeout applies to connections made after it is set, so remount.
    vm.ssh.check_output(
        f"umount /tmp/fs_mnt && echo {FUSE_TIMEOUT_S} > {FUSE_TIMEOUT_SYSCTL}"
        f" && mount -t virtiofs {TAG} /tmp/fs_mnt"
    )
    (shared / "pending").write_text("pending")
    # A stopped backend leaves the guest's next request outstanding on the
    # queue when the backend dies.
    backend.proc.send_signal(signal.SIGSTOP)
    started = time.monotonic()
    vm.ssh.check_output(
        "nohup sh -c 'cat /tmp/fs_mnt/pending > /dev/null 2> /tmp/pending.err;"
        " echo $? > /tmp/pending.rc' > /dev/null 2>&1 &"
    )
    time.sleep(1)
    backend.kill()
    _wait_for_needs_reset(vm)
    assert time.monotonic() - started < FUSE_TIMEOUT_S
    assert vm.ssh.run("test -e /tmp/pending.rc").returncode != 0

    # The timeout aborts the connection: the outstanding request fails with
    # ECONNABORTED at the first check after it expires, at most 30 s after it
    # was sent.
    while vm.ssh.run("test -e /tmp/pending.rc").returncode != 0:
        assert time.monotonic() - started < 3 * FUSE_TIMEOUT_S
        time.sleep(1)
    assert vm.ssh.check_output("cat /tmp/pending.rc").stdout.strip() == "1"
    assert "connection abort" in vm.ssh.check_output("cat /tmp/pending.err").stdout

    # New operations fail at once.
    rc, _, err = vm.ssh.run("timeout 5 stat /tmp/fs_mnt/pending")
    assert rc == 1 and "not connected" in err

    # The guest and Firecracker keep running.
    vm.ssh.check_output("echo ok > /tmp/healthy && grep -q ok /tmp/healthy")
    vm.api.vm_config.get()
    assert vm.flush_metrics()[f"fs_{TAG}"]["backend_lost"] == 1


def test_fs_backend_sees_exit(uvm_fs):
    """F11: when Firecracker exits, the backend sees its socket close and exits too."""
    vm, backend, _ = uvm_fs
    vm.kill()
    assert backend.proc.wait(timeout=10) is not None
