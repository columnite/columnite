// SPDX-License-Identifier: AGPL-3.0-only

//! Timestamps, visibility, commit and lock waits.
//!
//! Layer L1. Phase 2 builds it (`docs/design/06-phase-2-decisions.md`, P2-D1 to P2-D8).
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`manager`] | The counter of timestamps, snapshots, commit, waiting for each other, deadlocks |
//!
//! The versions of rows, undo and savepoints are in `columnite-storage`.

#![forbid(unsafe_code)]

pub mod manager;
