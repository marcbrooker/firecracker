# In-place reset: specification

This is what [in-place reset](in-place-reset.md) promises, what it assumes, and
what checks each promise. A property with no check, or only a partial one, says
so under **Gaps**.

## Terms

- **Mark**: the state recorded by `PUT /snapshot/reset-mark`, of a paused
  microVM.
- **Reset**: `PUT /snapshot/reset`, which puts a paused microVM back to the
  mark.
- **Restore at the mark**: a Full snapshot taken at the mark, with its drives
  copied at that moment, loaded into a new Firecracker process.
- **Guest-observable state**: everything the guest can read: guest memory, vCPU
  registers (including timer counters), the interrupt controller (GIC
  distributor, redistributors, ITS), each device's registers, queues and
  negotiated features, and the contents of its drives.
- **Excepted state**: what a reset deliberately does not put back, listed under
  R1.

## Properties

### R1. A reset is a restore at the mark

After a reset, the guest-observable state equals what a restore at the mark
would give, except for:

- the serial console, RTC and GPIO devices, which keep their state;
- VMGenID, which is not changed;
- vsock connections, which are all closed (R5);
- network frames that arrived after the mark, which are dropped;
- host-side state outside the microVM (sockets, files other than the drives).

The KVM VM, its memory slots and vCPU threads are the same ones, not recreated.

### R2. A marked drive reads as its overlay over its backing file

While marked, a read of a writable drive returns, for each 4 KiB chunk, the last
data written to that chunk since the mark (zeros after a discard), or else the
backing file's data. The backing file is not written. A reset makes every chunk
read from the backing file again. A new mark first writes the overlay's chunks
into the backing file, which then holds the drive as it is.

### R3. Nothing from before a reset shows after it

No I/O started, and no interrupt raised, before a reset completes into the guest
after it: drive operations in flight (Async engine) are waited for and dropped,
with the guest memory they wrote put back; interrupts the guest was handling are
cleared; network frames waiting on the tap are dropped.

### R4. Snapshots of a marked microVM are faithful

A snapshot of a marked microVM whose drive has writes since the mark is refused
unless the drive is listed in `drive_outputs`. A listed drive is written out
with its current contents (R2's view) and the snapshot names that file, so a
restore reads what the guest saw. The snapshot does not change the mark.

### R5. Vsock connections end at a reset

A reset closes every vsock connection the device holds, and every host socket
waiting for its `CONNECT`; the host sees them closed. The guest starts with no
connections. The device keeps accepting host connections, and host-side port
numbers are not reused.

### R6. A reset leaves the guest able to run

After a reset and resume, the guest makes progress: no interrupt line is left
active or pending such that the guest never sees it again (GIC SPIs, arch timer
PPIs).

### R7. Refused where unsupported, unchanged when refused

A mark is refused unless the microVM is paused, tracks dirty pages, runs on
aarch64 and has only supported devices (MMIO virtio-block on raw images with one
queue and no worker threads, virtio-net, virtio-vsock). A reset is refused
without a mark, or on a running microVM without `resume_vm`. A request refused
for one of these reasons changes nothing; in particular a refused mark keeps an
earlier one.

A reset is also refused, changing nothing, when a drive or device is not as the
mark left it: a writable drive not marked or without its overlay, a backing file
other than the marked one, a device the guest reset since the mark. While a
drive is marked, a new `path_on_host` for it is refused.

A mark that fails after these checks (a system call failing) leaves no mark and
no overlay. A reset that fails part way leaves the microVM paused, partly reset:
it must be marked or reset again, or discarded; resuming it is refused.

### R8. Memory safety

The reset's code has no undefined behaviour: every raw pointer it writes through
or hands to the kernel (guest memory slots, the snapshot memory mapping, the
overlay's I/O buffers, io_uring buffers) stays within its allocation, and every
system call's result is checked.

### R9. Cost

A reset's cost grows with what the guest changed since the mark, not with the
microVM's size: guest pages written, drive chunks written (dropped without
copying), and the fixed vCPU and interrupt controller state. The mark's memory
cost is the pages it cannot get back another way (see
[what the mark copies](in-place-reset.md#what-the-mark-copies)).

## Assumptions

A reset is correct only while these hold. **Enforced** ones are checked by
Firecracker; the others are the caller's responsibility or properties of the
host.

- **A1. Paused** (enforced): vCPUs are stopped and device emulation is idle
  during mark and reset.
- **A2. MMIO devices only** (enforced): no device can issue MSIs, so the ITS
  mappings change only through guest ITS commands.
- **A3. ITS command count**: the guest does not issue an exact multiple of the
  ITS command queue's length of commands between mark and reset (the queue
  offsets would match the mark's and the ITS would not be reset).
- **A4. Dirty tracking is complete**: every guest page written since the mark
  appears in KVM's dirty log or Firecracker's own dirty bitmap. Device writes
  (queue rings, drive reads) are recorded in Firecracker's bitmap.
- **A5. KVM GIC semantics**: enable, pending and active bits are changed through
  write-one-to-set and write-one-to-clear registers; userspace writes of a
  hardware-mapped timer PPI's active state are ignored; `KVM_ARM_VCPU_INIT`
  clears it.
- **A6. Manual dirty-log protection** (hot pages): `KVM_CLEAR_DIRTY_LOG`
  write-protects the pages it clears, and a TLB flush follows when any page is
  write-protected.
- **A7. Stable memory sources**: the snapshot memory file of a File-restored
  microVM does not change while marked; with `uffd_refetch`, the page fault
  handler serves a page from the snapshot again after `UFFD_EVENT_REMOVE`.
- **A8. Stable backing files**: nothing else writes a marked drive's backing
  file, and its directory stays writable and on the same filesystem.
- **A9. System calls**: the seccomp filter allows the calls the reset makes
  (`resources/seccomp/aarch64-unknown-linux-musl.json`).

## Checks

### R1

- Pytest `test_reset_equals_snapshot_at_mark`: a Full snapshot taken after each
  reset equals one taken at the mark, in all of guest memory, the written-out
  drive, and every field of the microVM state (vCPU registers, GIC, devices),
  except the timer counters (checked to have gone back) and the vsock host port
  counter (R5). Both engines, hot pages on and off; between resets the guest
  moves its interrupts to another vCPU and uses the network, vsock and the
  drive. It fails when the core registers, the GIC or a block queue are left
  unrestored.
- Integration: `test_reset_restores_all_memory` (all of guest memory, under
  ASan).
- Pytest: `test_reset_restores_guest_state` (tmpfs, drive, clock).
- Kani: `verify_reset_slot`, `verify_reset_slot_hot`, `verify_put_back`,
  `verify_run`, `verify_capture_slot`, `verify_refetch`, `verify_keep_copy`,
  `verify_force_tlb_flush`.
- **Gaps**: a snapshot holds what Firecracker saves, so state outside it
  (KVM-internal state such as a timer interrupt's active bit, and the excepted
  devices) is checked only through its effects (R6).

### R2

- Kani: `verify_runs`, `verify_prepare_write`, `verify_mark`,
  `verify_dirty_runs`, `verify_clear`, `verify_zero_range`, `verify_copy_range`,
  `verify_split_parts`, `verify_split_complete`.
- Integration: `test_drive_overlay_through_device`,
  `test_drive_overlay_differential` (300 seeded sequences against a model of the
  disk, both engines).
- Fuzz: `overlay`.
- Pytest: the host file is unchanged while marked; the guest reads the mark's
  contents after each reset; the written-out drive matches.
- **Gaps**: Kani's bounds are small (up to 3 chunks, 2 bitmap words). Loop
  contracts would lift them, but Kani 0.68 cannot yet abstract these loops (see
  R8).

### R3

- Integration: `test_drive_reset_with_read_in_flight`; the differential test's
  resets with a read in flight.
- Pytest: `test_reset_does_not_hang_guest`.
- Unit: the GIC clear regression test.
- **Gaps**: dropped network frames are covered by unit tests only, which need
  root for a tap device.

### R4

- Kani: `verify_write_out_to`.
- Integration: the written-out drive compared with the model.
- Pytest: `test_reset_snapshot_drive_outputs` (the refusal, the written-out
  file, the restored guest, the mark surviving);
  `test_reset_equals_snapshot_at_mark`.

### R5

- Unit: vsock `drop_connections` and `reset_to_state`.
- Pytest: `test_reset_vsock` (both directions; a held connection closed).

### R6

- Pytest: `test_reset_does_not_hang_guest` (40 resets with timers and console
  busy).
- Unit: the GIC active-bit test.
- **Gaps**: the vCPU re-init path depends on timing and is not forced in a test.

### R7

- Integration: `test_reset_preconditions` (including a refused mark keeping the
  earlier one), `test_drive_reset_needs_mark`.
- Pytest: `test_reset_refusals`; `test_reset_needs_dirty_tracking` (the guest's
  writes reach the backing file after a refused mark).
- Unit (`reset::tests`, failures injected part way): a failed mark leaves no
  overlay and no mark; a refused reset changes nothing; `Resume` is refused
  after a failed reset; a marked drive's new path is refused; a snapshot is
  refused while a drive without a mark has unsaved overlay bytes. Integration:
  `test_reset_retry_after_failed_reset`.
- **Gaps**: not every system call of a mark or a reset has an injected failure.

### R8

- Kani: every harness above, with Kani's pointer and arithmetic checks, through
  `utils::sys` stubs that model the kernel.
- Kani loop contracts (`-Z loop-contracts`): `pread_exact` and `pwrite_all`, the
  retry loops every overlay copy and write-out goes through, are proved for any
  number of short reads or writes (and an `EINTR`), on buffers of any length up
  to 4 KiB, instead of a few iterations.
- ASan: `src/vmm/tests/reset.rs` under `test_sanitizers.py`.
- **Gaps**: Kani checks the code against modelled system calls, not the kernel
  itself. The other loops (overlay runs and bitmaps, `copy_range`, `zero_range`,
  the write-out's extents, the reset's page loops) stay bounded: with Kani 0.68
  a loop contract fails when the loop body calls `min` or a closure (CBMC runs
  out of memory), or uses `?` or builds values Kani cannot list as modified (the
  inferred write set misses compiler temporaries), and the stubs had to avoid
  closures for the same reason.

### R9

- Benchmarks in `README-FORK.md`.
- **Gaps**: no regression test.

### Assumptions

- A1, A2 and A7 (what the mark copies from) are enforced or documented; R7's
  checks cover A1 and A2.
- A9: the pytest suite runs the jailed release binary with its filter.
- **Gaps**: A3 to A6 and A8 are trusted.

## Bugs these checks found

- Writing R7 down: a mark refused for lack of dirty tracking (or because hot
  pages were not available) had already started the drives' overlays, so the
  guest's writes after the refusal went to an unnamed overlay, not the backing
  file, and were lost when Firecracker stopped. Every check now comes before the
  first change.
- The default seccomp filter killed Firecracker on the first mark or reset (A9;
  found by the pytest suite).
- The overlay file was created in a host path a jailed Firecracker cannot reach
  (A8; pytest).
- In the static musl release build, `copy_file_range` was linked to nothing and
  every copy-up and write-out copied nothing (R2, R4; pytest).
- Two harness bugs Kani found: an overflow in `verify_refetch`'s and the reset
  harnesses' input setup.
- Earlier, before these checks: a GIC interrupt left active by the reset, and an
  arch timer interrupt left active (R6; random stress).
- An Unveil run (Lean models, model checking, a failing test per finding) found
  further defects, all but one now fixed; see
  [in-place-reset-unveil.md](in-place-reset-unveil.md).
