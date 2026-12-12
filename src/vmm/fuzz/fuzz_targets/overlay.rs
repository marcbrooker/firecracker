// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Differential fuzzing of the drive overlay behind in-place reset: each
//! input is a sequence of guest requests and reset operations on a marked
//! drive, checked against a model of the disk (`tests/common`).

#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../../tests/common/mod.rs"]
mod common;

fuzz_target!(|data: &[u8]| common::differential(data));
