# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0
"""Tests for in-place reset (`PUT /snapshot/reset-mark`, `PUT /snapshot/reset`).

See docs/snapshotting/in-place-reset.md. A reset rewinds the guest's TCP
state to the mark, so the persistent SSH connection the framework keeps
cannot survive one: these tests close it before marking and before every
reset, and connect again afterwards.
"""

import hashlib
import os
import platform
import socket
import threading
import time
from pathlib import Path

import pytest

from framework.artifacts import GUEST_KERNEL_DEFAULT, pin_guest_kernel, pin_pci
from framework.microvm import Snapshot, SnapshotType
from framework.utils_vsock import make_host_port_path, vsock_connect_to_guest
from framework.utils_wait import start_guest_process
from framework.vm_backend import VM_BACKEND_KVM, pin_vm_backend

pytestmark = [
    pytest.mark.skipif(
        platform.machine() != "aarch64",
        reason="In-place reset is only implemented on aarch64.",
    ),
    pin_vm_backend(VM_BACKEND_KVM),
]

# The reset supports MMIO devices only.
NO_PCI = pin_pci(False)

DRIVE_MIB = 64
DRIVE_SIZE = DRIVE_MIB << 20

# Guest writes to the data drive in each cycle: (byte offset, length).
# Unaligned to 4 KiB and to 512 bytes as far as O_DIRECT allows, across
# overlay chunk boundaries, several MiB, and the drive's last bytes.
DRIVE_WRITES = [
    (512 * 3, 512),
    (4096 * 10 + 1024, 5632),
    (1 << 20, 3 << 20),
    (DRIVE_SIZE - 1536, 1536),
]


def spawn(vm):
    """Spawn `vm` without the memory monitor: a mark keeps a copy of guest
    memory, which counts as Firecracker's own."""
    vm.spawn()
    vm.memory_monitor = None


def disconnect(vm):
    """Close the persistent SSH connection to `vm`."""
    vm.ssh.close(strict=False)


def connect(vm):
    """Open a new persistent SSH connection to `vm`."""
    # pylint: disable=protected-access
    vm.ssh._init_connection()


def mark(vm, **params):
    """Mark the running `vm` with no SSH connection open, and resume it."""
    disconnect(vm)
    vm.pause()
    vm.api.snapshot_reset_mark.put(**params)
    vm.resume()
    connect(vm)


def reset(vm):
    """Reset the running `vm` in one request; returns the reset's statistics."""
    disconnect(vm)
    stats = vm.api.snapshot_reset.put(resume_vm=True).json()
    connect(vm)
    return stats


def guest_md5(vm, dev="/dev/vdb"):
    """md5 of the drive as the guest reads it, past its page cache."""
    out = vm.ssh.check_output(
        f"dd if={dev} bs=1M iflag=direct status=none | md5sum"
    ).stdout
    return out.split()[0]


def file_md5(path):
    """md5 of a host file."""
    return hashlib.md5(Path(path).read_bytes()).hexdigest()


def guest_state(vm):
    """(a tmpfs file, the guest's uptime in seconds)."""
    out = vm.ssh.check_output("cat /tmp/reset-test; cut -d' ' -f1 /proc/uptime").stdout
    tag, uptime = out.split()
    return tag, float(uptime)


def change_guest(vm, cycle, discard):
    """Change a tmpfs file, guest memory and the data drive."""
    cmds = [
        f"echo cycle{cycle} > /tmp/reset-test",
        "dd if=/dev/urandom of=/tmp/blob bs=1M count=8 status=none",
    ]
    for off, length in DRIVE_WRITES:
        cmds.append(
            f"dd if=/dev/urandom of=/dev/vdb bs=512 seek={off // 512}"
            f" count={length // 512} oflag=direct status=none"
        )
    if discard:
        cmds.append("blkdiscard -o 8388608 -l 1048576 /dev/vdb")
    vm.ssh.check_output("; ".join(cmds) + "; sync")


@pytest.fixture
def data_drive(tmp_path):
    """A 64 MiB file of random bytes."""
    path = tmp_path / "data.img"
    path.write_bytes(os.urandom(DRIVE_SIZE))
    return path


def boot_with_drive(uvm, data_drive, io_engine):
    """Boot `uvm` with dirty page tracking and a writable data drive."""
    spawn(uvm)
    uvm.basic_config(vcpu_count=2, mem_size_mib=256, track_dirty_pages=True)
    uvm.add_net_iface()
    uvm.add_drive(
        "data",
        data_drive,
        is_read_only=False,
        cache_type="Writeback",
        io_engine=io_engine,
        discard=io_engine == "Sync" or None,
    )
    uvm.start()
    uvm.ssh.check_output("mount -t tmpfs tmpfs /tmp; echo marked > /tmp/reset-test")
    return uvm


@NO_PCI
@pin_guest_kernel(GUEST_KERNEL_DEFAULT)
@pytest.mark.parametrize("io_engine", ["Sync", "Async"])
@pytest.mark.parametrize("hot_pages", [False, True])
def test_reset_restores_guest_state(uvm, data_drive, io_engine, hot_pages):
    """
    After each reset the guest sees its state at the mark again: a tmpfs
    file, the data drive (read past the page cache), and its clock. The
    drive's host file never changes while marked.
    """
    vm = boot_with_drive(uvm, data_drive, io_engine)
    host_file = Path(vm.chroot()) / data_drive.name
    marked_md5 = guest_md5(vm)
    assert marked_md5 == file_md5(host_file)
    mark(vm, hot_pages=hot_pages)
    marked_tag, _ = guest_state(vm)
    assert marked_tag == "marked"

    for cycle in range(6):
        change_guest(vm, cycle, discard=io_engine == "Sync" and cycle % 2 == 1)
        tag, uptime_before = guest_state(vm)
        assert tag == f"cycle{cycle}"
        assert guest_md5(vm) != marked_md5, "the writes changed nothing"
        assert file_md5(host_file) == marked_md5, "host file changed while marked"

        stats = reset(vm)
        assert stats["pages"] > 0
        assert stats["disk_bytes"] > 0
        tag, uptime_after = guest_state(vm)
        assert tag == "marked", f"cycle {cycle}: tmpfs reads {tag}"
        # The guest's clock went back to the mark.
        assert uptime_after < uptime_before
        assert guest_md5(vm) == marked_md5, f"cycle {cycle}: drive not reset"


@NO_PCI
@pin_guest_kernel(GUEST_KERNEL_DEFAULT)
@pytest.mark.parametrize("io_engine", ["Sync", "Async"])
def test_reset_snapshot_drive_outputs(uvm, data_drive, io_engine, microvm_factory):
    """
    A snapshot of a marked microVM whose drive has writes since the mark
    must write the drive out (`drive_outputs`): without it the snapshot is
    refused. The written-out file holds what the guest reads, a microVM
    restored from the snapshot reads the same, and the mark survives.
    """
    vm = boot_with_drive(uvm, data_drive, io_engine)
    marked_md5 = guest_md5(vm)
    mark(vm)
    change_guest(vm, 0, discard=False)
    written_md5 = guest_md5(vm)

    disconnect(vm)
    vm.pause()
    with pytest.raises(RuntimeError, match="drive data has writes since"):
        vm.api.snapshot_create.put(
            snapshot_type="Full",
            snapshot_path="/refused.vmstate",
            mem_file_path="/refused.mem",
        )
    vm.api.snapshot_create.put(
        snapshot_type="Full",
        snapshot_path="/vmstate",
        mem_file_path="/mem",
        drive_outputs=[{"drive_id": "data", "path": "/data-out.img"}],
    )
    root = Path(vm.chroot())
    assert file_md5(root / "data-out.img") == written_md5
    snapshot = Snapshot(
        vmstate=root / "vmstate",
        mem=root / "mem",
        disks={**vm.disks, "data": root / "data-out.img"},
        net_ifaces=[x["iface"] for x in vm.iface.values()],
        ssh_key=vm.ssh_key,
        snapshot_type=SnapshotType.FULL,
        meta={
            "kernel_file": str(vm.guest_kernel.vmlinux),
            "rootfs_file": str(vm.rootfs_file) if vm.rootfs_file else None,
            "vcpus_count": vm.vcpus_count,
            "pci_enabled": vm.pci_enabled,
        },
    )

    # The mark survives the snapshot.
    vm.resume()
    connect(vm)
    reset(vm)
    assert guest_md5(vm) == marked_md5

    restored = microvm_factory.build_from_snapshot(snapshot)
    assert guest_md5(restored) == written_md5


class HostListener:
    """The host end of guest-initiated vsock connections to `port`."""

    def __init__(self, vm, uds_path, port):
        path = make_host_port_path(uds_path, port)
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.bind(path)
        # The jailed Firecracker runs as another user.
        os.chown(path, vm.jailer.uid, vm.jailer.gid)
        self.sock.listen(16)
        self.held = []
        self.lock = threading.Lock()
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        """Answer each `req` line; keep `hold` connections open."""
        while True:
            conn, _ = self.sock.accept()
            line = conn.recv(100).decode().strip()
            if line == "hold":
                with self.lock:
                    self.held.append(conn)
            else:
                conn.sendall(f"ack:{line}\n".encode())
                conn.close()

    def take_held(self):
        """The connections the guest holds open."""
        with self.lock:
            held, self.held = self.held, []
        return held


def peer_closed(conn, timeout=5.0):
    """Whether the other end closed `conn` within `timeout`."""
    conn.settimeout(timeout)
    try:
        return conn.recv(1) == b""
    except ConnectionResetError:
        return True
    except socket.timeout:
        return False


@NO_PCI
@pin_guest_kernel(GUEST_KERNEL_DEFAULT)
@pytest.mark.parametrize("hot_pages", [False, True])
def test_reset_vsock(uvm, hot_pages):
    """
    Vsock works across resets in both directions, and a reset closes every
    connection made since the mark, which the host sees as closed.
    """
    spawn(uvm)
    uvm.basic_config(vcpu_count=2, mem_size_mib=256, track_dirty_pages=True)
    uvm.add_net_iface()
    uvm.api.vsock.put(vsock_id="vsock0", guest_cid=3, uds_path="/v.sock")
    uvm.start()
    uds = str(Path(uvm.chroot()) / "v.sock")
    host = HostListener(uvm, uds, 5000)
    # A guest echo server on port 6000, there at the mark.
    start_guest_process(
        uvm,
        "socat -d -d VSOCK-LISTEN:6000,backlog=16,reuseaddr,fork EXEC:/bin/cat",
        "listening on",
    )
    mark(uvm, hot_pages=hot_pages)

    for cycle in range(5):
        out = uvm.ssh.check_output(
            f"echo req{cycle} | timeout 5 socat - VSOCK-CONNECT:2:5000"
        ).stdout
        assert f"ack:req{cycle}" in out
        # Every stream redirected, so the background job does not keep the
        # SSH session open.
        uvm.ssh.check_output(
            "nohup sh -c '(echo hold; sleep 3600) | socat - VSOCK-CONNECT:2:5000'"
            " </dev/null >/dev/null 2>&1 &"
        )
        with vsock_connect_to_guest(uds, 6000) as sock:
            sock.settimeout(5)
            sock.sendall(f"ping{cycle}".encode())
            assert sock.recv(100) == f"ping{cycle}".encode()
        held = []
        for _ in range(50):
            held += host.take_held()
            if held:
                break
            time.sleep(0.1)
        assert len(held) == 1, f"cycle {cycle}: {len(held)} held connections"

        stats = reset(uvm)
        assert stats["closed_vsock_connections"] >= 1
        assert peer_closed(held[0]), "a held connection stayed open"


@NO_PCI
@pin_guest_kernel(GUEST_KERNEL_DEFAULT)
@pytest.mark.parametrize("hot_pages", [False, True])
def test_reset_does_not_hang_guest(uvm, hot_pages):
    """
    Repeated resets of a busy guest never leave it unresponsive. This is
    the check behind two fixed hangs: an interrupt left active in the GIC
    (the reset could not clear it), and an arch timer interrupt left
    active, which needed the vCPU re-initialized.
    """
    spawn(uvm)
    uvm.basic_config(vcpu_count=2, mem_size_mib=256, track_dirty_pages=True)
    uvm.add_net_iface()
    uvm.start()
    # Timer and console interrupts in flight at the mark and at every
    # reset.
    uvm.ssh.check_output(
        "nohup sh -c 'while true; do sleep 0.001; done' >/dev/null 2>&1 &"
        " nohup sh -c 'while true; do echo x > /dev/console; sleep 0.01; done'"
        " >/dev/null 2>&1 &"
    )
    mark(uvm, hot_pages=hot_pages)
    reinit = 0
    for _ in range(40):
        stats = reset(uvm)
        reinit += stats["reinit_vcpus"]
        # `reset` reconnects over SSH; a hung guest fails there.
        uvm.ssh.check_output("true", timeout=10)
    print(f"vCPUs re-initialized over 40 resets: {reinit}")


@NO_PCI
@pin_guest_kernel(GUEST_KERNEL_DEFAULT)
def test_reset_refusals(uvm):
    """Marking and resetting are refused where documented."""
    spawn(uvm)
    uvm.basic_config(vcpu_count=1, mem_size_mib=256, track_dirty_pages=True)
    uvm.add_net_iface()
    uvm.start()
    with pytest.raises(RuntimeError, match="paused"):
        uvm.api.snapshot_reset_mark.put()
    uvm.pause()
    with pytest.raises(RuntimeError, match="no reset point"):
        uvm.api.snapshot_reset.put()
    uvm.api.snapshot_reset_mark.put()
    uvm.resume()
    with pytest.raises(RuntimeError, match="paused"):
        uvm.api.snapshot_reset.put()


@NO_PCI
@pin_guest_kernel(GUEST_KERNEL_DEFAULT)
def test_reset_needs_dirty_tracking(uvm, data_drive):
    """
    Marking needs dirty page tracking, and a refused mark leaves the
    drives alone: the guest's writes still reach the backing file.
    """
    spawn(uvm)
    uvm.basic_config(vcpu_count=1, mem_size_mib=256)
    uvm.add_net_iface()
    uvm.add_drive("data", data_drive, is_read_only=False, cache_type="Writeback")
    uvm.start()
    host_file = Path(uvm.chroot()) / data_drive.name
    before = file_md5(host_file)
    disconnect(uvm)
    uvm.pause()
    with pytest.raises(RuntimeError, match="dirty page tracking"):
        uvm.api.snapshot_reset_mark.put()
    uvm.resume()
    connect(uvm)
    change_guest(uvm, 0, discard=False)
    assert file_md5(host_file) == guest_md5(uvm) != before
