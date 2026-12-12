// Copyright 2020 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Defines the structures needed for saving/restoring block devices.

use device::ConfigSpace;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex};
use vmm_sys_util::eventfd::EventFd;

use super::device::{BlockResources, BlockRuntimeState, DiskProperties};
use super::io::{DiskImageFormat, FileEngine};
use super::worker::WorkerHandle;
use super::*;
use crate::devices::virtio::block::persist::BlockConstructorArgs;
use crate::devices::virtio::block::virtio::device::{
    FileEngineType, VirtioBlkTopology, VirtioBlockConfig,
};
use crate::devices::virtio::block::virtio::metrics::{BlockDeviceMetrics, METRICS};
use crate::devices::virtio::device::VirtioDeviceType;
use crate::devices::virtio::generated::virtio_blk::{
    VIRTIO_BLK_F_DISCARD, VIRTIO_BLK_F_MQ, VIRTIO_BLK_F_RO,
};
use crate::devices::virtio::persist::{PersistError, VirtioDeviceState};
use crate::rate_limiter::RateLimiter;
use crate::rate_limiter::persist::RateLimiterState;
use crate::snapshot::Persist;
use crate::vmm_config::RateLimiterConfig;
use crate::vstate::memory::GuestMemoryMmap;

/// Holds info about block's file engine type. Gets saved in snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileEngineTypeState {
    /// Sync File Engine.
    // If the snap version does not contain the `FileEngineType`, it must have been snapshotted
    // on a VM using the Sync backend.
    #[default]
    Sync,
    /// Async File Engine.
    Async,
}

impl From<FileEngineType> for FileEngineTypeState {
    fn from(file_engine_type: FileEngineType) -> Self {
        match file_engine_type {
            FileEngineType::Sync => FileEngineTypeState::Sync,
            FileEngineType::Async => FileEngineTypeState::Async,
        }
    }
}

impl From<FileEngineTypeState> for FileEngineType {
    fn from(file_engine_type_state: FileEngineTypeState) -> Self {
        match file_engine_type_state {
            FileEngineTypeState::Sync => FileEngineType::Sync,
            FileEngineTypeState::Async => FileEngineType::Async,
        }
    }
}

/// Holds info about the block device. Gets saved in snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtioBlockState {
    id: String,
    partuuid: Option<String>,
    cache_type: CacheType,
    root_device: bool,
    pub(crate) disk_path: String,
    pub virtio_state: VirtioDeviceState,
    rate_limiter_state: RateLimiterState,
    file_engine_type: FileEngineTypeState,
    blk_size: u32,
    topology: VirtioBlkTopology,
    discard_sector_alignment: u32,
    num_queues: Option<NonZeroU16>,
    #[serde(default)]
    disk_image_format: DiskImageFormat,
}

impl VirtioBlock {
    /// The worker owning the data path, if it runs on the VMM thread.
    fn inline_worker(&mut self) -> Option<&mut super::worker::BlockWorker> {
        match &mut self.state {
            BlockRuntimeState::Inline(worker) => Some(worker),
            _ => None,
        }
    }

    /// Why this drive cannot be reset in place (`crate::reset`), if it cannot:
    /// only an activated raw drive (Sync or Async engine) with a single queue
    /// on the VMM thread can.
    pub fn check_resettable(&self) -> Result<(), String> {
        let id = &self.config.drive_id;
        match &self.state {
            BlockRuntimeState::Inline(worker)
                if matches!(
                    worker.resources.disk.file_engine,
                    FileEngine::Sync(_) | FileEngine::Async(_)
                ) =>
            {
                Ok(())
            }
            BlockRuntimeState::Inline(_) => Err(format!(
                "drive {id}: only the Sync and Async IO engines can be reset in place"
            )),
            _ => Err(format!(
                "drive {id}: only an activated drive without worker threads can be reset in place"
            )),
        }
    }

    /// Whether the guest can write this drive.
    pub fn is_writable(&self) -> bool {
        !self.config.is_read_only
    }

    /// Freeze the backing file at the drive's current contents and send
    /// writes to an overlay from now on (`io::overlay`), for an in-place
    /// reset point. Marking again first writes the overlay's writes into the
    /// backing file.
    pub fn start_overlay(&mut self) -> Result<(), String> {
        let id = self.config.drive_id.clone();
        // The overlay goes next to the backing file, found from the path
        // Firecracker opened it by, which is valid in its (possibly
        // jailed) root.
        let path = std::path::Path::new(&self.config.path_on_host);
        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
            _ => std::path::PathBuf::from("."),
        };
        let worker = self
            .inline_worker()
            .ok_or_else(|| format!("drive {id} is not active"))?;
        let disk = &mut worker.resources.disk;
        let size = disk.nsectors << super::SECTOR_SHIFT;
        disk.file_engine
            .start_overlay(size, &dir)
            .map_err(|e| format!("drive {id}: {e}"))
    }

    /// Undo `start_overlay`: write the overlay's writes into the backing
    /// file, which then holds the drive as it is now, and drop the overlay.
    /// Does nothing for a drive without one.
    pub fn end_overlay(&mut self) -> Result<(), String> {
        let id = self.config.drive_id.clone();
        match self.inline_worker() {
            Some(worker) => worker
                .resources
                .disk
                .file_engine
                .end_overlay()
                .map_err(|e| format!("drive {id}: {e}")),
            None => Ok(()),
        }
    }

    /// First step of an in-place reset, before guest memory is put back:
    /// wait for the drive's I/O in flight (Async engine) and drop its
    /// results, so nothing completes into the memory or the queue the reset
    /// restores. The guest memory reads wrote is marked dirty, so it is put
    /// back with the rest.
    pub fn drain_for_reset(&mut self) -> Result<(), String> {
        let id = self.config.drive_id.clone();
        let Some(worker) = self.inline_worker() else {
            return Ok(());
        };
        worker
            .resources
            .disk
            .file_engine
            .drain_for_reset(&worker.active_state.mem)
            .map_err(|e| format!("drive {id}: draining I/O: {e}"))?;
        worker.resources.is_io_engine_throttled = false;
        Ok(())
    }

    /// Drop every write since the mark: the drive reads as the backing file
    /// again. Returns the bytes dropped.
    pub fn reset_overlay(&mut self) -> Result<u64, String> {
        let id = self.config.drive_id.clone();
        self.inline_worker()
            .and_then(|worker| worker.resources.disk.file_engine.reset_overlay())
            .ok_or_else(|| format!("drive {id} was not marked"))
    }

    /// Write the drive's current contents to a new file at `path`
    /// (`io::overlay::write_out`). Returns the bytes taken from the overlay.
    pub fn write_out(&self, path: &std::path::Path, sync: bool) -> Result<u64, String> {
        let id = &self.config.drive_id;
        let disk = match &self.state {
            BlockRuntimeState::Inline(worker) => &worker.resources.disk,
            BlockRuntimeState::Configuring(resources, _) if !resources.is_empty() => {
                &resources[0].disk
            }
            _ => {
                return Err(format!(
                    "drive {id}: cannot be written out with worker threads"
                ));
            }
        };
        if matches!(disk.file_engine, FileEngine::Vmdk(_)) {
            return Err(format!("drive {id}: a VMDK drive cannot be written out"));
        }
        super::io::overlay::write_out(
            disk.file_engine.file(),
            disk.file_engine.overlay(),
            disk.nsectors << super::SECTOR_SHIFT,
            path,
            sync,
        )
        .map_err(|e| format!("drive {id}: writing to {}: {e}", path.display()))
    }

    /// Point a saved state at another backing file.
    pub fn set_disk_path(state: &mut VirtioBlockState, path: String) {
        state.disk_path = path;
    }

    /// The id of the drive a saved state is for.
    pub fn state_id(state: &VirtioBlockState) -> &str {
        &state.id
    }

    /// Bytes written since the mark, if the drive has an overlay.
    pub fn overlay_bytes(&self) -> Option<u64> {
        match &self.state {
            BlockRuntimeState::Inline(worker) => worker
                .resources
                .disk
                .file_engine
                .overlay()
                .map(|o| o.dirty_runs().iter().map(|(_, len)| len).sum()),
            _ => None,
        }
    }

    /// Whether `reset_to_state(state)` would get past its own checks, and
    /// the drive can be reset at all, changing nothing.
    pub fn check_reset_to(&self, state: &VirtioBlockState) -> Result<(), String> {
        self.check_resettable()?;
        if state.disk_path != self.config.path_on_host {
            return Err(format!(
                "drive {}: backing file is {}, not {} as marked",
                self.config.drive_id, self.config.path_on_host, state.disk_path
            ));
        }
        Ok(())
    }

    /// Put this live drive back to `state` in place, for an in-place reset
    /// (`crate::reset`): acked features and the queue. The backing file's
    /// contents are reset separately, by the caller.
    pub fn reset_to_state(
        &mut self,
        state: &VirtioBlockState,
        mem: &GuestMemoryMmap,
    ) -> Result<(), VirtioBlockError> {
        if state.disk_path != self.config.path_on_host {
            return Err(VirtioBlockError::Persist(PersistError::InvalidInput));
        }
        self.acked_features = state.virtio_state.acked_features;
        let worker = self
            .inline_worker()
            .ok_or(VirtioBlockError::Persist(PersistError::InvalidInput))?;
        let resources = &mut worker.resources;
        state
            .virtio_state
            .reset_queues(
                VirtioDeviceType::Block,
                true,
                &mut [&mut resources.queue],
                &[&resources.queue_evt],
                mem,
            )
            .map_err(VirtioBlockError::Persist)?;
        resources.is_io_engine_throttled = false;
        self.lock_rate_limiter()
            .restore_in_place(&state.rate_limiter_state)
            .map_err(VirtioBlockError::RateLimiter)?;
        Ok(())
    }
}

impl Persist<'_> for VirtioBlock {
    type State = VirtioBlockState;
    type ConstructorArgs = BlockConstructorArgs;
    type Error = VirtioBlockError;

    fn save(&self) -> Self::State {
        let virtio_state = if let BlockRuntimeState::Threaded(active) = &self.state {
            VirtioDeviceState {
                device_type: VirtioDeviceType::Block,
                avail_features: self.avail_features,
                acked_features: self.acked_features,
                queues: active
                    .worker_handles
                    .iter()
                    .map(WorkerHandle::get_queue_state)
                    .collect(),
                activated: true,
            }
        } else {
            VirtioDeviceState::from_device(self, self.resources().iter().map(|r| &r.queue))
        };
        VirtioBlockState {
            id: self.config.drive_id.clone(),
            partuuid: self.config.partuuid.clone(),
            cache_type: self.config.cache_type,
            root_device: self.config.is_root_device,
            disk_path: self.config.path_on_host.clone(),
            virtio_state,
            rate_limiter_state: self.lock_rate_limiter().save(),
            file_engine_type: FileEngineTypeState::from(self.file_engine_type()),
            blk_size: self.config_space.blk_size,
            topology: self.config_space.topology,
            discard_sector_alignment: self.config_space.discard_sector_alignment,
            num_queues: self.config.num_queues,
            disk_image_format: self.config.image_format,
        }
    }

    fn restore(
        constructor_args: Self::ConstructorArgs,
        state: &Self::State,
    ) -> Result<Self, Self::Error> {
        let is_read_only = state.virtio_state.avail_features & (1u64 << VIRTIO_BLK_F_RO) != 0;
        let rate_limiter = RateLimiter::restore((), &state.rate_limiter_state)
            .map_err(VirtioBlockError::RateLimiter)?;
        let rate_limiter_config: RateLimiterConfig = (&rate_limiter).into();
        let num_queues = state
            .num_queues
            .map_or(DEFAULT_BLOCK_NUM_QUEUES, NonZeroU16::get);
        let mq_offered = state.virtio_state.avail_features & (1u64 << VIRTIO_BLK_F_MQ) != 0;
        if num_queues > 1 && !mq_offered {
            return Err(VirtioBlockError::Persist(PersistError::InvalidInput));
        }
        let config = VirtioBlockConfig {
            drive_id: state.id.clone(),
            partuuid: state.partuuid.clone(),
            is_root_device: state.root_device,
            cache_type: state.cache_type,
            dmb_size_mib: None,
            is_read_only,
            discard: state.virtio_state.avail_features & (1u64 << VIRTIO_BLK_F_DISCARD) != 0,
            num_queues: state.num_queues,
            path_on_host: state.disk_path.clone(),
            rate_limiter: rate_limiter_config.into_option(),
            file_engine_type: state.file_engine_type.into(),
            image_format: state.disk_image_format,
            blk_size: Some(state.blk_size),
            topology: Some(state.topology),
        };

        let queues = state
            .virtio_state
            .build_queues_checked(
                &constructor_args.mem,
                VirtioDeviceType::Block,
                usize::from(num_queues),
                FIRECRACKER_MAX_QUEUE_SIZE,
            )
            .map_err(VirtioBlockError::Persist)?;
        let mut resources = Vec::with_capacity(usize::from(num_queues));
        for (queue_idx, queue) in (0..num_queues).zip(queues) {
            resources.push(BlockResources {
                queue,
                queue_evt: EventFd::new(libc::EFD_NONBLOCK).map_err(VirtioBlockError::EventFd)?,
                queue_idx,
                disk: DiskProperties::new(
                    &state.disk_path,
                    is_read_only,
                    state.file_engine_type.into(),
                    state.disk_image_format,
                )?,
                is_io_engine_throttled: false,
            });
        }

        let config_space = ConfigSpace {
            capacity: resources[0].disk.nsectors.to_le(),
            blk_size: state.blk_size,
            topology: state.topology,
            discard_sector_alignment: state.discard_sector_alignment,
            num_queues: num_queues.to_le(),
            ..Default::default()
        };

        let metrics = Arc::clone(
            METRICS
                .write()
                .unwrap()
                .entry(state.id.clone())
                .or_insert_with(|| Arc::new(BlockDeviceMetrics::default())),
        );

        Ok(VirtioBlock {
            avail_features: state.virtio_state.avail_features,
            acked_features: state.virtio_state.acked_features,
            config_space,
            activate_evt: EventFd::new(libc::EFD_NONBLOCK).map_err(VirtioBlockError::EventFd)?,
            config,
            dmb_size_mib: None,
            rate_limiter: Arc::new(Mutex::new(rate_limiter)),
            state: BlockRuntimeState::Configuring(resources, Vec::new()),
            metrics,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use vmm_sys_util::tempfile::TempFile;

    use super::*;
    use crate::devices::virtio::block::virtio::test_utils::{
        default_block_with_path, default_config, set_queue,
    };
    use crate::devices::virtio::device::VirtioDevice;
    use crate::devices::virtio::test_utils::{VirtQueue, default_interrupt, default_mem};
    use crate::vmm_config::enclave::DmbSizeMib;
    use crate::vstate::memory::{Bytes, GuestAddress};
    use std::os::unix::fs::FileExt;

    #[test]
    fn test_cache_semantic_ser() {
        // We create the backing file here so that it exists for the whole lifetime of the test.
        let f = TempFile::new().unwrap();
        f.as_file().set_len(0x1000).unwrap();

        let config = VirtioBlockConfig {
            drive_id: "test".to_string(),
            path_on_host: f.as_path().to_str().unwrap().to_string(),
            is_root_device: false,
            partuuid: None,
            is_read_only: false,
            discard: false,
            num_queues: None,
            cache_type: CacheType::Writeback,
            dmb_size_mib: None,
            rate_limiter: None,
            file_engine_type: FileEngineType::default(),
            image_format: DiskImageFormat::Raw,
            blk_size: None,
            topology: None,
        };

        let block = VirtioBlock::new(config).unwrap();

        // Save the block device.
        let block_state = block.save();
        let _serialized_data = bitcode::serialize(&block_state).unwrap();
    }

    #[test]
    fn test_file_engine_type() {
        // Test conversions between FileEngineType and FileEngineTypeState.
        assert_eq!(
            FileEngineTypeState::Async,
            FileEngineTypeState::from(FileEngineType::Async)
        );
        assert_eq!(
            FileEngineTypeState::Sync,
            FileEngineTypeState::from(FileEngineType::Sync)
        );
        assert_eq!(FileEngineType::Async, FileEngineTypeState::Async.into());
        assert_eq!(FileEngineType::Sync, FileEngineTypeState::Sync.into());
        // Test default impl.
        assert_eq!(FileEngineTypeState::default(), FileEngineTypeState::Sync);
    }

    #[test]
    fn test_persistence() {
        // We create the backing file here so that it exists for the whole lifetime of the test.
        let f = TempFile::new().unwrap();
        f.as_file().set_len(0x1000).unwrap();

        let config = VirtioBlockConfig {
            drive_id: "test".to_string(),
            path_on_host: f.as_path().to_str().unwrap().to_string(),
            is_root_device: false,
            partuuid: None,
            is_read_only: false,
            discard: false,
            num_queues: None,
            cache_type: CacheType::Unsafe,
            dmb_size_mib: Some(DmbSizeMib::try_from(32).unwrap()),
            rate_limiter: None,
            file_engine_type: FileEngineType::default(),
            image_format: DiskImageFormat::Raw,
            blk_size: None,
            topology: None,
        };

        let block = VirtioBlock::new(config).unwrap();
        let guest_mem = default_mem();

        // Save the block device.
        let block_state = block.save();
        let serialized_data = bitcode::serialize(&block_state).unwrap();

        // Restore the block device.
        let restored_state = bitcode::deserialize(&serialized_data).unwrap();
        let restored_block =
            VirtioBlock::restore(BlockConstructorArgs { mem: guest_mem }, &restored_state).unwrap();

        // Test that virtio specific fields are the same.
        assert_eq!(restored_block.device_type(), VirtioDeviceType::Block);
        assert_eq!(restored_block.avail_features(), block.avail_features());
        assert_eq!(restored_block.acked_features(), block.acked_features());
        assert_eq!(
            restored_block.resources()[0].queue.save(),
            block.resources()[0].queue.save()
        );
        assert!(!block.is_activated());
        assert!(!restored_block.is_activated());

        assert_eq!(restored_block.dmb_size_mib(), None);
        // Test that block specific fields are the same.
        assert_eq!(
            restored_block.config().path_on_host,
            block.config().path_on_host
        );
    }

    #[test]
    fn test_threaded_persistence() {
        for engine in [FileEngineType::Sync, FileEngineType::Async] {
            let disk = TempFile::new().unwrap();
            disk.as_file().set_len(0x1000).unwrap();
            let mut block =
                default_block_with_path(disk.as_path().to_str().unwrap().to_string(), engine);
            block.config.num_queues = NonZeroU16::new(1);
            block.spawn_worker(Arc::new(vec![])).unwrap();
            let mem = default_mem();
            let vq = VirtQueue::new(GuestAddress(0), &mem, BLOCK_QUEUE_SIZE);
            set_queue(&mut block, 0, vq.create_queue());
            block.set_acked_features(block.avail_features());
            block.activate(mem.clone(), default_interrupt()).unwrap();
            // Pause the worker for snapshotting
            block.prepare_save();

            let state = block.save();
            let serialized = bitcode::serialize(&state).unwrap();
            let restored_state = bitcode::deserialize(&serialized).unwrap();
            let restored =
                VirtioBlock::restore(BlockConstructorArgs { mem }, &restored_state).unwrap();

            assert_eq!(state.num_queues, NonZeroU16::new(1));
            assert!(state.virtio_state.activated);
            assert_eq!(restored.config().num_queues, NonZeroU16::new(1));
            assert!(!restored.is_activated());
            assert_eq!(restored.acked_features(), block.acked_features());
            assert_eq!(restored.queue_config(0), block.queue_config(0));
            assert_eq!(restored.file_engine_type(), engine);
        }
    }

    #[test]
    fn test_reset_in_place() {
        let disk = TempFile::new().unwrap();
        disk.as_file().set_len(0x1000).unwrap();
        let mut block = default_block_with_path(
            disk.as_path().to_str().unwrap().to_string(),
            FileEngineType::Sync,
        );
        // Not activated: no inline data path to reset.
        block.check_resettable().unwrap_err();
        let mem = default_mem();
        let vq = VirtQueue::new(GuestAddress(0), &mem, BLOCK_QUEUE_SIZE);
        set_queue(&mut block, 0, vq.create_queue());
        block.set_acked_features(block.avail_features());
        block.activate(mem.clone(), default_interrupt()).unwrap();
        block.check_resettable().unwrap();
        assert!(block.is_writable());
        let state = block.save();

        // Not marked: nothing to reset.
        block.reset_overlay().unwrap_err();
        block.start_overlay().unwrap();

        // Move the queue and features on, write a sector, then reset.
        let addr = GuestAddress(0x2000);
        mem.write_slice(&[0xab; 512], addr).unwrap();
        {
            let worker = block.inline_worker().unwrap();
            worker.resources.queue.next_avail += std::num::Wrapping(3);
            worker.resources.queue.next_used += std::num::Wrapping(2);
            let FileEngine::Sync(engine) = &mut worker.resources.disk.file_engine else {
                panic!("sync engine");
            };
            engine.write(512, &mem, addr, 512).unwrap();
            engine.read(0, &mem, GuestAddress(0x3000), 1024).unwrap();
        }
        let mut seen = [0u8; 1024];
        mem.read_slice(&mut seen, GuestAddress(0x3000)).unwrap();
        assert_eq!(seen[..512], [0; 512]);
        assert_eq!(seen[512..], [0xab; 512]);
        // The backing file was not written; the overlay holds a whole chunk.
        let mut raw = vec![0u8; 0x1000];
        disk.as_file().read_exact_at(&mut raw, 0).unwrap();
        assert!(raw.iter().all(|b| *b == 0));
        assert_eq!(block.overlay_bytes(), Some(4096));

        block.set_acked_features(0);
        block.reset_to_state(&state, &mem).unwrap();
        assert_eq!(block.acked_features(), state.virtio_state.acked_features);
        assert_eq!(
            block.resources()[0].queue.save(),
            state.virtio_state.queues[0]
        );
        assert_eq!(block.reset_overlay().unwrap(), 4096);
        assert_eq!(block.overlay_bytes(), Some(0));
        {
            let worker = block.inline_worker().unwrap();
            let FileEngine::Sync(engine) = &mut worker.resources.disk.file_engine else {
                panic!("sync engine");
            };
            engine.read(0, &mem, GuestAddress(0x3000), 1024).unwrap();
        }
        mem.read_slice(&mut seen, GuestAddress(0x3000)).unwrap();
        assert_eq!(seen, [0; 1024]);

        // A state for another drive is refused.
        let mut other = state.clone();
        other.disk_path = "/elsewhere".to_string();
        block.reset_to_state(&other, &mem).unwrap_err();
    }

    #[test]
    fn test_mq_persistence() {
        for engine in [FileEngineType::Sync, FileEngineType::Async] {
            let disk = TempFile::new().unwrap();
            disk.as_file().set_len(0x1000).unwrap();
            let disk_path = disk.as_path().to_str().unwrap().to_owned();
            let mut config = default_config(disk_path, engine);
            config.num_queues = NonZeroU16::new(2);
            let mut block = VirtioBlock::new(config).unwrap();
            block.spawn_worker(Arc::new(vec![])).unwrap();
            let mem = default_mem();
            let vq = VirtQueue::new(GuestAddress(0), &mem, BLOCK_QUEUE_SIZE);
            set_queue(&mut block, 0, vq.create_queue());
            block.set_acked_features(block.avail_features());
            block.activate(mem.clone(), default_interrupt()).unwrap();
            assert!(!block.queue_config(1).unwrap().ready);

            // Unused queues stay idle through the worker and snapshot lifecycle.
            block.kick();
            block.prepare_save();
            block.commit_dirty();

            let state = block.save();
            let serialized = bitcode::serialize(&state).unwrap();
            let restored_state = bitcode::deserialize(&serialized).unwrap();
            let restored =
                VirtioBlock::restore(BlockConstructorArgs { mem }, &restored_state).unwrap();

            assert_eq!(state.virtio_state.queues.len(), 2);
            assert_eq!(restored.num_queues(), 2);
            assert_eq!(restored.config().num_queues, NonZeroU16::new(2));
            assert_eq!(u16::from_le(restored.config_space.num_queues), 2);
            assert_eq!(restored.avail_features(), block.avail_features());
            assert_eq!(restored.acked_features(), block.acked_features());
            for idx in 0..2 {
                assert_eq!(
                    restored.resources()[idx].queue_idx,
                    u16::try_from(idx).unwrap()
                );
                assert_eq!(restored.queue_config(idx), block.queue_config(idx));
            }
        }
    }
}
