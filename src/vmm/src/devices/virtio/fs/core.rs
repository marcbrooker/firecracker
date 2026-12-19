// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The vhost-user-fs device's decisions, without I/O, so that Kani can check them.
//!
//! | Function | Spec |
//! |---|---|
//! | [`validate_backend`], [`validate_features`], [`validate_protocol_features`], [`validate_config`] | F6: which backends and configs are accepted |
//! | [`offered_features`], [`backend_features`] | F2: what the guest is offered, what the backend is told |
//! | [`ready_queues`] | F3: which queues reach the backend |
//! | [`read_config`] | F1: what a guest config read returns |

#![forbid(unsafe_code)]

use crate::devices::virtio::generated::virtio_config::VIRTIO_F_VERSION_1;

/// Size of the virtio-fs config: a 36-byte tag, then `num_request_queues`.
pub const FS_CONFIG_LEN: u32 = 40;
/// [`FS_CONFIG_LEN`], as a `usize`.
pub const FS_CONFIG_SIZE: usize = FS_CONFIG_LEN as usize;
/// Size of the tag field of the config.
pub const TAG_SIZE: usize = 36;
/// The most request queues the device accepts from a backend.
pub const MAX_REQUEST_QUEUES: u32 = 8;
/// The most queues the device has: the high-priority queue and the request queues.
pub const MAX_QUEUES: usize = 1 + MAX_REQUEST_QUEUES as usize;

/// The virtio features the device itself supports. Nothing device specific: in
/// particular not `VIRTIO_FS_F_NOTIFICATION` (bit 0), so there is no notification queue.
pub const DEVICE_FEATURES: u64 = 1 << VIRTIO_F_VERSION_1;
/// `VHOST_USER_F_PROTOCOL_FEATURES`: a vhost-user feature bit, never offered to the guest.
pub const PROTOCOL_FEATURES_BIT: u64 = 1 << 30;
/// `VHOST_USER_PROTOCOL_F_MQ`.
pub const PROTOCOL_MQ: u64 = 1 << 0;
/// `VHOST_USER_PROTOCOL_F_CONFIG`.
pub const PROTOCOL_CONFIG: u64 = 1 << 9;
/// The protocol features the device asks for: both are required (F6).
pub const REQUIRED_PROTOCOL_FEATURES: u64 = PROTOCOL_MQ | PROTOCOL_CONFIG;

/// Why a backend is refused (F6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, displaydoc::Display)]
pub enum BackendRefusal {
    /// the backend does not offer VIRTIO_F_VERSION_1
    NoVersion1,
    /// the backend does not offer vhost-user protocol features
    NoProtocolFeatures,
    /// the backend does not support the CONFIG and MQ protocol features
    MissingProtocolFeatures,
    /// the backend's config is {0} bytes, not 40
    ConfigSize(usize),
    /// the backend's tag is empty
    EmptyTag,
    /// the backend's tag has a non-NUL byte after its first NUL
    TagNotPadded,
    /// the backend asks for {0} request queues; it must be 1 to 8
    RequestQueues(u32),
}

/// What the device keeps from an accepted backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcceptedBackend {
    /// The backend's config, as the guest reads it (F1).
    pub config: [u8; FS_CONFIG_SIZE],
    /// `num_request_queues`, between 1 and [`MAX_REQUEST_QUEUES`].
    pub request_queues: u32,
}

impl AcceptedBackend {
    /// The number of queues the device has: the high-priority queue and the request queues.
    pub fn num_queues(&self) -> usize {
        // request_queues <= MAX_REQUEST_QUEUES, so this cannot overflow.
        1 + self.request_queues as usize
    }
}

/// Refuse a backend whose virtio features lack `VIRTIO_F_VERSION_1` or the protocol
/// features bit (F6).
pub fn validate_features(features: u64) -> Result<(), BackendRefusal> {
    if features & DEVICE_FEATURES != DEVICE_FEATURES {
        return Err(BackendRefusal::NoVersion1);
    }
    if features & PROTOCOL_FEATURES_BIT == 0 {
        return Err(BackendRefusal::NoProtocolFeatures);
    }
    Ok(())
}

/// Refuse a backend whose protocol features lack `CONFIG` or `MQ` (F6).
pub fn validate_protocol_features(protocol_features: u64) -> Result<(), BackendRefusal> {
    if protocol_features & REQUIRED_PROTOCOL_FEATURES != REQUIRED_PROTOCOL_FEATURES {
        return Err(BackendRefusal::MissingProtocolFeatures);
    }
    Ok(())
}

/// Accept or refuse a backend from what it offered (F6).
///
/// `features` are the backend's virtio features, `protocol_features` the protocol
/// features both sides agreed on, and `config` the config the backend returned.
pub fn validate_backend(
    features: u64,
    protocol_features: u64,
    config: &[u8],
) -> Result<AcceptedBackend, BackendRefusal> {
    validate_features(features)?;
    validate_protocol_features(protocol_features)?;
    validate_config(config)
}

/// Accept a config that is 40 bytes, whose tag is non-empty and NUL padded, and whose
/// `num_request_queues` is 1 to [`MAX_REQUEST_QUEUES`] (F6).
pub fn validate_config(config: &[u8]) -> Result<AcceptedBackend, BackendRefusal> {
    let config: [u8; FS_CONFIG_SIZE] = config
        .try_into()
        .map_err(|_| BackendRefusal::ConfigSize(config.len()))?;
    let (tag, queues) = config.split_at(TAG_SIZE);
    match tag.iter().position(|&b| b == 0) {
        Some(0) => return Err(BackendRefusal::EmptyTag),
        Some(first_nul) if tag[first_nul..].iter().any(|&b| b != 0) => {
            return Err(BackendRefusal::TagNotPadded);
        }
        // A full 36-byte tag has no NUL; the spec allows it.
        _ => {}
    }
    let request_queues = u32::from_le_bytes([queues[0], queues[1], queues[2], queues[3]]);
    if request_queues == 0 || request_queues > MAX_REQUEST_QUEUES {
        return Err(BackendRefusal::RequestQueues(request_queues));
    }
    Ok(AcceptedBackend {
        config,
        request_queues,
    })
}

/// The features offered to the guest: the device's own, where the backend has them too (F2).
pub fn offered_features(backend_features: u64) -> u64 {
    backend_features & DEVICE_FEATURES
}

/// The features sent to the backend in `SET_FEATURES`: what the guest acknowledged,
/// limited to what was offered, plus the protocol features bit (F2).
pub fn backend_features(offered: u64, guest_acked: u64) -> u64 {
    (guest_acked & offered) | PROTOCOL_FEATURES_BIT
}

/// The indices of the queues the guest made ready, in order, or `None` if none is (F3).
///
/// At most [`MAX_QUEUES`] entries of `ready` are looked at; the device never has more.
pub fn ready_queues(ready: &[bool]) -> Option<ReadyQueues> {
    let mut out = ReadyQueues {
        indices: [0; MAX_QUEUES],
        len: 0,
    };
    for (index, &is_ready) in ready.iter().enumerate().take(MAX_QUEUES) {
        if is_ready {
            out.indices[out.len] = index;
            out.len += 1;
        }
    }
    (out.len > 0).then_some(out)
}

/// A list of queue indices, without allocation, so that Kani can reason about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadyQueues {
    indices: [usize; MAX_QUEUES],
    len: usize,
}

impl ReadyQueues {
    /// The indices, in increasing order.
    pub fn as_slice(&self) -> &[usize] {
        &self.indices[..self.len]
    }
}

/// Fill `data` with the config from `offset`: config bytes where there are any, zeros
/// past the end (F1).
pub fn read_config(config: &[u8; FS_CONFIG_SIZE], offset: u64, data: &mut [u8]) {
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    let from = config.get(start..).unwrap_or(&[]);
    let len = from.len().min(data.len());
    data[..len].copy_from_slice(&from[..len]);
    data[len..].fill(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(tag: &[u8], queues: u32) -> Vec<u8> {
        let mut c = vec![0u8; FS_CONFIG_SIZE];
        c[..tag.len()].copy_from_slice(tag);
        c[TAG_SIZE..].copy_from_slice(&queues.to_le_bytes());
        c
    }

    const GOOD_FEATURES: u64 = DEVICE_FEATURES | PROTOCOL_FEATURES_BIT;

    #[test]
    fn test_accepts_a_valid_backend() {
        let c = config(b"share", 2);
        let accepted = validate_backend(GOOD_FEATURES, REQUIRED_PROTOCOL_FEATURES, &c).unwrap();
        assert_eq!(&accepted.config[..], &c[..]);
        assert_eq!(accepted.request_queues, 2);
        assert_eq!(accepted.num_queues(), 3);
        // The most request queues F6 allows.
        let c = config(b"share", MAX_REQUEST_QUEUES);
        let accepted = validate_backend(GOOD_FEATURES, REQUIRED_PROTOCOL_FEATURES, &c).unwrap();
        assert_eq!(accepted.num_queues(), MAX_QUEUES);
    }

    #[test]
    fn test_accepts_a_full_length_tag() {
        let c = config(&[b'a'; TAG_SIZE], 1);
        validate_backend(GOOD_FEATURES, REQUIRED_PROTOCOL_FEATURES, &c).unwrap();
    }

    #[test]
    fn test_refusals() {
        let good = config(b"share", 1);
        let cases: Vec<(u64, u64, Vec<u8>, BackendRefusal)> = vec![
            (
                PROTOCOL_FEATURES_BIT,
                REQUIRED_PROTOCOL_FEATURES,
                good.clone(),
                BackendRefusal::NoVersion1,
            ),
            (
                DEVICE_FEATURES,
                REQUIRED_PROTOCOL_FEATURES,
                good.clone(),
                BackendRefusal::NoProtocolFeatures,
            ),
            (
                GOOD_FEATURES,
                PROTOCOL_CONFIG,
                good.clone(),
                BackendRefusal::MissingProtocolFeatures,
            ),
            (
                GOOD_FEATURES,
                PROTOCOL_MQ,
                good.clone(),
                BackendRefusal::MissingProtocolFeatures,
            ),
            (
                GOOD_FEATURES,
                REQUIRED_PROTOCOL_FEATURES,
                good[..39].to_vec(),
                BackendRefusal::ConfigSize(39),
            ),
            (
                GOOD_FEATURES,
                REQUIRED_PROTOCOL_FEATURES,
                config(b"", 1),
                BackendRefusal::EmptyTag,
            ),
            (
                GOOD_FEATURES,
                REQUIRED_PROTOCOL_FEATURES,
                config(b"ab\0c", 1),
                BackendRefusal::TagNotPadded,
            ),
            (
                GOOD_FEATURES,
                REQUIRED_PROTOCOL_FEATURES,
                config(b"share", 0),
                BackendRefusal::RequestQueues(0),
            ),
            (
                GOOD_FEATURES,
                REQUIRED_PROTOCOL_FEATURES,
                config(b"share", 9),
                BackendRefusal::RequestQueues(9),
            ),
        ];
        for (features, protocol, c, want) in cases {
            assert_eq!(validate_backend(features, protocol, &c), Err(want));
        }
    }

    #[test]
    fn test_features() {
        assert_eq!(offered_features(u64::MAX), DEVICE_FEATURES);
        assert_eq!(offered_features(PROTOCOL_FEATURES_BIT | 1), 0);
        assert_eq!(
            backend_features(DEVICE_FEATURES, u64::MAX),
            DEVICE_FEATURES | PROTOCOL_FEATURES_BIT
        );
        assert_eq!(backend_features(DEVICE_FEATURES, 0), PROTOCOL_FEATURES_BIT);
    }

    #[test]
    fn test_ready_queues() {
        assert_eq!(ready_queues(&[]), None);
        assert_eq!(ready_queues(&[false, false]), None);
        assert_eq!(
            ready_queues(&[true, false, true]).unwrap().as_slice(),
            &[0, 2]
        );
        assert_eq!(ready_queues(&[false, true]).unwrap().as_slice(), &[1]);
        // The most queues a backend can ask for: the high-priority queue and 8 request queues.
        assert_eq!(
            ready_queues(&[true; 9]).unwrap().as_slice(),
            &[0, 1, 2, 3, 4, 5, 6, 7, 8]
        );
    }

    #[test]
    fn test_read_config() {
        let c: [u8; FS_CONFIG_SIZE] = config(b"share", 1).try_into().unwrap();
        let mut d = [0xffu8; 8];
        read_config(&c, 0, &mut d);
        assert_eq!(&d[..5], b"share");
        assert_eq!(&d[5..], &[0, 0, 0]);
        let mut d = [0xffu8; 8];
        read_config(&c, 36, &mut d);
        assert_eq!(d, [1, 0, 0, 0, 0, 0, 0, 0]);
        let mut d = [0xffu8; 4];
        read_config(&c, 40, &mut d);
        assert_eq!(d, [0; 4]);
        read_config(&c, u64::MAX, &mut d);
        assert_eq!(d, [0; 4]);
    }
}

#[cfg(kani)]
#[allow(dead_code)]
mod verification {
    use super::*;

    /// F6: the features are accepted exactly when they include VERSION_1 and the
    /// protocol features bit, and the protocol features exactly when they include CONFIG
    /// and MQ; `validate_backend` refuses on either before it looks at the config.
    #[kani::proof]
    fn verify_validate_features() {
        let features: u64 = kani::any();
        let protocol: u64 = kani::any();
        let features_ok =
            features & (1 << VIRTIO_F_VERSION_1) != 0 && features & PROTOCOL_FEATURES_BIT != 0;
        let protocol_ok = protocol & PROTOCOL_MQ != 0 && protocol & PROTOCOL_CONFIG != 0;
        assert!(validate_features(features).is_ok() == features_ok);
        assert!(validate_protocol_features(protocol).is_ok() == protocol_ok);

        // With a valid config, `validate_backend` decides on the features alone.
        let mut config = [0u8; FS_CONFIG_SIZE];
        config[0] = b'a';
        config[TAG_SIZE] = 1;
        let result = validate_backend(features, protocol, &config);
        assert!(result.is_ok() == (features_ok && protocol_ok));
    }

    /// F6: a 40-byte config is accepted exactly when its tag is non-empty and NUL padded
    /// and its queue count is 1 to 8; what is accepted is that config unchanged.
    #[kani::proof]
    #[kani::unwind(41)]
    #[kani::solver(cadical)]
    fn verify_validate_config() {
        let config: [u8; FS_CONFIG_SIZE] = kani::any();
        let result = validate_config(&config);

        let tag = &config[..TAG_SIZE];
        let queues = u32::from_le_bytes([config[36], config[37], config[38], config[39]]);
        let tag_ok = tag[0] != 0 && {
            // Every NUL is followed only by NULs.
            let mut ok = true;
            let mut seen_nul = false;
            let mut i = 0;
            while i < TAG_SIZE {
                if tag[i] == 0 {
                    seen_nul = true;
                } else if seen_nul {
                    ok = false;
                }
                i += 1;
            }
            ok
        };
        let should_accept = tag_ok && (1..=MAX_REQUEST_QUEUES).contains(&queues);

        match result {
            Ok(accepted) => {
                assert!(should_accept);
                assert!(accepted.config == config);
                assert!(accepted.request_queues == queues);
                assert!(accepted.num_queues() <= MAX_QUEUES);
            }
            Err(_) => assert!(!should_accept),
        }
    }

    /// F6: a config of any other length is refused.
    #[kani::proof]
    #[kani::unwind(42)]
    fn verify_validate_backend_size() {
        let len: usize = kani::any_where(|&l| l <= FS_CONFIG_SIZE + 1 && l != FS_CONFIG_SIZE);
        let buf: [u8; FS_CONFIG_SIZE + 1] = kani::any();
        let result = validate_backend(u64::MAX, u64::MAX, &buf[..len]);
        assert!(result == Err(BackendRefusal::ConfigSize(len)));
    }

    /// F2: the guest is offered only VERSION_1, and only when the backend has it; never
    /// VIRTIO_FS_F_NOTIFICATION or the vhost-user protocol bit. The backend is told
    /// exactly the guest's acknowledgement of offered features, plus the protocol bit.
    #[kani::proof]
    fn verify_features() {
        let backend: u64 = kani::any();
        let guest: u64 = kani::any();
        let offered = offered_features(backend);
        assert!(offered & !backend == 0);
        assert!(offered & !(1u64 << VIRTIO_F_VERSION_1) == 0);
        assert!(offered & 1 == 0);
        assert!(offered & PROTOCOL_FEATURES_BIT == 0);
        let told = backend_features(offered, guest);
        assert!(told & !PROTOCOL_FEATURES_BIT == guest & offered);
        assert!(told & PROTOCOL_FEATURES_BIT != 0);
    }

    /// F3: for any ready mask over up to MAX_QUEUES queues, the queues sent are exactly the
    /// ready ones, each once, at its own index, in order; none ready gives None.
    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_ready_queues() {
        let len: usize = kani::any_where(|&l| l <= MAX_QUEUES);
        let mask: [bool; MAX_QUEUES] = kani::any();
        let ready = &mask[..len];
        let any_ready = ready.iter().any(|&r| r);
        match ready_queues(ready) {
            None => assert!(!any_ready),
            Some(list) => {
                let sent = list.as_slice();
                assert!(any_ready);
                // Each sent index is ready and in range, in increasing order.
                let mut i = 0;
                while i < sent.len() {
                    assert!(sent[i] < len);
                    assert!(ready[sent[i]]);
                    if i > 0 {
                        assert!(sent[i - 1] < sent[i]);
                    }
                    i += 1;
                }
                // Every ready index is sent.
                let q: usize = kani::any_where(|&q| q < len);
                if ready[q] {
                    assert!(sent.contains(&q));
                }
            }
        }
    }

    /// F1: every byte the guest reads is the config byte at its offset, or zero past it.
    #[kani::proof]
    #[kani::unwind(9)]
    fn verify_read_config() {
        let config: [u8; FS_CONFIG_SIZE] = kani::any();
        let offset: u64 = kani::any();
        let len: usize = kani::any_where(|&l| l <= 8);
        let mut data: [u8; 8] = kani::any();
        read_config(&config, offset, &mut data[..len]);
        let i: usize = kani::any_where(|&i| i < len);
        let at = offset.checked_add(i as u64);
        match at {
            Some(at) if at < FS_CONFIG_SIZE as u64 => assert!(data[i] == config[at as usize]),
            _ => assert!(data[i] == 0),
        }
    }
}
