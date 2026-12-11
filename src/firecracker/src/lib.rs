// Copyright 2024 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

pub mod api_server;

// The layered UFFD handler example's memory view, built here only so that
// `cargo kani` (which checks library and binary targets, not examples)
// runs its harnesses.
#[cfg(kani)]
#[path = "../examples/uffd/layered_mem.rs"]
mod layered_mem;
