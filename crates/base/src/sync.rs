// SPDX-License-Identifier: AGPL-3.0-only

//! Synchronization primitives shim.
//!
//! Under `--cfg loom` the atomics and `Arc` come from `loom` so that concurrent
//! code in this crate can be model-checked; otherwise they are the `std` types.

#[cfg(loom)]
pub(crate) use loom::sync::Arc;
#[cfg(loom)]
pub(crate) use loom::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};

#[cfg(not(loom))]
pub(crate) use std::sync::Arc;
#[cfg(not(loom))]
pub(crate) use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
