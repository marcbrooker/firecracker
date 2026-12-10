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

The handler keeps a removed range registered and serves it from the layers
again, which in-place reset needs (see below).

### In-place reset

Commits da231d9ab, fdf2cbd27, 14a25bf38, 44040ef97. Experimental, aarch64 only.

`PUT /snapshot/reset-mark` and `PUT /snapshot/reset` put a paused microVM back
to a marked point without starting a new process or loading a snapshot. A reset
copies back only the guest pages and drive ranges written since the mark, and
puts the vCPUs, the interrupt controller and the virtio-block and virtio-net
devices back in place. The KVM VM, its memory slots and the vCPU threads stay.

- **What the mark keeps.** The mark copies only the guest pages it cannot get
  back another way, found from `/proc/self/pagemap`. For a microVM restored with
  the File backend, pages not written since the restore come back from a
  read-only mapping of the snapshot file. For a booted microVM, untouched pages
  come back as zeros. With the UFFD backend and `{"uffd_refetch": true}`, pages
  the handler has not served yet are fetched from it again, once, the first time
  a reset needs them. A page that is all zero is never kept.
- **Hot-page mode** (`{"hot_pages": true}` on the mark) uses KVM's manual
  dirty-log protection to leave frequently written pages writable between
  resets, so the guest takes no write-protect fault on them.

See [in-place reset](docs/snapshotting/in-place-reset.md) for the API and its
limits.

## Performance

### Reset versus restoring from a snapshot

Measured on this code (release build) on a Graviton host (64 vCPUs, Linux 6.18,
`HZ=100`, XFS, otherwise idle). One snapshot of a 1 vCPU, 512 MiB guest with a
16 MiB data drive, taken after it booted, started a Python HTTP server on
loopback and ran each workload twice. Each configuration then ran 20 measured
cycles per workload (after 3 warm-up cycles) of "get back to the snapshot state,
run the workload":

- **restore**: a new Firecracker process loads the snapshot and resumes, with a
  reflink copy of the drive and no dirty tracking; with the UFFD backend,
  `uffd_layered_handler` is started too.
- **reset**: one microVM, restored once (File backend; UFFD for the refetch row)
  and marked, is reset each cycle.

Workloads: **noop** (`true`); **web** (100 small GETs and one 1 MiB GET with
`curl` against the server in the snapshot); **sqlite** (a Python start, an
in-memory SQLite table of 20,000 rows, an index, 500 lookups). "Cycle" is the
whole cycle as the host sees it, including sending the workload over the serial
console. Medians:

| workload | config              | back to snapshot | workload (in guest) | cycle       | CPU      | PSS     |
| -------- | ------------------- | ---------------- | ------------------- | ----------- | -------- | ------- |
| noop     | restore, File       | 4.6 ms           | 1.3 ms              | 13.2 ms     | 12.0 ms  | 46 MiB  |
|          | restore, UFFD       | 7.2 ms           | 2.3 ms              | 27.4 ms     | 24.6 ms  | 58 MiB  |
|          | reset               | 1.4 ms           | 1.0 ms              | 7.1 ms      | 6.8 ms   | 52 MiB  |
|          | reset, hot pages    | 1.3 ms           | 0.8 ms              | **6.0 ms**  | 5.8 ms   | 52 MiB  |
|          | reset, UFFD refetch | 1.4 ms           | 1.0 ms              | 7.1 ms      | 6.7 ms   | 62 MiB  |
| web      | restore, File       | 5.7 ms           | 108.4 ms            | 122.4 ms    | 122.9 ms | 82 MiB  |
|          | restore, UFFD       | 7.4 ms           | 150.7 ms            | 176.6 ms    | 174.2 ms | 116 MiB |
|          | reset               | 2.4 ms           | 95.2 ms             | 103.4 ms    | 105.4 ms | 106 MiB |
|          | reset, hot pages    | 2.8 ms           | 87.7 ms             | **95.5 ms** | 97.8 ms  | 106 MiB |
|          | reset, UFFD refetch | 2.2 ms           | 106.1 ms            | 114.2 ms    | 116.4 ms | 134 MiB |
| sqlite   | restore, File       | 5.7 ms           | 76.7 ms             | 92.9 ms     | 93.0 ms  | 61 MiB  |
|          | restore, UFFD       | 7.8 ms           | 99.2 ms             | 127.4 ms    | 125.5 ms | 88 MiB  |
|          | reset               | 2.0 ms           | 68.6 ms             | 78.3 ms     | 80.3 ms  | 81 MiB  |
|          | reset, hot pages    | 2.1 ms           | 61.5 ms             | **70.8 ms** | 72.5 ms  | 81 MiB  |
|          | reset, UFFD refetch | 1.8 ms           | 67.7 ms             | 76.9 ms     | 78.8 ms  | 100 MiB |

- Getting back to the snapshot takes 1.3-2.8 ms with a reset and 4.6-5.7 ms with
  a File restore.
- Most of the gain is in the workload: a fresh restore pays a first-touch fault
  on every page the workload uses. The workload runs 12-20% faster after a reset
  and 20-24% faster after a hot-page reset.
- Per cycle, reset is about 2x faster on noop and 16% faster on web and sqlite;
  hot-page reset is 22-24% faster. CPU per cycle falls by about as much.
- Restoring through UFFD is the slowest, because every first touch goes through
  the handler.
- A reset microVM uses 6-25 MiB more PSS than a fresh File restore: its copy of
  the pages written before the mark, and the pages it keeps resident.
- Not yet understood: the UFFD-refetch reset runs the web workload about 11 ms
  slower than the File-based reset.
- Restore cycles leave out tearing down the previous Firecracker process, which
  slightly favours restore.

### What a mark costs in memory

512 MiB guest that has written 32 MiB (debug build). Private memory (`RssAnon`)
the mark adds:

| microVM                                   | before this fork's changes | now    | mark time        |
| ----------------------------------------- | -------------------------- | ------ | ---------------- |
| booted                                    | 512 MiB                    | 73 MiB | 203 ms -> 48 ms  |
| restored from a File-backed Full snapshot | 512 MiB                    | 1 MiB  | 159 ms -> 15 ms  |
| restored with UFFD, `uffd_refetch`        | 582 MiB                    | 2 MiB  | 1447 ms -> 15 ms |

### Earlier measurements

These come from the earlier version of this code on the
`firecracker-snapshot-tree` branch (1 vCPU, 256 MiB guests).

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

**Worlds of several VMs.** Restoring a 3-VM world from snapshots through the
test harness took 72 ms; an in-place reset of the same world took 5.3 ms with 8
MiB written per VM, and 7.9 ms with 64 MiB.
