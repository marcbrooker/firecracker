# About this fork

This fork is upstream Firecracker (`main` at cc139d86c) plus two changes.

## Changes

### Restoring snapshot chains: `uffd_layered_handler`

Commits 062b12536, 10d4795f1, 7469b275b (the same change as upstream PR
[#6320](https://github.com/firecracker-microvm/firecracker/pull/6320)).

A new example page-fault handler restores a microVM from one Full snapshot
followed by any number of Diff snapshots, without merging them first. It builds
a read-only view of the layers in which each page comes from the newest layer
that has it, and serves page faults from that view through the existing
`UffdHandler`. The only change to shared code is
`Runtime::with_backing_memory()`, which lets a handler supply its own memory.
The integration test `test_snapshot_tree.py` builds a small tree of snapshots,
restores every level and checks that branches are isolated. See
[handling page faults on snapshot resume](docs/snapshotting/handling-page-faults-on-snapshot-resume.md).

### In-place reset

Commit da231d9ab. Experimental, aarch64 only.

`PUT /snapshot/reset-mark` and `PUT /snapshot/reset` put a paused microVM back
to a marked point without starting a new process or loading a snapshot. A reset
copies back only the guest pages and drive ranges written since the mark, and
puts the vCPUs, the interrupt controller and the virtio-block and virtio-net
devices back in place. The KVM VM, its memory slots and the vCPU threads stay.
An optional hot-page mode (`{"hot_pages": true}` on the mark) uses KVM's manual
dirty-log protection to leave frequently written pages writable between resets.
See [in-place reset](docs/snapshotting/in-place-reset.md) for the API and its
limits.

## Performance

Measured on a Graviton host (64 vCPUs, Linux 6.18, `HZ=100`, XFS) with 1 vCPU,
256 MiB guests, each with one 16 MiB writable drive and one network device. The
numbers come from the earlier version of this code on the
`firecracker-snapshot-tree` branch. The port to current upstream has been
checked for correctness on real guests but has not been benchmarked again.

**Reset versus restoring from snapshots.** Before the reset work, restoring a
3-VM world from snapshots took 157 ms. Two fixes brought it to 72 ms:
registering guest memory before creating vCPUs, which upstream now also does,
and faster polling in the test harness. An in-place reset of the same world
takes:

| world | dirtied per VM | reset, median | per VM: memory / drive / vCPUs, GIC, devices |
| ----- | -------------- | ------------- | -------------------------------------------- |
| 1 VM  | 1 MiB          | 2.9 ms        | 0.6 ms / 0.02 ms / 0.6 ms                    |
| 3 VMs | 8 MiB          | 5.3 ms        | 1.1 ms / 0.02 ms / 0.6 ms                    |
| 3 VMs | 64 MiB         | 7.9 ms        | 3.9 ms / 0.02 ms / 0.6 ms                    |

That is about 14 times faster than the 72 ms restore. Marking takes about 100 ms
per VM, once (less since the change below).

**What a mark costs in memory** (512 MiB guest that has written 32 MiB, debug
build). The mark copies only the guest pages it cannot get back from the
snapshot file or as zeros:

| microVM                                   | private memory added | mark time       |
| ----------------------------------------- | -------------------- | --------------- |
| booted                                    | 512 MiB -> 78 MiB    | 203 ms -> 48 ms |
| restored from a File-backed Full snapshot | 512 MiB -> 1 MiB     | 159 ms -> 19 ms |

**What dirty tracking costs the guest.** After each reset, KVM write-protects
guest pages again, so the guest's first write to each page takes a fault: about
1.2 us per page in a minimal test guest, and 1.8 us per page in a Linux guest. A
fresh snapshot restore pays more, about 2 us for the first touch of every page,
reads included.

**How stable the dirty set is.** Run with the same input, a reset guest writes
exactly the same pages every cycle, even when the workload uses the guest's
random number generator, because the generator is reset too. With varying input,
the pages written in any of the last 8 cycles cover about 99% of the next
cycle's pages.

**Hot-page mode** (guest work plus reset, per cycle, 30 cycles per workload):

| workload                                 | plain reset | hot pages | change |
| ---------------------------------------- | ----------- | --------- | ------ |
| Python, same program each cycle          | 83.6 ms     | 75.5 ms   | -10%   |
| Python, work size varies by input        | 82.5 ms     | 74.7 ms   | -9%    |
| tmpfs file and drive writes, 1 to 16 MiB | 31.6 ms     | 27.4 ms   | -13%   |
| 4 MiB overwrite at a moving offset       | 15.5 ms     | 16.1 ms   | +4%    |

Hot-page mode helps when the guest writes much the same pages every cycle. It
loses when the written pages keep moving, because the guest then avoids few
faults while each reset compares many pages.
