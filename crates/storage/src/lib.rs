// SPDX-License-Identifier: AGPL-3.0-only

//! Table interface: row-id tree, hot and cold stores, indexes, freezer, recovery and checkpoints.
//!
//! Layer L1. Phase 1 fills it step by step
//! (`docs/design/05-phase-1-decisions.md`, P1-A18 and the order of work).
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`create`] | Creating a database |
//! | [`manifest`] | The format of the manifest's copies |
//! | [`manifests`] | The two files: opening, repair, update |
//! | [`store`] | The open database: recovery, checkpoints |

#![forbid(unsafe_code)]

pub mod create;
pub mod manifest;
pub mod manifests;
pub mod store;
