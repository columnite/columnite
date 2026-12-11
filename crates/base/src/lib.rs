// SPDX-License-Identifier: AGPL-3.0-only

//! Foundation layer (L0) of Columnite.
//!
//! `columnite-base` holds the small building blocks every other
//! crate uses. It performs no I/O and has no global mutable state (rule M7).
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`id`] | Strongly typed identifiers (`TableId`, `RowId`, `Lsn`, `TxnId`, `Ts`, ...) |
//! | [`error`] | SQLSTATE codes and the [`error::SqlError`] trait shared by crate errors |
//! | [`config`] | Dependency-free configuration parser and the typed [`config::Config`] |
//! | [`memory`] | Hierarchical [`memory::MemoryBudget`] and RAII [`memory::MemoryReservation`] |
//! | [`crc32c`] | CRC32C checksums (CPU instructions, portable slicing-by-8 fallback) |
//! | [`metrics`] | Lock-free counters, gauges and log-linear histograms |
//! | [`hash`] | Fast deterministic hashing for internal hash tables |
//!
//! [`crc32c`] is the crate `columnite-crc32c`, re-exported: its calls into the
//! CPU's CRC32C instructions need `unsafe`, which this crate forbids (rule C1,
//! ADR 0019).

#![forbid(unsafe_code)]

#[cfg(not(target_pointer_width = "64"))]
compile_error!("Columnite supports 64-bit targets only (decision K2)");

pub mod config;
pub mod error;
pub mod hash;
pub mod id;
pub mod memory;
pub mod metrics;

pub use columnite_crc32c as crc32c;

mod sync;
