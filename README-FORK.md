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
copies back only the guest pages written since the mark, drops the drives'
writes since the mark (they go to a copy-on-write overlay; any filesystem
works), and puts the vCPUs, the interrupt controller and the virtio-block,
virtio-net and vsock devices back in place (vsock connections are closed). The
KVM VM, its memory slots and the vCPU threads stay.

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
  and marked, is reset each cycle with one `PUT /snapshot/reset`
  `{"resume_vm": true}` request.

Workloads: **noop** (`true`); **web** (100 small GETs and one 1 MiB GET with
`curl` against the server in the snapshot); **sqlite** (a Python start, an
in-memory SQLite table of 20,000 rows, an index, 500 lookups). "Cycle" is the
whole cycle as the host sees it, including sending the workload over the serial
console. Medians:

| workload | config              | back to snapshot | workload (in guest) | cycle       | CPU      | PSS     |
| -------- | ------------------- | ---------------- | ------------------- | ----------- | -------- | ------- |
| noop     | restore, File       | 4.8 ms           | 1.3 ms              | 13.4 ms     | 11.9 ms  | 46 MiB  |
|          | restore, UFFD       | 6.9 ms           | 2.3 ms              | 27.9 ms     | 25.4 ms  | 58 MiB  |
|          | reset               | 0.8 ms           | 1.0 ms              | 6.6 ms      | 6.3 ms   | 52 MiB  |
|          | reset, hot pages    | 0.8 ms           | 0.8 ms              | **5.4 ms**  | 5.4 ms   | 52 MiB  |
|          | reset, UFFD refetch | 0.8 ms           | 1.0 ms              | 6.6 ms      | 6.4 ms   | 63 MiB  |
| web      | restore, File       | 5.6 ms           | 106.6 ms            | 120.3 ms    | 120.7 ms | 81 MiB  |
|          | restore, UFFD       | 7.7 ms           | 149.0 ms            | 175.2 ms    | 172.8 ms | 116 MiB |
|          | reset               | 1.8 ms           | 95.4 ms             | 102.6 ms    | 105.0 ms | 105 MiB |
|          | reset, hot pages    | 2.3 ms           | 84.6 ms             | **91.9 ms** | 94.1 ms  | 106 MiB |
|          | reset, UFFD refetch | 1.6 ms           | 94.8 ms             | 102.0 ms    | 104.3 ms | 135 MiB |
| sqlite   | restore, File       | 5.7 ms           | 75.7 ms             | 91.7 ms     | 92.0 ms  | 61 MiB  |
|          | restore, UFFD       | 7.6 ms           | 97.5 ms             | 126.9 ms    | 125.1 ms | 88 MiB  |
|          | reset               | 1.3 ms           | 67.5 ms             | 76.4 ms     | 78.5 ms  | 80 MiB  |
|          | reset, hot pages    | 1.5 ms           | 62.8 ms             | **71.3 ms** | 73.6 ms  | 81 MiB  |
|          | reset, UFFD refetch | 1.3 ms           | 67.4 ms             | 76.6 ms     | 78.6 ms  | 100 MiB |

- Getting back to the snapshot takes 0.8-2.3 ms with a reset and 4.8-5.7 ms with
  a File restore.
- Most of the gain is in the workload: a fresh restore pays a first-touch fault
  on every page the workload uses. The workload runs about 11% faster after a
  reset and 17-21% faster after a hot-page reset.
- Per cycle, reset is 2.0x faster on noop (2.5x with hot pages) and 15-17%
  faster on web and sqlite; hot-page reset is 22-24% faster. CPU per cycle falls
  by about as much.
- Restoring through UFFD is the slowest, because every first touch goes through
  the handler.
- A reset microVM uses 6-24 MiB more PSS than a fresh File restore: its copy of
  the pages written before the mark, and the pages it keeps resident.
- The UFFD-refetch reset now runs the web workload as fast as the File-based
  reset. An earlier run measured it about 11 ms slower; the gap was not
  investigated and has not come back.
- Restore cycles leave out tearing down the previous Firecracker process, which
  slightly favours restore.

### Where a reset's time goes

The same snapshot, one microVM restored (File) and marked, 30 measured cycles
per row; host-timed medians of the reset cycle alone (the workload not
included). "3 requests" is pause, reset, resume; "1 request" is
`{"resume_vm": true}`. "Machine state" is the part of the reset that sets the
vCPUs, the interrupt controller and the virtio devices back, as Firecracker
reports it.

| workload | mode      | cycle before | cycle, 3 requests | cycle, 1 request | machine state   |
| -------- | --------- | ------------ | ----------------- | ---------------- | --------------- |
| noop     | plain     | 1.19 ms      | 0.89 ms           | **0.67 ms**      | 0.59 -> 0.31 ms |
|          | hot pages | 1.10 ms      | 0.82 ms           | **0.59 ms**      | 0.58 -> 0.30 ms |
| web      | plain     | 2.34 ms      | 2.11 ms           | **1.72 ms**      | 0.62 -> 0.34 ms |
|          | hot pages | 2.73 ms      | 2.39 ms           | **2.13 ms**      | 0.62 -> 0.34 ms |
| sqlite   | plain     | 1.83 ms      | 1.56 ms           | **1.30 ms**      | 0.61 -> 0.33 ms |
|          | hot pages | 1.98 ms      | 1.70 ms           | **1.48 ms**      | 0.60 -> 0.33 ms |

- The machine-state step halved. Of its 0.6 ms, about 0.23 ms was KVM reading
  the ITS tables back from guest memory, now skipped when the guest has not
  touched the ITS; and 84 of 257 vCPU registers, which the guest cannot change,
  are no longer set (about 0.05 ms).
- One request instead of three saves 0.22-0.39 ms of HTTP round trips.
- What is left: copying guest pages back (about 0.25 us a page, 0.7-1.2 ms on
  web and sqlite), the distributor registers (about 0.16 ms, 192 of them
  interrupt routing), the remaining vCPU registers (about 0.11 ms) and the
  request itself (about 0.15 ms).
- Hot pages make the reset itself slower on web and sqlite: comparing a hot page
  costs more than the write-protect fault it saves. They still win per cycle,
  because the workload runs faster without those faults.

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
