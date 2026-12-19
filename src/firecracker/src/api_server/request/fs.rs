// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use vmm::logger::{IncMetric, METRICS};
use vmm::rpc_interface::VmmAction;
use vmm::vmm_config::fs::FsDeviceConfig;

use super::super::parsed_request::{ParsedRequest, RequestError, checked_id};
use super::{Body, StatusCode};

pub(crate) fn parse_put_fs(
    body: &Body,
    id_from_path: Option<&str>,
) -> Result<ParsedRequest, RequestError> {
    METRICS.put_api_requests.fs_count.inc();
    let id = if let Some(id) = id_from_path {
        checked_id(id).inspect_err(|_| METRICS.put_api_requests.fs_fails.inc())?
    } else {
        METRICS.put_api_requests.fs_fails.inc();
        return Err(RequestError::EmptyID);
    };

    let device_cfg = serde_json::from_slice::<FsDeviceConfig>(body.raw()).inspect_err(|_| {
        METRICS.put_api_requests.fs_fails.inc();
    })?;

    if id != device_cfg.fs_id {
        METRICS.put_api_requests.fs_fails.inc();
        Err(RequestError::Generic(
            StatusCode::BadRequest,
            "The id from the path does not match the id from the body!".to_string(),
        ))
    } else {
        Ok(ParsedRequest::new_sync(VmmAction::InsertFsDevice(
            device_cfg,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_server::parsed_request::tests::vmm_action_from_request;

    #[test]
    fn test_parse_put_fs_request() {
        parse_put_fs(&Body::new("invalid_payload"), None).unwrap_err();
        parse_put_fs(&Body::new("invalid_payload"), Some("id")).unwrap_err();

        let body = r#"{ "fs_id": "bar", "socket": "/tmp/fs.sock" }"#;
        // The id in the path must match the body's.
        parse_put_fs(&Body::new(body), Some("foo")).unwrap_err();
        // Unknown fields are refused.
        let extra = r#"{ "fs_id": "foo", "socket": "/tmp/fs.sock", "tag": "x" }"#;
        parse_put_fs(&Body::new(extra), Some("foo")).unwrap_err();

        let body = r#"{ "fs_id": "foo", "socket": "/tmp/fs.sock" }"#;
        let request = parse_put_fs(&Body::new(body), Some("foo")).unwrap();
        assert_eq!(
            vmm_action_from_request(request),
            VmmAction::InsertFsDevice(FsDeviceConfig {
                fs_id: "foo".to_string(),
                socket: "/tmp/fs.sock".to_string(),
            })
        );
    }
}
