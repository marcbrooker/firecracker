# In-place reset

> [!WARNING]
>
> In-place reset is experimental. It is implemented on aarch64 only.

An in-place reset puts a running microVM back to a point marked earlier, without
starting a new Firecracker process or loading a snapshot. It is meant for
workloads that go back to the same state many times, such as testing and
fuzzing.

## API

Both requests need the microVM to be paused, except a reset with
`{"resume_vm": true}`.

- `PUT /snapshot/reset-mark` records the reset point: the vCPU, interrupt
  controller and device state, guest memory (see
  [what the mark copies](#what-the-mark-copies)), and starts an overlay on each
  writable drive (see [drives](#drives)). A later mark replaces it.
- `PUT /snapshot/reset` puts the microVM back to the reset point. It stays
  paused. The response reports how many guest pages were copied back and how
  long each part took. With `{"resume_vm": true}` the microVM may be running:
  Firecracker pauses it first, resets it and resumes it, so one request does a
  whole cycle (about 0.3 ms less than three). If the reset fails it stays
  paused. A reset refused before it changes anything (a drive or device is not
  as the mark left it) changes nothing. One that fails part way leaves the
  microVM partly reset: resuming it is refused until a reset succeeds or the
  microVM is marked again. A mark that fails after its checks leaves no mark and
  no overlay.
- While a drive is marked, `PATCH /drives/{id}` with a new `path_on_host` is
  refused.

```bash
curl --unix-socket /tmp/firecracker.socket -X PATCH 'http://localhost/vm' \
    -d '{"state": "Paused"}'
curl --unix-socket /tmp/firecracker.socket -X PUT \
    'http://localhost/snapshot/reset-mark' -d '{}'
curl --unix-socket /tmp/firecracker.socket -X PATCH 'http://localhost/vm' \
    -d '{"state": "Resumed"}'
# ... the guest runs ...
curl --unix-socket /tmp/firecracker.socket -X PATCH 'http://localhost/vm' \
    -d '{"state": "Paused"}'
curl --unix-socket /tmp/firecracker.socket -X PUT \
    'http://localhost/snapshot/reset' -d '{}'
curl --unix-socket /tmp/firecracker.socket -X PATCH 'http://localhost/vm' \
    -d '{"state": "Resumed"}'
# ... or, the same in one request:
curl --unix-socket /tmp/firecracker.socket -X PUT \
    'http://localhost/snapshot/reset' -d '{"resume_vm": true}'
```

## What a reset does

- Copies back the guest pages written since the mark, found from KVM's dirty log
  and Firecracker's own dirty bits. Dirty page tracking must be on
  (`track_dirty_pages` at boot, or on snapshot load).
- Drops every write to the drives since the mark: each drive reads as its
  backing file again (see [drives](#drives)). No drive data is copied.
- Puts each virtio device's queues, negotiated features and MMIO transport
  registers back. Frames waiting on a network device's tap are dropped (at most
  4,096 per reset).
- Closes every vsock connection, and every host socket still waiting for its
  `CONNECT` to be answered; the host end sees the socket close
  (`closed_vsock_connections` in the response counts them). The guest's side of
  them went back with its memory. The vsock device keeps listening for new host
  connections, and host-side port numbers keep counting up, so none is reused.
  - Like a snapshot, the mark sends the guest a vsock transport reset, which
    closes the connections the guest had then, also in the microVM that keeps
    running after the mark. Every reset returns the guest to that point, with
    the reset not yet acknowledged, so after each reset the guest acknowledges
    it again and starts with no connections.
  - Until the guest acknowledges it, data from the host waits. Data from the
    guest does not, so a guest that connects to the host does not wait for it.
- Sets every vCPU register back, timer counters included, so the guest clock
  goes back too, and restores the interrupt controller. Every interrupt's
  enable, pending and active bits are cleared before the saved ones are written:
  these registers are set and cleared through separate write-one-to-set and
  write-one-to-clear registers, so writing the saved state alone would keep an
  interrupt the guest was handling when paused active, and the guest would never
  see that line again.
  - The arch timer interrupts are the exception: KVM maps them to hardware and
    ignores a write of their active state from userspace. If the guest was
    handling one when paused, the reset re-initializes that vCPU
    (`KVM_ARM_VCPU_INIT`, then every register, as a restore does), which ends
    it; `reinit_vcpus` in the response counts these. Without this, the guest
    would never get another timer interrupt.
  - Registers the guest cannot change are not set: the ID and cache-type
    registers, the CCSIDR values and the firmware pseudo-registers (84 of 257 on
    a Graviton host).
  - The ITS is reset and its tables read back from guest memory only if its
    registers differ from the mark's. A reset needs the MMIO transport, so no
    device issues MSIs, and a guest that has consumed no ITS command since the
    mark has not changed its mappings. Its command queue offsets wrap only after
    a whole queue of commands, so a guest that issues exactly a multiple of the
    queue's length of commands between mark and reset keeps the mappings it
    made.

The KVM VM, its memory slots, vCPU threads, irqfds and ioeventfds stay as they
are, which is where most of a snapshot restore's time goes.

## What the mark copies

The mark copies only the guest pages it cannot get back another way, found from
`/proc/self/pagemap`:

- **Restored from a snapshot with the File backend.** Guest memory is a private
  mapping of the snapshot memory file, so a page the guest has not written still
  reads from the file. The mark copies only the pages written since the restore,
  and maps the file read-only to take the rest back from. That mapping shares
  the page cache with the guest's own, so it costs no private memory. The
  snapshot memory file must not change while the reset point is in use, which
  the restored microVM already needs: do not write a new snapshot into it.
- **Booted microVM.** A page the guest never touched reads as zero, so only the
  pages present (or swapped out) are copied.
- **Restored with the UFFD backend**, when the page fault handler serves a page
  from the snapshot again after Firecracker removes it, and the mark is given
  `{"uffd_refetch": true}`. The mark copies only the pages the handler has
  served. The first reset that finds one of the others written drops it with
  `MADV_DONTNEED` and reads it back, so the handler serves it from the snapshot
  again, and keeps that copy for later resets. Each such `madvise` waits for the
  handler to read its `UFFD_EVENT_REMOVE`. `uffd_layered_handler` behaves this
  way; the documented contract for balloon removes (serve zeros afterwards) does
  not, so do not set `uffd_refetch` with a handler that follows it, or the reset
  hands the guest zeros.
- **Otherwise** (UFFD without `uffd_refetch`, shared memfd or hugetlbfs memory,
  or no access to `/proc/self/pagemap`), all of guest memory is read, which
  under UFFD loads every page from the handler.

In every case a copied page that is all zero is recorded as zero instead of
kept, and a reset puts back runs of contiguous pages from the same source in one
copy.

A 512 MiB guest, marked after booting and writing 32 MiB, costs 78 MiB of
private memory at the mark instead of 512 MiB; restored from a snapshot and
marked, it costs about 1 MiB.

## Hot pages

`PUT /snapshot/reset-mark` with `{"hot_pages": true}` turns on KVM's manual
dirty-log protection for the rest of the microVM's life. Pages written in any of
the last 8 resets then stay writable, so the guest takes no write-protect fault
on them; each reset compares them with their marked contents and copies back
those that changed. This helps when the guest writes much the same pages every
time, and costs extra copying when the pages it writes keep moving.

## Drives

From the mark on, a writable drive's backing file holds the drive as it was at
the mark and is not written. Every write goes to an overlay: a sparse unnamed
file in the backing file's directory, written at the same offsets. A bitmap in
Firecracker's memory says, for each 4 KiB chunk, whether the overlay holds it; a
read takes each chunk from the overlay or the backing file. A reset clears the
bitmap. The overlay's blocks stay allocated and are reused by later writes, so
it grows to the most the guest wrote in one cycle and stays there.

- Any filesystem works: the overlay needs a regular file, not reflinks. Where
  the filesystem has no `O_TMPFILE`, it is a named file unlinked at once.
- A write that covers only part of a chunk not yet in the overlay first copies
  that chunk from the backing file. Linux guests write in 4 KiB blocks, so this
  is rare.
- The Async engine marks the chunks of a write when it completes successfully,
  so a failed write leaves them reading the backing file. (A failed whole-chunk
  write racing a partial write to the same chunk can still leave the rest of the
  chunk unwritten.)
- A discard punches a hole in the overlay (or writes zeros where holes cannot be
  punched); the backing file is untouched.
- A flush syncs the overlay. If Firecracker stops while marked, the backing file
  holds the drive as it was at the mark, and the writes since are lost.
- A new mark first writes the overlay's chunks into the backing file, which then
  holds the drive as it is now.
- The bitmap costs 32 KiB per GiB of drive.
- Both the Sync and the Async (io_uring) engines are supported. With Async:
  - the overlay is registered with the ring beside the backing file, and a read
    that spans both is submitted as one operation per run and completes once;
  - a partial-chunk copy-up is done synchronously before the write is submitted,
    and the chunks count as the overlay's from submission, so a read submitted
    after the write reads the overlay;
  - a reset first waits for every operation in flight and drops it (those
    requests belong to the discarded timeline), marking the guest memory reads
    wrote as dirty, so it is put back with the rest.

### Snapshots of a marked microVM

While marked, a drive's backing file is the drive as it was at the mark, not as
it is now. To snapshot a marked microVM whose guest has written to a drive, name
a file for that drive in `drive_outputs`; without one the snapshot is refused.
Firecracker writes the drive's current contents there and the snapshot names
that file as the drive's backing file, so a restore of the snapshot uses it. The
mark stays, and later resets work as before.

```bash
curl --unix-socket /tmp/firecracker.socket -X PUT \
    'http://localhost/snapshot/create' -d '{
        "snapshot_path": "./vmstate", "mem_file_path": "./mem",
        "drive_outputs": [{"drive_id": "data", "path": "./data.img"}]
    }'
```

The file is a reflink of the backing file where the filesystem allows it (XFS,
btrfs), else a copy that keeps the backing file's holes, with the overlay's
chunks written over it. `drive_outputs` works without a mark too, for any
virtio-block drive on the MMIO transport.

## Limits

- aarch64 only.
- Only MMIO virtio-block (raw images, Sync or Async engine, one queue, no worker
  threads), virtio-net and virtio-vsock devices. The mark is refused with any
  other device.
- The serial console, RTC and GPIO keep their state across a reset.
- VMGenID is not changed, so the guest is not told it went back. Every reset
  starts the guest from the same RNG state, as restoring one snapshot many times
  does (see [random for clones](random-for-clones.md)).
- With UFFD (unless `uffd_refetch`), shared memfd or hugetlbfs memory, the mark
  reads all of guest memory, and under UFFD that loads every page.
- `PUT /snapshot/reset` can write the pages it copied back to a file
  (`dirty_bitmap_path`), for measuring how stable a workload's dirty set is.

## Testing

- Kani proofs (`#[cfg(kani)] mod verification` next to the code) cover the
  reset's unsafe code and the overlay's bookkeeping: `reset.rs`,
  `reset/pristine.rs`, `io/overlay.rs`, `io/async_io.rs`, `utils/sys.rs` and the
  layered UFFD example. System calls go through `utils::sys`, whose stubs model
  the kernel. The retry loops in `utils::sys` have loop contracts
  (`-Z loop-contracts`), so they are proved for any number of iterations.
- `src/vmm/tests/reset.rs` resets a whole microVM and checks all of guest memory
  against the mark, and drives a block device through its queue on both IO
  engines, including a seeded differential test against a model of the disk.
  `test_sanitizers.py` runs it under ASan.
- `src/vmm/fuzz` has the `overlay` fuzz target, the same differential test
  driven by libFuzzer ([fuzzing](../fuzzing.md)).
- `tests/integration_tests/functional/test_in_place_reset.py` checks booted
  guests: a snapshot after each reset equals one taken at the mark (memory,
  drive, and every vCPU, interrupt controller and device field but the
  counters), their files, drive and clock after each reset, `drive_outputs`
  snapshots and restores, vsock, and that repeated resets never hang the guest.
- [in-place-reset-spec.md](in-place-reset-spec.md) lists what a reset promises
  and which of these checks each promise.
