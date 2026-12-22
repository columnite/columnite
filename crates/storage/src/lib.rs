// SPDX-License-Identifier: AGPL-3.0-only

//! Table interface: row-id tree, hot and cold stores, indexes, freezer, recovery and checkpoints.
//!
//! Layer L1. Phase 1 fills it step by step
//! (`docs/design/05-phase-1-decisions.md`, P1-A18 and the order of work).
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`check`] | Checks a whole database |
//! | [`create`] | Creating a database |
//! | [`database`] | The open database: its tables |
//! | [`manifest`] | The format of the manifest's copies |
//! | [`manifests`] | The two files: opening, repair, update |
//! | [`store`] | Below the tables: recovery, checkpoints |
//! | [`system`] | The system root: where the tables are |
//! | [`table`] | A table: rows and indexes |
//! | [`transaction`] | Transactions: savepoints, commit, undo in the background |
//! | [`verify`] | Checks the page file of a closed database |
//! | [`versions`] | Older versions of rows, and their locks |

#![forbid(unsafe_code)]

pub mod check;
pub mod create;
pub mod database;
pub mod manifest;
pub mod manifests;
pub mod stale;
pub mod store;
pub mod system;
pub mod table;
pub mod transaction;
mod turn;
pub mod verify;
pub mod versions;
