// SPDX-License-Identifier: AGPL-3.0-only

//! Timestamps, version chains, visibility, commit, garbage collection and lock waits.
//!
//! Layer L1. Phase 2 builds it (`docs/design/06-phase-2-decisions.md`, P2-D1 to P2-D8).
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`manager`] | The counter of timestamps, snapshots, commit, waiting for each other, deadlocks |
//!
//! Version chains and garbage collection follow with the steps that need them.

#![forbid(unsafe_code)]

pub mod manager;
