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
//! | [`crc32c`] | CRC32C checksums (CPU instructions, portable slicing-by-8 fallback) |
//! | [`metrics`] | Lock-free counters, gauges and log-linear histograms |
//! | [`hash`] | Fast deterministic hashing for internal hash tables |
//!
//! The only `unsafe` code is the call into the CPU's CRC32C instructions in
//! [`crc32c`] (rule C1 as amended by ADR 0019); every other module forbids
//! it, so only `crc32c` can lift the crate-wide `deny` (and `cargo xtask
//! check-unsafe` confines that to its `hw` module).

#![deny(unsafe_code)]

#[cfg(not(target_pointer_width = "64"))]
compile_error!("Columnite supports 64-bit targets only (decision K2)");

#[forbid(unsafe_code)]
pub mod config;
pub mod crc32c;
#[forbid(unsafe_code)]
pub mod error;
#[forbid(unsafe_code)]
pub mod hash;
#[forbid(unsafe_code)]
pub mod id;
#[forbid(unsafe_code)]
pub mod memory;
#[forbid(unsafe_code)]
pub mod metrics;

#[forbid(unsafe_code)]
mod sync;
