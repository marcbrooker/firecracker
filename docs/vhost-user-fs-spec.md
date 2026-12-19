# vhost-user-fs: specification

This spec describes the expected behaviour of a `vhost-user-fs` device in Firecracker: 
a `virtio-fs` device whose filesystem is served by an external `vhost-user` backend,
such as virtiofsd.

## Terms

- **Device**: Firecracker's virtio-fs device (virtio device ID 26), a
  vhost-user frontend. It owns the transport registers the guest sees; the
  backend processes the queues.
- **Backend**: a separate process, such as `virtiofsd`, reached over the Unix
  socket named in the device's configuration. Firecracker does not trust it:
  everything it sends Firecracker is checked (F9). The guest trusts it with
  all of guest memory (A1).
- **Exchange**: one vhost-user request from the device and, where the protocol
  has one, its reply.
- **Config**: the virtio-fs configuration space, 40 bytes: a 36-byte `tag`,
  NUL-padded, then `num_request_queues`, a little-endian `u32`.
- **Guest-controlled input**: transport register reads and writes in any order
  with any values, and the guest's queue configuration.

## Properties

### F1. The guest sees the backend's file system device

The guest sees device ID 26, which is virtio-fs. When it reads the config, it
gets exactly the bytes the backend gave us when the device was configured.
Reads past the end return zeros, like Firecracker's other devices do. If the
guest writes to the config, we ignore it. The config never changes after boot,
so the config generation stays at 0.

### F2. Features are the agreed intersection

The device only offers the guest features that both it and the backend
support. Today that's just `VIRTIO_F_VERSION_1`. We never offer
`VIRTIO_FS_F_NOTIFICATION`, so there's no notification queue. The guest can
only acknowledge features we offered, because the transport refuses anything
else. Whatever it acknowledges is exactly what we pass to the backend in
`SET_FEATURES`, plus `VHOST_USER_F_PROTOCOL_FEATURES` if that was negotiated.

### F3. Queues match the config, and only ready queues reach the backend

The device has `1 + num_request_queues` queues: the high-priority queue at
index 0, then the request queues. When the device activates, the backend gets
exactly the queues the guest marked as ready. Each one keeps its index, its
size and its ring addresses, and gets one kick eventfd and one call eventfd. A
queue the guest never made ready is never sent. If no queue is ready,
activation fails.

### F4. No shared memory, so every request goes through the backend

The device doesn't expose any shared memory region. On MMIO, reading
`SHMLenLow`, `SHMLenHigh`, `SHMBaseLow` or `SHMBaseHigh` returns `0xffffffff`,
which means "no region", and writes to `SHMSel` are ignored. On PCI, we don't
list a shared memory capability. So the guest gets no DAX window, and the only
way it can reach file contents is by sending requests on the queues.

### F5. The backend gets guest memory and nothing else

In `SET_MEM_TABLE` we send the backend the guest's memory regions and nothing
more: DRAM plus any hotplug region, each as a file descriptor of the memfd
behind it. No other Firecracker memory is shared.

### F6. Invalid configuration is refused before boot, with a reason

`PUT /fs/{fs_id}` (and the `fs-devices` key in the config file) is refused, and
nothing gets attached, when:

- `fs_id` is empty, doesn't match the id in the path, or is already taken;
- we can't connect to the socket, or the backend doesn't accept the
  connection within the bound (F7);
- the backend doesn't offer `VIRTIO_F_VERSION_1`, or doesn't negotiate the
  `CONFIG` and `MQ` protocol features;
- the backend's config isn't 40 bytes; its `tag` is empty, or has a byte after
  the first NUL that isn't NUL; or its `num_request_queues` is 0 or more than
  `MAX_REQUEST_QUEUES` (8);
- the socket's send buffer can't be made `ACTIVATION_SEND_BUFFER` (128 KiB)
  bytes, because the host's `net.core.wmem_max` is lower (A6);
- the microVM is already running (we don't support device hotplug).

Every refusal says what caused it.

### F7. Every exchange with the backend is bounded

During configuration (`PUT /fs/{fs_id}`), we wait at most `BACKEND_TIMEOUT`
(5 s) in total for the backend to accept the connection, read and reply. That's
one bound on the connect and the whole exchange, not on each step. A backend
whose listen queue is full holds the connect only until the bound passes. Once
it passes, Firecracker shuts down the socket, refuses the request (F6) and
attaches nothing.

Activation doesn't wait for any reply at all. We don't negotiate `REPLY_ACK`,
so none of the activation messages expect one, and the vCPU that activates the
device only ever writes to the socket. Those writes never wait for the backend
to read, because every activation message fits in the socket's send buffer
(A6). If a write fails, activation fails. The device then sets
`DEVICE_NEEDS_RESET`, the same as any failed activation, and Firecracker keeps
running.

Activation is not bounded by time, because nothing on the vCPU thread can end
a blocked write. The vhost crate retries a write that would block for ever
(`Connection::send_iovec_all` retries `EAGAIN`), so neither a send timeout nor
a non-blocking socket would end it. A watchdog thread would need `clone` and
`shutdown`, which the vCPU seccomp filter doesn't allow. So the device makes
sure the writes can't block instead (A6).

### F8. Losing the backend is detected and reported

If the backend closes its socket or dies after activation, Firecracker notices
within one iteration of its event loop. It logs an error, increments
`fs_<fs_id>.backend_lost`, and sets `DEVICE_NEEDS_RESET` with a configuration
change interrupt so the guest finds out. Firecracker and the microVM's other
devices keep running.

Firecracker does not complete the requests the backend had taken and not
answered. The guest ends them only if it set a FUSE request timeout before
it mounted the share, which needs Linux 6.14 or later:

```sh
echo 15 > /proc/sys/fs/fuse/default_request_timeout   # seconds; 15 is the minimum
mount -t virtiofs <tag> <mount point>
```

When a request goes unanswered for that long, the guest kernel aborts the
connection. Requests outstanding then fail with `ECONNABORTED`, and every
later operation on the mount fails at once with `ENOTCONN`. The guest must
then leave the dead mount in place: unmounting it waits forever for the
outstanding queue entries. To use the share again it needs a new device, and
so a new microVM. The same timeout also aborts the connection when a live
backend takes longer than that to answer.

Without the timeout (Linux before 6.14, or a guest that does not set it),
the tasks waiting on those requests block forever, and `SIGKILL` leaves them
in uninterruptible sleep. We found no other way out for the guest: a virtio-fs
connection has no fusectl entry to abort, and a forced unmount does not abort
it (while tasks wait on it, it fails with "target is busy"). A lazy unmount
(`umount -l`) at least detaches the mount, so new operations on that path no
longer reach it.

Firecracker does not answer the requests itself because it cannot tell which
ones are outstanding. The backend completes requests out of order, and the
guest reuses an available-ring slot once its request completes, so the rings
in guest memory do not say which descriptor heads the backend still holds. A
reply Firecracker wrote to a head the driver had already taken back would
corrupt whatever request owns it now. The protocol answer is
`VHOST_USER_PROTOCOL_F_INFLIGHT_SHMFD`, a shared region where the backend
records the heads it holds, but `virtiofsd` (rust-vmm `vhost-user-backend`)
does not support it.

### F9. Neither the guest nor the backend can crash Firecracker

Nothing the guest controls, and nothing the backend sends back, can make
Firecracker panic, abort or hit undefined behaviour. That includes replies of
any length or value, and a socket closed at any step. The device code is all
safe Rust.

### F10. Other features are supported or refused, never silently wrong

| Feature | With a vhost-user-fs device |
|---|---|
| Snapshot create | Refused, naming the device. A snapshot can't hold the backend's state. |
| Snapshot restore | Can't happen: the snapshot format has no fs device state, so no snapshot, crafted or not, can name an fs device. |
| Nitro Enclaves | Refused before the enclave is built, naming the device. The enclave builder doesn't attach it, and a backend couldn't map an enclave's memory. |
| In-place reset (`reset-mark`, `reset`) | Refused, like any device in-place reset doesn't support (in-place reset R7). The backend writes guest memory outside Firecracker's dirty tracking, so a reset would miss those pages. |
| Device hotplug | Refused (F6). |
| Guest device reset (status 0) | Not supported, same as vhost-user-block. The device goes to `FAILED` and keeps its backend connection. |
| Memory hotplug (virtio-mem) | Supported, with the same caveat Firecracker documents for every vhost-user device: it can't stop a backend from reading unplugged memory. |
| Balloon | Supported. Discarded pages are released with `MADV_REMOVE`, so the backend reads them as zero too. |
| MMIO and PCI transports | Both supported. |
| Jailer and the default seccomp filter | Supported. The filter allows every system call the device makes. |
| x86_64 and aarch64 | Both supported. |

### F11. Nothing leaks

When the device is removed after a failed configuration, or when Firecracker
exits, we close the socket and every eventfd the device opened, and no thread
is left behind. The backend sees its socket close.

## Assumptions

The properties hold only while these do. **Enforced** ones are checked by
Firecracker; the others are the backend's or the host's responsibility.

- **A1. Backend semantics**: the backend implements the vhost-user protocol
  and virtio-fs as specified, and serves only the guest it was started for.
  It can read and write all of guest memory; the guest trusts it with that.
  F1 to F5 describe what Firecracker does, not what a faulty backend does
  with it. Firecracker can't enforce this: once `SET_MEM_TABLE` hands over
  the memory's file descriptors, the backend serves the queues and writes
  guest memory directly, so no request or reply passes through Firecracker
  for it to check. Choosing and confining the backend is the operator's job.
- **A2. Backend replies are checked** (enforced): every value the device takes
  from the backend (features, protocol features, config) is validated before
  it is used (F6, F9).
- **A3. Guest driver**: the guest's virtio-fs driver follows the virtio spec.
  Only liveness relies on this; F4, F5, F9 and F11 hold for any guest.
  Firecracker can't enforce this: the guest runs its own kernel, and a
  driver that breaks the spec only breaks its own use of the device.
- **A4. KVM eventfds**: KVM delivers queue kicks through `ioeventfd` and
  interrupts through `irqfd` as documented, so request traffic does not pass
  through Firecracker. Firecracker can't enforce this: it registers the
  eventfds, and from then on the host kernel delivers each kick and
  interrupt without Firecracker, as for every vhost-user device. It trusts
  the host kernel here as it does for KVM itself.
- **A5. System calls** (enforced by the tests): the seccomp filter allows the
  calls the device makes. Configuration, with its socket options and its
  watchdog thread, runs before Firecracker installs the VMM thread's filter,
  because `PUT /fs` is refused after boot.
- **A6. Socket buffer** (enforced): the socket's send buffer holds every
  activation message unread, so writing them doesn't block on a backend that
  has stopped reading. On a Unix stream socket, unread bytes count against the
  sender's send buffer, so the backend can't change this. Configuration makes
  the buffer at least `ACTIVATION_SEND_BUFFER` (128 KiB), raising it if the
  host's default is lower, and refuses the backend if the host won't allow
  that (F6). The device sends the backend one activation at most, so an
  activation that failed after sending can't queue a second behind the
  first. The largest activation, 9 queues and a hotplug region, is 56
  messages, which Linux 7.3 accounts as about 44 KiB (777 bytes a message,
  measured on the test host). What stays trusted is that the kernel's
  accounting stays within the 3 times margin; the A6 check under F7 confirms
  it on the kernel the tests run on.

## Checks

Planned before the implementation, and named here now that they exist.
Unit tests are in `src/vmm/src/devices/virtio/fs/` unless another file is
named, Kani harnesses are in `fs/core.rs`, and the fake backend, which records
every message and can fail at any exchange, is `src/vmm/tests/fs_backend/`.
Every wait in these tests has its own bound, so a regression fails a test
rather than hanging the suite: the fake backend gives up when the device has
not connected, sent a message, or closed within `WAIT_LIMIT` (10 s), and
`FakeBackend::wait_closed` then fails the test; the event loop helpers stop
after a few iterations.
The integration tests are in
`tests/integration_tests/functional/test_fs_vhost_user.py`.

The integration tests ran with `tools/devtool test` in the CI container on an
aarch64 metal host: 12 tests (6 per transport, MMIO and PCI), all passing, in
three consecutive runs. The container has no `virtiofsd`, so `FC_TEST_VIRTIOFSD`
named Fedora's `virtiofsd` 1.14 with its libraries, under `build/`. The CI's
guest kernels are built without `CONFIG_VIRTIO_FS`, so the runs used a 6.1.195
kernel built from `microvm-kernel-ci-aarch64-6.1.config` with it enabled;
`ci.config` now enables it for every CI kernel, and the tests skip, naming the
reason, on a kernel without it. `test_drive_vhost_user.py` passed alongside on
the CI's own kernels. The same steps also ran by hand before that, with a musl
release build under the jailer and the default seccomp filter, on MMIO and PCI;
those runs are marked **host** below.

The CI's own aarch64 kernels were then rebuilt with the new `ci.config`:
`tools/devtool build_ci_artifacts kernels` ran `resources/rebuild.sh` in the
dev container, which built 5.10.271, 6.1.188 and 6.18.65 from Amazon Linux
tags, the same versions as the CI's current artifacts. Each kernel's config differs
from the CI artifact's only by `CONFIG_VIRTIO_FS=y` and the two options it
selects, `CONFIG_FUSE_DAX` and `CONFIG_INTERVAL_TREE`.
`tools/devtool stage_ci_artifacts kernels` staged them with the CI's rootfs.
On each kernel, MMIO and PCI, `tools/devtool test` then ran the fs tests,
`test_drive_vhost_user.py`, and the other functional vhost-user tests
(`test_hotplug_vhost_user`, `test_hotplug_vhost_user_rejected`, and
`test_drive_patch`, which the suite pins to 6.1):

| Kernel | fs tests (MMIO and PCI) | Other vhost-user tests |
|---|---|---|
| 5.10.271 | 12 passed, 4 skipped: `test_fs_backend_lost_recovery` (no request timeout) and `test_fs_with_virtio_mem` (no virtio-mem driver) | 15 passed |
| 6.1.188 | 14 passed, 2 skipped: `test_fs_backend_lost_recovery` (no request timeout) | 21 passed |
| 6.18.65 | 16 passed | 15 passed |

That is 93 passed and 6 skipped, the same in each of three consecutive runs.
The first run found one bug (below).

**Gaps**: x86_64 has not run. The performance tests that use vhost-user
(`test_block.py`, `test_vhost_user_metrics.py`) did not run.

### F1

- Kani: `verify_read_config`. For every offset and length, a config read
  returns the stored config and zeros past it.
- Unit: `test_read_config`, and `test_configuration` (the device returns the
  backend's config and ignores writes).
- Integration: `test_fs_mount_and_round_trip`. Host: the guest mounts by tag,
  each side reads the other's file, and 8 MiB round-trips five times.

### F2

- Kani: `verify_features`. The offered set is the intersection, never has
  `VIRTIO_FS_F_NOTIFICATION`, and `SET_FEATURES` carries the guest's
  acknowledgement plus the protocol features bit.
- Unit: `test_features`, `test_configuration` (offered features), and
  `test_activation` (the `SET_FEATURES` message).

### F3

- Kani: `verify_ready_queues`. For any ready mask over up to 9 queues, the
  queues sent are exactly the ready ones, in order.
- Unit: `test_ready_queues`; `test_activation` (`SET_VRING_*` for ready
  queues 0 and 2 only, matching the guest's configuration); and
  `test_activation_without_ready_queue`.

### F4

- Unit: `test_no_shared_memory_region` (`transport/mmio.rs`). Every shared
  memory register reads `0xffffffff` for any `SHMSel`. This replaces the
  planned Kani harness: the registers are transport code, and a unit test
  covers all four of them for every class of `SHMSel`.
- Integration: `test_fs_no_dax`. Host: a `dax=always` mount fails, MMIO and
  PCI.

### F5

- Unit: `test_activation`. `SET_MEM_TABLE` lists exactly the guest's regions
  and their fds, with and without a hotplug region.

### F6

- Kani: `verify_validate_features`, `verify_validate_config`,
  `verify_validate_backend_size`. Validation accepts exactly the backends F6
  allows.
- Unit: `test_accepts_a_valid_backend`, `test_accepts_a_full_length_tag`,
  `test_refusals` (core); `test_backend_refusals`, `test_connect_refused`
  (device); `test_insert_refusals` (`vmm_config/fs.rs`);
  `test_parse_put_fs_request` (API); `test_runtime_disallowed` (no hotplug).
  Each refused backend sees its socket close, so nothing was attached.
- Integration: `test_fs_refusals`. Host: an id that does not match the path,
  a duplicate id, a missing socket, and a `PUT` after boot are refused.

### F7

- Unit: `test_failure_at_every_configuration_exchange`. The fake backend
  stalls, closes, sends a malformed reply, or sends a short one at each
  configuration exchange; each is refused within the bound.
  `test_connect_within_the_bound`: a backend whose listen queue is full, and
  which never accepts, is refused with `Timeout` once the bound passes.
  `test_connect_to_a_full_queue_is_bounded` (`utils/net/unix.rs`) checks the
  same of the connect helper, which bounds `connect` with the socket's send
  timeout; replacing it with `UnixStream::connect` fails the device test.
  `test_activation_does_not_wait_for_replies` stalls the backend at each
  activation exchange, and activation still completes.
- Unit (A6): `test_activation_fits_the_send_buffer`. The send buffer is
  exactly the smallest the device accepts, the backend reads nothing after
  configuration, and the guest makes all 9 queues ready with a hotplug region.
  Activation completes at once. With a 32 KiB buffer it blocked until the fake
  backend gave up. `test_ensure_send_buffer`: configuration raises a buffer
  below the minimum, leaves a larger one alone, and refuses one a host
  wouldn't let it raise, naming its size. `test_no_second_activation`:
  a second activation is refused, and the backend gets one set of messages.
- **Gaps**: activation is not bounded by time (see F7); it relies on A6,
  which is now enforced. That the margin covers the kernel's accounting is
  checked only on the kernel the unit tests run on.

### F8

- Unit: `test_backend_lost_at_every_activation_exchange`,
  `test_backend_lost_is_reported_once`, and `test_status_reports_needs_reset`
  (MMIO and PCI).
- Integration: `test_fs_backend_lost`. Host: after `virtiofsd` is killed, the
  metric reads 1, the error is logged, the guest reads status `0x4f`, and
  Firecracker still serves the API.
- Integration: `test_fs_backend_lost_recovery`, MMIO and PCI. The guest sets
  a 15 s FUSE request timeout and remounts. `virtiofsd` is stopped with
  `SIGSTOP`, a guest read starts, and `virtiofsd` is then killed, so the
  read's request is outstanding when the backend is lost. The read is still
  waiting when the guest sees `DEVICE_NEEDS_RESET`, then fails with
  `ECONNABORTED` ("Software caused connection abort"), about 15 s after it
  started (the test takes 15 to 17 s), and a later `stat` fails at once with
  `ENOTCONN`. The guest and Firecracker keep running. It passes on 6.18.65
  and skips on 5.10 and 6.1, which have no request timeout.
- Guest probe on all three CI kernels, with a request outstanding as above:
  fusectl is mounted, but `/sys/fs/fuse/connections` has no entry for the
  virtio-fs mount. The task waits in `request_wait_answer` (a `GETATTR`), and
  a later `stat` waits too. `umount -f` fails with "target is busy". After
  `SIGKILL` both tasks are in state `D`. On 5.10 and 6.1, `umount -l`
  detaches the mount at once and `ls` of the path then returns. On 6.18,
  after the timeout aborted the connection, `umount -f` detached the mount
  and then blocked in `virtio_fs_drain_queue`. The kernel sources agree:
  virtio-fs sets `no_control` and `no_force_umount` on 5.10, 6.1 and 6.18.
- **Gaps**:
  - Recovery needs the guest to act (A3), and is only possible on Linux 6.14
    and later with the timeout set before mounting. On older kernels, tasks
    waiting on a lost backend never finish.
  - Firecracker cannot complete outstanding requests until the backend
    supports `VHOST_USER_PROTOCOL_F_INFLIGHT_SHMFD`.
  - A device whose backend was lost cannot be used again: Firecracker does
    not reconnect a backend, and the guest cannot unmount the share.

### F9

- Fuzz: `src/vmm/fuzz/fuzz_targets/fs.rs`, over fake backend replies and
  register sequences on MMIO and on PCI. The backend can close, send a
  malformed or a short reply, stall, or stop reading, at any exchange, and
  send a config of any length. The device's bound is 10 ms through
  `VhostUserFs::new_for_fuzzing`, which exists only with the `fuzzing`
  feature, so a stall costs 10 ms instead of 5 s; production code and its
  public API are unchanged. PCI inputs use one KVM VM with shared guest
  memory, and a driver initialisation that assigns MSI-X vectors, so they
  reach activation. It ran 798,282 inputs in 15 minutes with no failure, from
  a seed corpus of 4,218 inputs; the MMIO-only target had run 966,706 in 10
  minutes before.
- Unit: the failure-at-every-step tests under F7 and F8.
- Compile-time: the device module has `#![forbid(unsafe_code)]`.
- Host: no seccomp violation is logged under the default filter.
- **Gaps**: the fuzz target's PCI VM has no interrupt controller, as in the
  PCI transport's unit tests, so its MSI-X route updates fail and are logged
  instead of reaching KVM.

### F10

- Unit: `test_reset_unsupported`. `test_validate_supported_devices`
  (`nitro_enclave/enclave_builder.rs`): resources with an fs device are
  refused for an enclave as `UnsupportedDevice("vhost-user-fs")`.
  `test_snapshot_format_has_no_fs_device`: destructures the saved virtio
  devices of a transport (`DeviceStates`) field by field, so a field added
  for fs devices fails to compile until its restore path and check exist.
- Integration: `test_fs_with_balloon`, `test_fs_with_virtio_mem` (which
  skips on 5.10: its CI kernel has no virtio-mem driver) and
  `test_fs_refusals`. Host:
  file operations after a balloon inflate, a deflate, and a virtio-mem plug.
  Snapshot create is refused naming the device, `reset-mark` is refused, and
  the guest keeps running. All of this ran under the jailer with MMIO and PCI.
- **Gaps**:
  - Snapshot restore has no run-time test, because no input reaches it; the
    format is pinned at compile time instead.
  - The checks ran on aarch64 only, not on x86_64.

### F11

- Unit: `test_no_leak` (`src/vmm/tests/fs_fd_leak.rs`). The process's file
  descriptors and threads are the same before and after each refusal and
  after drop, including the refusal of a backend whose listen queue is full.
  The thread count may take a moment to settle, because a joined thread stays
  listed until the kernel reaps it; the test waits up to a second for it.
  Every refusal test and `test_configuration` also check that the
  backend sees its socket close.
- Integration: `test_fs_backend_sees_exit`. Host: `virtiofsd` logs "Client
  disconnected" and exits when Firecracker is killed.

### Assumptions

- A2 and A5 are enforced by F6, F9 and the host run under the jailer. A6 is
  enforced by configuration (F6) and the A6 checks under F7.
- **Gaps**: A1, A3 and A4 are trusted, and stay so. Each is something
  Firecracker isn't on the path to check: the backend's handling of guest
  memory and requests (A1), the guest's own driver (A3), and the host
  kernel's eventfd delivery (A4).

## Mutation checks

`cargo mutants` changed the decisions in `fs/core.rs`, `fs/device.rs` and
`fs/event_handler.rs` one at a time, and ran the fs unit tests
(`devices::virtio::fs::`) against each change. The Kani harnesses do not run
under it, so the mutants of their `verification` module, and of
`new_for_fuzzing`, which is compiled only for the fuzzer, are left out.

The first run, of 104 mutants, caught 51; 16 did not compile; 17 hung a test
until the 300 s limit, because the test waits had no bound of their own; and
20 were missed. Nine of those were real gaps, which tests now pin: refusing 8
request queues, 8 queues instead of 9, a wrong device id, a constant
`acked_features`, no queue config, no queue event, and `needs_reset` always
true.

With every test wait bounded (see Checks), the latest run, of 113 mutants
(the code now also bounds the connect and enforces A6):

- 86 were caught. None hung: the slowest failed its tests in 11 s, against
  about 2 s for the unmutated tests.
- 16 did not compile.
- 11 were missed. None can change behaviour:
  - `1 << 0` as `1 >> 0`, and `|` as `^` on disjoint feature bits.
  - `|` as `^` when adding the protocol features bit: the acknowledged
    features are a subset of the offered ones, which never include it.
  - The `Debug` output.
  - `config_as_bytes`, three ways: the device overrides `read_config`, and
    only Nitro enclave devices read the bytes directly; enclaves refuse fs
    devices (F10).
  - `deactivate` and `reset_queues`: they run only after `_reset` succeeds,
    and it never does.
  - `commit_dirty`: the backend, not Firecracker, writes the used rings.
  - The `is_activated` guard on the activate event: the event is written
    inside `activate`, under the device lock, so it is never seen before
    activation.

A run between the two missed two more, `<` as `<=` and as `==` in the send
buffer check, because no test host caps `net.core.wmem_max` low enough to
reach it. `check_send_buffer` now holds the decision, and
`test_ensure_send_buffer` checks its boundary; the latest run catches both.

## Bugs these checks found

- **A backend that stopped reading could block the activating vCPU** on a
  host whose default socket send buffer is small
  (`test_activation_fits_the_send_buffer`). A 32 KiB buffer didn't hold an
  activation, and the vCPU blocked for as long as the backend kept the socket
  open. Configuration now makes the buffer at least 128 KiB (A6).
- **A guest could make the device send activation messages more than once**
  (found while writing the A6 check). After a failed activation, the PCI
  transport lets the guest negotiate again, so only the backend reading them
  bounded how many messages could queue. The device now refuses a second
  activation.
- **A Nitro enclave silently left out the fs device** (closing the F10 gap
  for enclaves). This spec said the generic device attach refuses non-KVM
  VMs, but an enclave is built by its own builder, which never calls it and
  attached only block devices. A configured fs device was accepted and then
  never reached the guest. The enclave builder now refuses it, and
  `test_validate_supported_devices` pins that.
- **Short or stalled configuration replies hung `PUT /fs` forever**
  (`test_failure_at_every_configuration_exchange`). The vhost crate retries a
  read that would block with no limit, so a socket timeout does not end the
  exchange. Configuration is now bounded as a whole by a watchdog that shuts
  the socket down (F7).
- **The shared memory registers read as a region of length 0 at address 0**,
  not as "no region". Building the prototype found this; MMIO now returns
  `0xffffffff`, and `test_no_shared_memory_region` pins it (F4).
- **Nine device decisions had no check** (mutation run, above). They are now
  pinned.
- **The CI's guest kernels cannot mount virtio-fs** (the first container run
  of the integration tests): `CONFIG_VIRTIO_FS` was not set. `ci.config` now
  sets it.
- **`test_no_leak` failed under load** (8 of 15 runs, alongside a fuzzer
  and a mutation run). It counted threads right after joining one, and a
  joined thread stays listed in `/proc` until the kernel reaps it. It now
  waits for the count to settle; 15 of 15 runs then passed under the same
  load.
- **The planned guest recovery does not exist** (the guest probe under F8).
  The plan was to abort the connection through fusectl, but Linux does not
  register virtio-fs connections there. The FUSE request timeout is the only
  way we found for the guest to end requests a lost backend held, and it
  needs Linux 6.14 or later (F8).
- **The memory devices test failed on 5.10** (the first run on the CI's
  kernels): the aarch64 5.10 CI kernel has no virtio-mem driver, so plugging
  memory failed with "Device is not active". The virtio-mem check is now its
  own test and skips, naming the reason, on such a guest.
- **Three integration test bugs** the container runs found: the share was
  mounted on the read-only root file system; the status helper failed when the
  last virtio device was not the fs device; and the reset refusal could name
  the balloon instead of the fs device, so `test_fs_refusals` now uses a VM
  where the fs device is the only one in-place reset refuses.
