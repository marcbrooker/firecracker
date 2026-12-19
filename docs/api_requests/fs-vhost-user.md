# Vhost-user fs device

> [!WARNING]
>
> Support is currently in **developer preview**. See
> [this section](../RELEASE_POLICY.md#developer-preview-features) for more info.

Firecracker can give a guest a shared host directory through a virtio-fs device
whose queues a separate
[vhost-user](https://qemu-project.gitlab.io/qemu/interop/vhost-user.html)
backend serves, such as
[virtiofsd](https://gitlab.com/virtio-fs/virtiofsd). Firecracker is the
vhost-user frontend: it owns the device's registers, negotiates features with
the guest and the backend, and hands the backend the guest memory and the
queues. The backend reads and answers the guest's FUSE requests itself; they do
not pass through Firecracker.

What the device promises, and what checks each promise, is in the
[vhost-user-fs specification](../vhost-user-fs-spec.md).

## Adding a device

Start the backend first, with a mount tag. For virtiofsd:

```bash
virtiofsd --socket-path=/tmp/fs.sock --shared-dir=/srv/share --tag=share
```

Then, before `InstanceStart`, add the device:

```bash
curl --unix-socket "${API_SOCKET}" -i \
    -X PUT "http://localhost/fs/share" \
    -H "Content-Type: application/json" \
    -d '{
        "fs_id": "share",
        "socket": "/tmp/fs.sock"
    }'
```

or, in a configuration file:

```json
"fs-devices": [
  { "fs_id": "share", "socket": "/tmp/fs.sock" }
]
```

The guest mounts the share by the tag the backend gives, not by `fs_id`:

```bash
mount -t virtiofs share /mnt
```

The guest kernel needs `CONFIG_VIRTIO_FS`.

## What Firecracker checks

When the device is added, Firecracker connects to the socket and asks the
backend for its features and its configuration. The request fails, with the
reason, and no device is added, if:

- the socket cannot be connected, or `fs_id` is empty or already used;
- the backend does not offer `VIRTIO_F_VERSION_1`, or does not support the
  vhost-user `CONFIG` and `MQ` protocol features (virtiofsd supports `CONFIG`
  only when started with `--tag`);
- the backend's configuration has an empty or badly padded tag, or asks for no
  request queue or more than 8;
- the backend does not answer within 5 seconds.

Devices can only be added before boot.

The guest is offered only `VIRTIO_F_VERSION_1`. There is no notification queue
and no DAX window: every file operation goes through the backend's queues.

## When the backend goes away

If the backend closes its socket or exits after the guest started using the
device, Firecracker logs an error, increments the device's `backend_lost`
metric, and sets `DEVICE_NEEDS_RESET` with a configuration change interrupt.
The microVM and its other devices keep running. File operations on the mount
that were in flight, and any made afterwards, do not complete. Restarting the
backend does not bring the device back.

## Metrics

Each device reports under `fs_<fs_id>`:

| Metric | Meaning |
|---|---|
| `activate_fails` | Activations that failed |
| `backend_lost` | Times the backend hung up after activation |
| `init_time_us` | Time to connect to and check the backend |
| `activate_time_us` | Time to activate the device |

## Interactions with other features

| Feature | With a vhost-user-fs device |
|---|---|
| Snapshots | Not supported: creating one is refused, naming the device. A snapshot cannot hold the backend's state |
| In-place reset | Not supported: `reset-mark` and `reset` are refused |
| Guest device reset | Not supported, as for vhost-user block devices |
| Memory hotplug | Supported. As for every vhost-user device, Firecracker cannot stop the backend from reading memory that was unplugged |
| Balloon | Supported |
| MMIO and PCI transports | Supported |

Like any vhost-user device, a vhost-user-fs device makes Firecracker back guest
memory with a shared `memfd`, so that the backend can map it. See
[vhost-user block](block-vhost-user.md#disadvantages) for the cost of that, and
for the [jailer resource limit](block-vhost-user.md#resource-limit-in-jailer)
it needs.
