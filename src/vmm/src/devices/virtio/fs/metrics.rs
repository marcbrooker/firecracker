// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Per-device vhost-user-fs metrics, emitted as `fs_<fs_id>`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

use crate::logger::{SharedIncMetric, SharedStoreMetric};

/// The metrics of every vhost-user-fs device, by `fs_id`.
pub(crate) static METRICS: RwLock<BTreeMap<String, Arc<FsDeviceMetrics>>> =
    RwLock::new(BTreeMap::new());

/// Serializes the metrics of every device, each as `fs_<fs_id>`.
pub fn flush_metrics<S: Serializer>(serializer: S) -> Result<S::Ok, S::Error> {
    let metrics = METRICS.read().unwrap();
    let mut map = serializer.serialize_map(Some(metrics.len()))?;
    for (id, device) in metrics.iter() {
        map.serialize_entry(&format!("fs_{id}"), device)?;
    }
    map.end()
}

/// The metrics of one vhost-user-fs device.
#[derive(Debug, Default, Serialize)]
pub struct FsDeviceMetrics {
    /// Number of failed activations.
    pub activate_fails: SharedIncMetric,
    /// Number of times the backend hung up after activation (F8).
    pub backend_lost: SharedIncMetric,
    /// Time to connect to and check the backend, in microseconds.
    pub init_time_us: SharedStoreMetric,
    /// Time to activate the device, in microseconds.
    pub activate_time_us: SharedStoreMetric,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logger::IncMetric;

    #[test]
    fn test_flush_names_each_device() {
        let device = Arc::new(FsDeviceMetrics::default());
        device.backend_lost.inc();
        METRICS
            .write()
            .unwrap()
            .insert("metrics_test".to_string(), device);
        let mut out = Vec::new();
        flush_metrics(&mut serde_json::Serializer::new(&mut out)).unwrap();
        let out: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(out["fs_metrics_test"]["backend_lost"], 1);
        METRICS.write().unwrap().remove("metrics_test");
    }
}
