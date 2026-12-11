// SPDX-License-Identifier: AGPL-3.0-only

//! Foundation layer (L0) of Columnite.
//!
//! `columnite-base` holds the small, dependency-free building blocks every other
//! crate uses. It performs no I/O and has no global mutable state (rule M7).
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`id`] | Strongly typed identifiers (`TableId`, `RowId`, `Lsn`, `TxnId`, `Ts`, ...) |
//! | [`error`] | SQLSTATE codes and the [`error::SqlError`] trait shared by crate errors |
//! | [`config`] | Dependency-free configuration parser and the typed [`config::Config`] |
//! | [`memory`] | Hierarchical [`memory::MemoryBudget`] and RAII [`memory::MemoryReservation`] |
//! | [`crc32c`] | CRC32C checksums (portable slicing-by-8) |
//! | [`metrics`] | Lock-free counters, gauges and log-linear histograms |
//! | [`hash`] | Fast deterministic hashing for internal hash tables |
//!
//! The crate contains no `unsafe` code (rule C1).

#![forbid(unsafe_code)]

#[cfg(not(target_pointer_width = "64"))]
compile_error!("Columnite supports 64-bit targets only (decision K2)");

pub mod config;
pub mod crc32c;
pub mod error;
pub mod hash;
pub mod id;
pub mod memory;
pub mod metrics;

mod sync;
