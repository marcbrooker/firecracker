// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The vhost-user-fs device.

#![forbid(unsafe_code)]

use std::io::ErrorKind;
use std::net::Shutdown;
use std::ops::Deref;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use utils::time::elapsed_us;
use vhost::vhost_user::message::{VhostUserConfigFlags, VhostUserProtocolFeatures};
use vmm_sys_util::eventfd::EventFd;

use super::core::{
    self, AcceptedBackend, FS_CONFIG_LEN, FS_CONFIG_SIZE, MAX_QUEUES, REQUIRED_PROTOCOL_FEATURES,
};
use super::metrics::{FsDeviceMetrics, METRICS};
use super::{ACTIVATION_SEND_BUFFER, BACKEND_TIMEOUT, QUEUE_SIZE, VhostUserFsError};
use crate::devices::virtio::ActivateError;
use crate::devices::virtio::device::{ActiveState, DeviceState, VirtioDevice, VirtioDeviceType};
use crate::devices::virtio::queue::{Queue, QueueConfig};
use crate::devices::virtio::transport::{VirtioInterrupt, VirtioInterruptType};
use crate::devices::virtio::vhost_user::{VhostUserError, VhostUserHandle, VhostUserHandleBackend};
use crate::impl_device_type;
use crate::logger::{IncMetric, StoreMetric, error, log_dev_preview_warning};
use crate::utils::net::unix::{connect_with_timeout, send_buffer_size, set_send_buffer_size};
use crate::vmm_config::fs::FsDeviceConfig;
use crate::vstate::memory::GuestMemoryMmap;

/// A virtio-fs device whose queues an external vhost-user backend serves.
pub struct VhostUserFs {
    avail_features: u64,
    acked_features: u64,
    config: [u8; FS_CONFIG_SIZE],
    pub(crate) activate_evt: EventFd,

    queues: Vec<Queue>,
    queue_evts: Vec<EventFd>,
    device_state: DeviceState,

    id: String,
    vu_handle: VhostUserHandle,
    /// A second handle on the backend socket, watched for hang-up after activation (F8).
    pub(crate) backend_watch: UnixStream,
    backend_lost: bool,
    /// Whether activation messages were sent: the backend gets them at most once (A6).
    activation_sent: bool,
    pub(crate) metrics: Arc<FsDeviceMetrics>,
}

impl std::fmt::Debug for VhostUserFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VhostUserFs")
            .field("id", &self.id)
            .field("socket", &self.vu_handle.socket_path)
            .field("avail_features", &self.avail_features)
            .field("acked_features", &self.acked_features)
            .field("device_state", &self.device_state)
            .field("backend_lost", &self.backend_lost)
            .finish()
    }
}

/// Runs `f`, shutting `watch` down if `f` has not returned within `timeout`.
///
/// The vhost crate retries `EAGAIN` forever, so socket timeouts cannot bound an exchange; a
/// shut-down socket makes the blocked call return an error instead. Returns `f`'s result and
/// whether the deadline passed.
fn bounded<R>(
    watch: &UnixStream,
    timeout: Duration,
    f: impl FnOnce() -> R,
) -> Result<(R, bool), std::io::Error> {
    let (done_tx, done_rx) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let watchdog = std::thread::Builder::new()
            .name("fc_fs_watchdog".to_string())
            .spawn_scoped(scope, move || match done_rx.recv_timeout(timeout) {
                Err(RecvTimeoutError::Timeout) => {
                    let _ = watch.shutdown(Shutdown::Both);
                    true
                }
                _ => false,
            })?;
        let result = f();
        drop(done_tx);
        // The watchdog cannot panic; count a panic as a timeout so the backend is refused.
        let timed_out = watchdog.join().unwrap_or(true);
        Ok((result, timed_out))
    })
}

/// Makes the socket's send buffer hold the messages of an activation (A6), and returns its size.
fn ensure_send_buffer(stream: &UnixStream) -> Result<usize, VhostUserFsError> {
    let size = send_buffer_size(stream).map_err(VhostUserFsError::Socket)?;
    if size >= ACTIVATION_SEND_BUFFER {
        return Ok(size);
    }
    check_send_buffer(
        set_send_buffer_size(stream, ACTIVATION_SEND_BUFFER).map_err(VhostUserFsError::Socket)?,
    )
}

/// Refuses a send buffer of `size` bytes if it cannot hold an activation (A6, F6).
fn check_send_buffer(size: usize) -> Result<usize, VhostUserFsError> {
    if size < ACTIVATION_SEND_BUFFER {
        return Err(VhostUserFsError::SendBuffer(size));
    }
    Ok(size)
}

/// Performs the configuration exchanges and validates every reply (F6, A2).
fn configure(
    stream: UnixStream,
    socket_path: &str,
) -> Result<(VhostUserHandle, u64, AcceptedBackend), VhostUserFsError> {
    let mut handle = VhostUserHandle::from_stream(stream, socket_path, MAX_QUEUES as u64)
        .map_err(VhostUserFsError::VhostUser)?;
    let features = VhostUserHandleBackend::get_features(&handle.vu)
        .map_err(|err| VhostUserFsError::VhostUser(VhostUserError::VhostUserGetFeatures(err)))?;
    // Check the features before asking for protocol features, which need the protocol bit.
    core::validate_features(features).map_err(VhostUserFsError::Refused)?;
    let protocol_features = VhostUserHandleBackend::get_protocol_features(&mut handle.vu)
        .map_err(|err| {
            VhostUserFsError::VhostUser(VhostUserError::VhostUserGetProtocolFeatures(err))
        })?
        .bits();
    core::validate_protocol_features(protocol_features).map_err(VhostUserFsError::Refused)?;
    VhostUserHandleBackend::set_protocol_features(
        &mut handle.vu,
        VhostUserProtocolFeatures::from_bits_truncate(REQUIRED_PROTOCOL_FEATURES),
    )
    .map_err(|err| {
        VhostUserFsError::VhostUser(VhostUserError::VhostUserSetProtocolFeatures(err))
    })?;
    let (_, config) = VhostUserHandleBackend::get_config(
        &mut handle.vu,
        0,
        FS_CONFIG_LEN,
        VhostUserConfigFlags::empty(),
        &[0u8; FS_CONFIG_SIZE],
    )
    .map_err(VhostUserFsError::GetConfig)?;
    let accepted = core::validate_backend(features, protocol_features, &config)
        .map_err(VhostUserFsError::Refused)?;
    Ok((handle, features, accepted))
}

impl VhostUserFs {
    /// Connects to the backend and checks it, all within `BACKEND_TIMEOUT` (F6, F7).
    pub fn new(config: FsDeviceConfig) -> Result<Self, VhostUserFsError> {
        Self::with_timeout(config, BACKEND_TIMEOUT)
    }

    /// `new` with a short bound, for the fuzz target only, so that an input that stalls the
    /// backend costs milliseconds instead of `BACKEND_TIMEOUT`.
    #[cfg(feature = "fuzzing")]
    pub fn new_for_fuzzing(
        config: FsDeviceConfig,
        timeout: Duration,
    ) -> Result<Self, VhostUserFsError> {
        Self::with_timeout(config, timeout)
    }

    /// `new`, with a chosen bound for the connect and the configuration exchanges.
    pub(crate) fn with_timeout(
        config: FsDeviceConfig,
        timeout: Duration,
    ) -> Result<Self, VhostUserFsError> {
        log_dev_preview_warning("vhost-user-fs device", None);
        let start_time = Instant::now();

        // One bound for the connect and the configuration exchanges together (F7).
        let stream = connect_with_timeout(&config.socket, timeout).map_err(|err| {
            if err.kind() == ErrorKind::WouldBlock {
                VhostUserFsError::Timeout(timeout)
            } else {
                VhostUserFsError::VhostUser(VhostUserError::Connect(err))
            }
        })?;
        ensure_send_buffer(&stream)?;
        let backend_watch = stream.try_clone().map_err(VhostUserFsError::Socket)?;
        let left = timeout.saturating_sub(start_time.elapsed());
        let (result, timed_out) =
            bounded(&backend_watch, left, || configure(stream, &config.socket))
                .map_err(VhostUserFsError::Watchdog)?;
        if timed_out {
            return Err(VhostUserFsError::Timeout(timeout));
        }
        let (vu_handle, backend_features, accepted) = result?;

        let num_queues = accepted.num_queues();
        let queues = (0..num_queues).map(|_| Queue::new(QUEUE_SIZE)).collect();
        let queue_evts = (0..num_queues)
            .map(|_| EventFd::new(libc::EFD_NONBLOCK))
            .collect::<Result<Vec<_>, _>>()
            .map_err(VhostUserFsError::EventFd)?;
        let activate_evt = EventFd::new(libc::EFD_NONBLOCK).map_err(VhostUserFsError::EventFd)?;

        let metrics = Arc::clone(
            METRICS
                .write()
                .unwrap()
                .entry(config.fs_id.clone())
                .or_insert_with(|| Arc::new(FsDeviceMetrics::default())),
        );
        metrics.init_time_us.store(elapsed_us(start_time));

        Ok(Self {
            avail_features: core::offered_features(backend_features),
            acked_features: 0,
            config: accepted.config,
            activate_evt,
            queues,
            queue_evts,
            device_state: DeviceState::Inactive,
            id: config.fs_id,
            vu_handle,
            backend_watch,
            backend_lost: false,
            activation_sent: false,
            metrics,
        })
    }

    /// The configuration this device was created from.
    pub fn config(&self) -> FsDeviceConfig {
        FsDeviceConfig {
            fs_id: self.id.clone(),
            socket: self.vu_handle.socket_path.clone(),
        }
    }

    /// Records that the backend hung up, and tells the guest (F8).
    pub(crate) fn backend_lost(&mut self) {
        if self.backend_lost {
            return;
        }
        self.backend_lost = true;
        self.metrics.backend_lost.inc();
        error!(
            "vhost-user-fs {}: the backend at {} hung up; the device needs a reset",
            self.id, self.vu_handle.socket_path
        );
        if let Some(state) = self.device_state.active_state()
            && let Err(err) = state.interrupt.trigger(VirtioInterruptType::Config)
        {
            error!("vhost-user-fs {}: config interrupt failed: {err}", self.id);
        }
    }

    fn activate_backend(
        &mut self,
        mem: &GuestMemoryMmap,
        interrupt: &Arc<dyn VirtioInterrupt>,
    ) -> Result<(), ActivateError> {
        let mut ready = [false; MAX_QUEUES];
        for (flag, queue) in ready.iter_mut().zip(&self.queues) {
            *flag = queue.config.ready;
        }
        let ready =
            core::ready_queues(&ready[..self.queues.len()]).ok_or(ActivateError::NoReadyQueue)?;
        for &index in ready.as_slice() {
            self.queues[index]
                .initialize(mem)
                .map_err(ActivateError::QueueMemoryError)?;
        }
        // An activation that failed after sending may leave its messages unread; never queue a
        // second one behind them (A6).
        if self.activation_sent {
            return Err(ActivateError::Reactivation);
        }
        self.activation_sent = true;
        let queues: Vec<(usize, &Queue, &EventFd)> = ready
            .as_slice()
            .iter()
            .map(|&index| (index, &self.queues[index], &self.queue_evts[index]))
            .collect();
        self.vu_handle
            .set_features(core::backend_features(
                self.avail_features,
                self.acked_features,
            ))
            .and_then(|()| {
                self.vu_handle
                    .setup_backend(mem, &queues, interrupt.clone())
            })
            .map_err(ActivateError::VhostUser)
    }
}

impl VirtioDevice for VhostUserFs {
    impl_device_type!(VirtioDeviceType::Fs);

    fn id(&self) -> &str {
        &self.id
    }

    fn avail_features(&self) -> u64 {
        self.avail_features
    }

    fn acked_features(&self) -> u64 {
        self.acked_features
    }

    fn set_acked_features(&mut self, acked_features: u64) {
        self.acked_features = acked_features;
    }

    fn num_queues(&self) -> usize {
        self.queues.len()
    }

    fn queue_config(&self, index: usize) -> Option<&QueueConfig> {
        self.queues.get(index).map(|queue| &queue.config)
    }

    fn queue_config_mut(&mut self, index: usize) -> Option<&mut QueueConfig> {
        self.queues.get_mut(index).map(|queue| &mut queue.config)
    }

    fn queue_event(&self, index: usize) -> Option<&EventFd> {
        self.queue_evts.get(index)
    }

    fn interrupt_trigger(&self) -> &dyn VirtioInterrupt {
        self.device_state
            .active_state()
            .expect("Device is not initialized")
            .interrupt
            .deref()
    }

    fn config_as_bytes(&self) -> &[u8] {
        &self.config
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        core::read_config(&self.config, offset, data);
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {
        // The virtio-fs config is read-only (F1).
    }

    fn activate(
        &mut self,
        mem: GuestMemoryMmap,
        interrupt: Arc<dyn VirtioInterrupt>,
    ) -> Result<(), ActivateError> {
        let start_time = Instant::now();
        if let Err(err) = self.activate_backend(&mem, &interrupt) {
            self.metrics.activate_fails.inc();
            return Err(err);
        }
        // The event handler starts watching the backend once it sees this (F8).
        if self.activate_evt.write(1).is_err() {
            self.metrics.activate_fails.inc();
            return Err(ActivateError::EventFd);
        }
        self.device_state = DeviceState::Activated(ActiveState { mem, interrupt });
        self.metrics.activate_time_us.store(elapsed_us(start_time));
        Ok(())
    }

    fn is_activated(&self) -> bool {
        self.device_state.is_activated()
    }

    fn needs_reset(&self) -> bool {
        self.backend_lost
    }

    fn deactivate(&mut self) {
        self.device_state = DeviceState::Inactive;
    }

    fn _reset(&mut self) -> bool {
        // As for vhost-user-block: the backend keeps the guest memory it was given and keeps
        // serving the queues, so the device cannot be quiesced (F10).
        false
    }

    fn reset_queues(&mut self) {
        self.queues.iter_mut().for_each(Queue::reset);
    }

    fn commit_dirty(&self) {
        for queue in &self.queues {
            queue.commit_dirty();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use event_manager::SubscriberOps;
    use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};
    use vmm_sys_util::tempfile::TempFile;

    use super::*;
    use crate::EventManager;
    use crate::arch::host_page_size;
    use crate::devices::virtio::fs::core::{
        BackendRefusal, DEVICE_FEATURES, PROTOCOL_FEATURES_BIT,
    };
    use crate::devices::virtio::fs::fake_backend as fake;
    use crate::devices::virtio::fs::fake_backend::{Behaviour, FakeBackend, Fault, FullBackend};
    use crate::devices::virtio::test_utils::{VirtQueue, default_interrupt};
    use crate::devices::virtio::transport::mmio::IrqTrigger;
    use crate::devices::virtio::vhost_user::tests::create_mem;
    use crate::logger::IncMetric;
    use crate::vstate::memory::{FileOffset, GuestAddress, GuestRegionMmapExt};

    /// The configuration exchanges: SET_OWNER, GET_FEATURES, GET_PROTOCOL_FEATURES,
    /// SET_PROTOCOL_FEATURES, GET_CONFIG.
    const CONFIG_EXCHANGES: usize = 5;
    const SHORT: Duration = Duration::from_millis(300);

    /// A config naming `backend`, with an id no other test uses, so metrics stay apart.
    fn fs_config(backend: &FakeBackend) -> FsDeviceConfig {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        FsDeviceConfig {
            fs_id: format!("device_test_{n}"),
            socket: backend.path.clone(),
        }
    }

    pub(crate) fn device(behaviour: Behaviour) -> (VhostUserFs, FakeBackend) {
        let backend = FakeBackend::start(behaviour);
        let device = VhostUserFs::with_timeout(fs_config(&backend), SHORT).unwrap();
        (device, backend)
    }

    /// Shared, file-backed guest memory: two DRAM regions and, if asked, a hotplug region.
    pub(crate) fn shared_mem(hotplug: bool) -> GuestMemoryMmap {
        let slot = 64 * host_page_size();
        let mut ranges = vec![(GuestAddress(0), 0x10000), (GuestAddress(0x10000), 0x10000)];
        if hotplug {
            ranges.push((GuestAddress(0x100000), slot));
        }
        let file = TempFile::new().unwrap().into_file();
        file.set_len(ranges.iter().map(|r| r.1 as u64).sum())
            .unwrap();
        if !hotplug {
            return create_mem(file, &ranges, libc::MAP_SHARED);
        }
        let mut regions = crate::vstate::memory::memory_regions_from_ranges_file_backed(
            &ranges,
            libc::MAP_SHARED,
            FileOffset::new(file, 0),
            false,
            libc::MADV_NORMAL,
        )
        .unwrap();
        let hotplug_region = regions.pop().unwrap();
        GuestMemoryMmap::from_regions(
            regions
                .into_iter()
                .map(|r| GuestRegionMmapExt::dram_from_mmap_region(r, 0))
                .chain([GuestRegionMmapExt::hotpluggable_from_mmap_region(
                    hotplug_region,
                    0,
                    slot,
                )])
                .collect(),
        )
        .unwrap()
    }

    /// Make queue `index` ready on `vq`'s rings, as a guest driver would.
    pub(crate) fn set_ready(device: &mut VhostUserFs, index: usize, vq: &VirtQueue) {
        let config = device.queue_config_mut(index).unwrap();
        config.size = vq.size();
        config.ready = true;
        config.desc_table_address = vq.dtable_start();
        config.avail_ring_address = vq.avail_start();
        config.used_ring_address = vq.used_start();
    }

    fn refused(behaviour: Behaviour) -> (VhostUserFsError, Vec<fake::Message>) {
        let backend = FakeBackend::start(behaviour);
        let err = VhostUserFs::with_timeout(fs_config(&backend), SHORT).unwrap_err();
        // F11: the backend sees its socket close.
        (err, backend.wait_closed())
    }

    // F1, F2, F3, F6: a valid backend is accepted, and the device keeps what it gave.
    #[test]
    fn test_configuration() {
        let behaviour = Behaviour {
            config: fake::config(b"share", 2),
            ..Default::default()
        };
        let (device, backend) = device(behaviour.clone());
        assert_eq!(device.device_type(), VirtioDeviceType::Fs);
        assert_eq!(VirtioDeviceType::Fs as u32, 26);
        // F2: only VERSION_1, never NOTIFICATION or the protocol bit.
        assert_eq!(device.avail_features(), DEVICE_FEATURES);
        // F3: the high-priority queue and the request queues.
        assert_eq!(device.num_queues(), 3);
        for index in 0..3 {
            assert_eq!(device.queue_config(index).unwrap().max_size, QUEUE_SIZE);
            assert!(device.queue_event(index).is_some());
        }
        assert!(device.queue_config(3).is_none() && device.queue_event(3).is_none());
        // The id the API and the refusals name the device by.
        assert_eq!(device.id(), device.config().fs_id);
        // F1: the config, byte for byte; writes are ignored.
        let mut config = [0u8; 40];
        device.read_config(0, &mut config);
        assert_eq!(&config[..], &behaviour.config[..]);
        let mut device = device;
        device.write_config(0, &[1; 8]);
        device.read_config(0, &mut config);
        assert_eq!(&config[..], &behaviour.config[..]);
        let mut past = [0xff; 4];
        device.read_config(40, &mut past);
        assert_eq!(past, [0; 4]);
        assert_eq!(device.config().socket, backend.path);
        assert!(device.config().fs_id.starts_with("device_test_"));

        drop(device);
        let log = backend.wait_closed();
        let requests: Vec<u32> = log.iter().map(|m| m.request).collect();
        assert_eq!(
            requests,
            [
                fake::SET_OWNER,
                fake::GET_FEATURES,
                fake::GET_PROTOCOL_FEATURES,
                fake::SET_PROTOCOL_FEATURES,
                fake::GET_CONFIG
            ]
        );
        // Only CONFIG and MQ: no REPLY_ACK, so activation never waits for a reply (F7).
        assert_eq!(log[3].u64_at(0), fake::PROTOCOL_MQ | fake::PROTOCOL_CONFIG);
        // GET_CONFIG: offset 0, size 40, no flags.
        assert_eq!(
            (log[4].u32_at(0), log[4].u32_at(4), log[4].u32_at(8)),
            (0, 40, 0)
        );
    }

    // F6: one test per backend refusal; nothing is created and the socket is closed.
    #[test]
    fn test_backend_refusals() {
        let good = Behaviour::default();
        let cases = [
            (
                Behaviour {
                    features: good.features & !fake::VERSION_1,
                    ..good.clone()
                },
                BackendRefusal::NoVersion1,
            ),
            (
                Behaviour {
                    features: good.features & !fake::PROTOCOL_FEATURES,
                    ..good.clone()
                },
                BackendRefusal::NoProtocolFeatures,
            ),
            (
                Behaviour {
                    protocol_features: fake::PROTOCOL_CONFIG,
                    ..good.clone()
                },
                BackendRefusal::MissingProtocolFeatures,
            ),
            (
                Behaviour {
                    protocol_features: fake::PROTOCOL_MQ,
                    ..good.clone()
                },
                BackendRefusal::MissingProtocolFeatures,
            ),
            (
                Behaviour {
                    config: fake::config(b"", 1),
                    ..good.clone()
                },
                BackendRefusal::EmptyTag,
            ),
            (
                Behaviour {
                    config: fake::config(b"ab\0cd", 1),
                    ..good.clone()
                },
                BackendRefusal::TagNotPadded,
            ),
            (
                Behaviour {
                    config: fake::config(b"share", 0),
                    ..good.clone()
                },
                BackendRefusal::RequestQueues(0),
            ),
            (
                Behaviour {
                    config: fake::config(b"share", 9),
                    ..good.clone()
                },
                BackendRefusal::RequestQueues(9),
            ),
        ];
        for (behaviour, want) in cases {
            let (err, _) = refused(behaviour);
            assert!(
                matches!(err, VhostUserFsError::Refused(got) if got == want),
                "{want:?}: {err:?}"
            );
        }
        // A config of another size is refused. A longer one fails the vhost crate's reply
        // check; for a shorter one, the vhost crate waits for the rest, until the bound (F7).
        for size in [0usize, 39, 41, 64] {
            let mut config = fake::config(b"share", 1);
            config.resize(size, 0);
            let (err, _) = refused(Behaviour {
                config,
                ..good.clone()
            });
            if size < 40 {
                assert!(
                    matches!(err, VhostUserFsError::Timeout(_)),
                    "{size}: {err:?}"
                );
            } else {
                assert!(
                    matches!(err, VhostUserFsError::GetConfig(_)),
                    "{size}: {err:?}"
                );
            }
        }
    }

    // F6: a socket that cannot be connected is refused.
    #[test]
    fn test_connect_refused() {
        let config = FsDeviceConfig {
            fs_id: "fs0".to_string(),
            socket: "/nonexistent/fs.sock".to_string(),
        };
        let err = VhostUserFs::new(config).unwrap_err();
        assert!(
            matches!(err, VhostUserFsError::VhostUser(VhostUserError::Connect(_))),
            "{err:?}"
        );
    }

    // F6, F7: a backend whose listen queue is full, so that connect waits, is refused once the
    // bound passes. F11 for this case is in `tests/fs_fd_leak.rs`.
    #[test]
    fn test_connect_within_the_bound() {
        let backend = FullBackend::start();
        let config = FsDeviceConfig {
            fs_id: "fs_full".to_string(),
            socket: backend.path.clone(),
        };
        let start = Instant::now();
        let err = VhostUserFs::with_timeout(config, SHORT).unwrap_err();
        let elapsed = start.elapsed();
        assert!(
            matches!(err, VhostUserFsError::Timeout(t) if t == SHORT),
            "{err:?}"
        );
        assert!(
            elapsed >= SHORT && elapsed < SHORT + Duration::from_secs(1),
            "{elapsed:?}"
        );
    }

    // F7, F9, F11: the backend fails at each configuration exchange in turn, in each way.
    // Configuration is refused, within the bound, and the backend sees its socket close.
    #[test]
    fn test_failure_at_every_configuration_exchange() {
        for at in 0..CONFIG_EXCHANGES {
            for fault in [Fault::Stall, Fault::Close, Fault::Malformed, Fault::Short] {
                let start = Instant::now();
                let (err, log) = refused(Behaviour {
                    fault: Some((at, fault)),
                    ..Default::default()
                });
                let elapsed = start.elapsed();
                assert!(
                    elapsed < SHORT + Duration::from_secs(1),
                    "{at} {fault:?}: {elapsed:?}"
                );
                // A short reply to GET_FEATURES, GET_PROTOCOL_FEATURES or GET_CONFIG leaves
                // the vhost crate waiting for the rest of it. A reply to a message that expects
                // none is read as part of the next message's reply, which then fails its check.
                let expects_reply = [1, 2, 4].contains(&at);
                let waits = match fault {
                    Fault::Stall => true,
                    Fault::Short => expects_reply,
                    Fault::Close | Fault::Malformed => false,
                    Fault::StopReading => unreachable!("not one of the faults tried"),
                };
                assert_eq!(
                    matches!(err, VhostUserFsError::Timeout(_)),
                    waits,
                    "{at} {fault:?}: {err:?}"
                );
                assert!(log.len() > at, "{at} {fault:?}: {log:?}");
            }
        }
    }

    /// An activated device on `behaviour`'s backend, with `ready` queues made ready.
    fn activated(
        behaviour: Behaviour,
        mem: &GuestMemoryMmap,
        ready: &[usize],
    ) -> (
        VhostUserFs,
        FakeBackend,
        Result<(), ActivateError>,
        Arc<IrqTrigger>,
    ) {
        let (mut device, backend) = device(behaviour);
        let vq = VirtQueue::new(GuestAddress(0), mem, 16);
        for &index in ready {
            set_ready(&mut device, index, &vq);
        }
        device.set_acked_features(device.avail_features());
        assert_eq!(device.acked_features(), device.avail_features());
        let interrupt = Arc::new(IrqTrigger::new());
        let result = device.activate(mem.clone(), interrupt.clone());
        (device, backend, result, interrupt)
    }

    // F2, F3, F5: activation sends the guest's features, exactly the guest memory, and
    // exactly the ready queues at their own indices.
    #[test]
    fn test_activation() {
        for hotplug in [false, true] {
            let mem = shared_mem(hotplug);
            let behaviour = Behaviour {
                config: fake::config(b"share", 3),
                ..Default::default()
            };
            let (device, backend, result, _) = activated(behaviour, &mem, &[0, 2]);
            result.unwrap();
            assert!(device.is_activated());
            drop(device);
            let log = backend.wait_closed();
            let log = &log[CONFIG_EXCHANGES..];

            // F2: the guest's acknowledgement, plus the protocol bit.
            assert_eq!(log[0].request, fake::SET_FEATURES);
            assert_eq!(log[0].u64_at(0), DEVICE_FEATURES | PROTOCOL_FEATURES_BIT);

            // F5: one region per guest memory region, each with its fd.
            assert_eq!(log[1].request, fake::SET_MEM_TABLE);
            let regions = mem.iter().count();
            assert_eq!(log[1].u32_at(0) as usize, regions);
            assert_eq!(log[1].fds, regions);
            for (i, region) in mem.iter().enumerate() {
                // nregions, padding, then 32-byte regions: guest address, size, ...
                let at = 8 + 32 * i;
                assert_eq!(log[1].u64_at(at), region.start_addr().0);
                assert_eq!(log[1].u64_at(at + 8), region.len());
            }

            // F3: queues 0 and 2, never queue 1 or 3.
            let vring: Vec<(u32, u32)> =
                log[2..].iter().map(|m| (m.request, m.u32_at(0))).collect();
            let per_queue = |q| {
                [
                    (fake::SET_VRING_ADDR, q),
                    (fake::SET_VRING_BASE, q),
                    (fake::SET_VRING_CALL, q),
                    (fake::SET_VRING_KICK, q),
                    (fake::SET_VRING_ENABLE, q),
                ]
            };
            let mut want = vec![(fake::SET_VRING_NUM, 0), (fake::SET_VRING_NUM, 2)];
            want.extend(per_queue(0));
            want.extend(per_queue(2));
            assert_eq!(vring, want);
            // The kick and call messages carry one eventfd each.
            for m in &log[2..] {
                let fds = usize::from(matches!(
                    m.request,
                    fake::SET_VRING_KICK | fake::SET_VRING_CALL
                ));
                assert_eq!(m.fds, fds, "{m:?}");
            }
            // The size the guest set.
            assert_eq!(log[2].u32_at(4), 16);
        }
    }

    // F3: activation with no ready queue fails, and sends the backend nothing.
    #[test]
    fn test_activation_without_ready_queue() {
        let mem = shared_mem(false);
        let (device, backend, result, _) = activated(Behaviour::default(), &mem, &[]);
        assert!(
            matches!(result, Err(ActivateError::NoReadyQueue)),
            "{result:?}"
        );
        assert!(!device.is_activated());
        assert_eq!(device.metrics.activate_fails.count(), 1);
        drop(device);
        assert_eq!(backend.wait_closed().len(), CONFIG_EXCHANGES);
    }

    // F7: activation waits for no reply, so a backend that stops answering at any
    // activation exchange does not hold the activating vCPU.
    #[test]
    fn test_activation_does_not_wait_for_replies() {
        let mem = shared_mem(false);
        // SET_FEATURES, SET_MEM_TABLE, SET_VRING_NUM, then five per queue.
        for at in CONFIG_EXCHANGES..CONFIG_EXCHANGES + 8 {
            let start = Instant::now();
            let (device, backend, result, _) = activated(
                Behaviour {
                    fault: Some((at, Fault::Stall)),
                    ..Default::default()
                },
                &mem,
                &[0],
            );
            result.unwrap();
            assert!(start.elapsed() < SHORT, "{at}: {:?}", start.elapsed());
            drop(device);
            backend.wait_closed();
        }
    }

    // F7, A6: a backend that stops reading cannot block activation. The send buffer is the
    // smallest the device accepts, the backend reads nothing after configuration, and the guest
    // makes every one of 9 queues ready, with a hotplug region: the most messages an activation
    // sends. All of them fit, unread. (For a Unix stream socket, unread bytes count against the
    // sender's send buffer; the backend's receive buffer plays no part.)
    #[test]
    fn test_activation_fits_the_send_buffer() {
        let mem = shared_mem(true);
        let behaviour = Behaviour {
            config: fake::config(b"share", 8),
            fault: Some((CONFIG_EXCHANGES - 1, Fault::StopReading)),
            ..Default::default()
        };
        let (mut device, backend) = device(behaviour);
        // The buffer a configured device can have at least.
        assert!(send_buffer_size(&device.backend_watch).unwrap() >= ACTIVATION_SEND_BUFFER);
        assert_eq!(
            set_send_buffer_size(&device.backend_watch, ACTIVATION_SEND_BUFFER / 2).unwrap(),
            ACTIVATION_SEND_BUFFER
        );
        let vq = VirtQueue::new(GuestAddress(0), &mem, 16);
        for index in 0..MAX_QUEUES {
            set_ready(&mut device, index, &vq);
        }
        device.set_acked_features(device.avail_features());
        let start = Instant::now();
        device.activate(mem.clone(), default_interrupt()).unwrap();
        assert!(start.elapsed() < SHORT, "{:?}", start.elapsed());
        drop(device);
        assert_eq!(backend.wait_closed().len(), CONFIG_EXCHANGES);
    }

    // A6: configuration raises a send buffer below the minimum, so a host whose default is
    // smaller still gets one that holds an activation.
    #[test]
    fn test_ensure_send_buffer() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let floor = set_send_buffer_size(&stream, 1).unwrap();
        assert!(floor < ACTIVATION_SEND_BUFFER);
        assert!(ensure_send_buffer(&stream).unwrap() >= ACTIVATION_SEND_BUFFER);
        // A buffer already large enough is left alone.
        let large = set_send_buffer_size(&stream, 2 * ACTIVATION_SEND_BUFFER).unwrap();
        assert_eq!(ensure_send_buffer(&stream).unwrap(), large);
        // What a host whose net.core.wmem_max is too low would leave: refused, naming the size.
        assert!(matches!(
            check_send_buffer(ACTIVATION_SEND_BUFFER - 1),
            Err(VhostUserFsError::SendBuffer(size)) if size == ACTIVATION_SEND_BUFFER - 1
        ));
        assert_eq!(
            check_send_buffer(ACTIVATION_SEND_BUFFER).unwrap(),
            ACTIVATION_SEND_BUFFER
        );
    }

    // A6: the backend gets one activation's messages at most, even if the device is asked to
    // activate again.
    #[test]
    fn test_no_second_activation() {
        let mem = shared_mem(false);
        let (mut device, backend, result, _) = activated(Behaviour::default(), &mem, &[0]);
        result.unwrap();
        let err = device
            .activate(mem.clone(), default_interrupt())
            .unwrap_err();
        assert!(matches!(err, ActivateError::Reactivation), "{err:?}");
        drop(device);
        // SET_FEATURES, SET_MEM_TABLE, SET_VRING_NUM, then five for the queue: once.
        assert_eq!(backend.wait_closed().len(), CONFIG_EXCHANGES + 8);
    }

    /// Run the event loop until it has nothing more to do. A handful of iterations suffice; an
    /// event that is never consumed fails the test instead of spinning it forever.
    fn run_events(manager: &mut EventManager) {
        for _ in 0..10 {
            if manager.run_with_timeout(100).unwrap() == 0 {
                return;
            }
        }
        panic!("the event loop never went idle");
    }

    // F8, F9: the backend closes at each activation exchange in turn. Either activation
    // fails, or the device notices the hang-up: it counts it, needs a reset, and sends a
    // config interrupt. Firecracker keeps running either way.
    #[test]
    fn test_backend_lost_at_every_activation_exchange() {
        let mem = shared_mem(false);
        let mut lost = 0;
        // Up to and including the last message for one queue.
        for at in CONFIG_EXCHANGES..CONFIG_EXCHANGES + 8 {
            let backend = FakeBackend::start(Behaviour {
                fault: Some((at, Fault::Close)),
                ..Default::default()
            });
            let device = VhostUserFs::with_timeout(fs_config(&backend), SHORT).unwrap();
            let device = Arc::new(Mutex::new(device));
            let mut manager = EventManager::new().unwrap();
            manager.add_subscriber(device.clone());
            let vq = VirtQueue::new(GuestAddress(0), &mem, 16);
            let interrupt = Arc::new(IrqTrigger::new());
            let result = {
                let mut d = device.lock().unwrap();
                set_ready(&mut d, 0, &vq);
                let features = d.avail_features();
                d.set_acked_features(features);
                d.activate(mem.clone(), interrupt.clone())
            };
            // Wait for the backend to have hung up.
            let log = backend.wait_closed();
            assert_eq!(log.len(), at + 1);
            run_events(&mut manager);
            let d = device.lock().unwrap();
            match result {
                Err(_) => {
                    assert!(!d.is_activated());
                    assert_eq!(d.metrics.activate_fails.count(), 1);
                }
                Ok(()) => {
                    lost += 1;
                    assert!(d.needs_reset(), "{at}");
                    assert_eq!(d.metrics.backend_lost.count(), 1);
                    assert!(interrupt.has_pending_interrupt(VirtioInterruptType::Config));
                }
            }
        }
        // The last exchange always completes activation before the backend closes.
        assert!(lost > 0);
    }

    // F8: a hang-up is reported once, and the event loop stops watching for it.
    #[test]
    fn test_backend_lost_is_reported_once() {
        let mem = shared_mem(false);
        // The last of the 8 activation messages for one queue.
        let backend = FakeBackend::start(Behaviour {
            fault: Some((CONFIG_EXCHANGES + 7, Fault::Close)),
            ..Default::default()
        });
        let device = VhostUserFs::with_timeout(fs_config(&backend), SHORT).unwrap();
        let device = Arc::new(Mutex::new(device));
        let mut manager = EventManager::new().unwrap();
        manager.add_subscriber(device.clone());
        // Before activation, nothing is watched.
        assert_eq!(manager.run_with_timeout(10).unwrap(), 0);
        assert!(!device.lock().unwrap().needs_reset());
        let vq = VirtQueue::new(GuestAddress(0), &mem, 16);
        {
            let mut d = device.lock().unwrap();
            set_ready(&mut d, 0, &vq);
            d.activate(mem.clone(), default_interrupt()).unwrap();
        }
        backend.wait_closed();
        // The activate event, then the hang-up.
        assert_eq!(manager.run_with_timeout(100).unwrap(), 1);
        assert_eq!(manager.run_with_timeout(100).unwrap(), 1);
        assert_eq!(manager.run_with_timeout(50).unwrap(), 0);
        let mut d = device.lock().unwrap();
        assert!(d.needs_reset());
        assert_eq!(d.metrics.backend_lost.count(), 1);
        d.backend_lost();
        assert_eq!(d.metrics.backend_lost.count(), 1);
    }

    // F10: no snapshot can name an fs device, so restore cannot reach one. The saved virtio
    // devices of each transport are exactly these fields; one added for fs devices fails to
    // compile here, and must come with its restore path and a check.
    #[test]
    fn test_snapshot_format_has_no_fs_device() {
        use crate::device_manager::persist::DeviceStates;
        let DeviceStates::<()> {
            block_devices: _,
            net_devices: _,
            vsock_device: _,
            balloon_device: _,
            mmds: _,
            entropy_device: _,
            pmem_devices: _,
            memory_device: _,
        } = DeviceStates::default();
    }

    // F10: a guest reset is not supported, as for vhost-user-block.
    #[test]
    fn test_reset_unsupported() {
        let (mut device, _backend) = device(Behaviour::default());
        assert!(!device.reset());
    }
}
