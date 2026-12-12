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

A mark that fails after these checks (a system call failing) leaves no mark. A
reset that fails part way leaves the microVM paused, partly reset: it must be
marked or reset again, or discarded, not resumed.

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

| Property | Checked by | Gaps | | --- | --- | --- | | R1 | Integration:
`test_reset_restores_all_memory` (all guest memory equals the mark's after each
reset, plain and hot pages, host and guest writes); pytest
`test_reset_restores_guest_state` (tmpfs, drive, clock). Kani:
`verify_reset_slot`, `verify_reset_slot_hot`, `verify_put_back`, `verify_run`,
`verify_capture_slot`, `verify_refetch`, `verify_force_tlb_flush`. | vCPU
registers, GIC and device state are not compared with a restore at the mark. A
whole-machine check against a real restore is the next step. | | R2 | Kani:
`verify_runs`, `verify_prepare_write`, `verify_mark`, `verify_dirty_runs`,
`verify_clear`, `verify_zero_range`, `verify_copy_range`, `verify_split_parts`,
`verify_split_complete`. Integration: `test_drive_overlay_through_device`,
`test_drive_overlay_differential` (300 seeded sequences against a disk model,
both engines). Fuzz: `overlay`. Pytest: host file unchanged while marked, guest
reads the mark after reset. | Kani bounds are small (up to 3 chunks, 2 words);
loop contracts could lift them. | | R3 | Integration:
`test_drive_reset_with_read_in_flight`; differential test (resets with a read in
flight). Pytest: `test_reset_does_not_hang_guest`. Unit: GIC clear regression
test. | Network frames dropped: unit tests only. | | R4 | Kani:
`verify_write_out_to`. Integration: write-out compared with the model. Pytest:
`test_reset_snapshot_drive_outputs` (refusal, written-out file, restored guest,
mark survives). | | | R5 | Unit: vsock `drop_connections` and `reset_to_state`.
Pytest: `test_reset_vsock` (both directions, held connection closed). | | | R6 |
Pytest: `test_reset_does_not_hang_guest` (40 resets with timers and console
busy). Unit: GIC active-bit test. Scratch hang probe (0 of 40 hung). | The timer
re-init path depends on timing; it is not forced in a test. | | R7 |
Integration: `test_reset_preconditions` (including a refused mark keeping the
earlier one), `test_drive_reset_needs_mark`. Pytest: `test_reset_refusals`,
`test_reset_needs_dirty_tracking`. | Failures part way through a mark or reset
are not injected. | | R8 | Kani: every harness above runs with Kani's pointer
and arithmetic checks, through `utils::sys` stubs that model the kernel. ASan:
`src/vmm/tests/reset.rs` under `test_sanitizers.py`. | Kani checks the code's
own logic against modelled system calls, not the kernel. | | R9 | Benchmarks in
`README-FORK.md`. | No regression test. | | A1, A2, A7–A8 | Enforced or
documented; A1, A2 by R7's checks. | A3–A6 are trusted. | | A9 | Pytest suite
runs the jailed release binary with its filter. | |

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
