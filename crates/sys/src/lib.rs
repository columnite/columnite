// SPDX-License-Identifier: AGPL-3.0-only

//! Operating system boundary of Columnite (layer L0).
//!
//! This is the only crate allowed to make system calls or read clocks and
//! randomness from the environment (rule M2). The engine sees the world
//! through the [`Env`] trait and its [`Disk`] and [`Net`] interfaces, with two
//! backends:
//!
//! * [`sim`] — deterministic simulation: one seed controls scheduling, time,
//!   I/O outcomes, faults and crashes. Runs everywhere.
//! * `uring` — production backend on Linux with `io_uring` and `O_DIRECT`
//!   (only compiled on Linux, decision K2).
//!
//! Design decisions are recorded in `docs/design/04-phase-0-decisions.md`.

// The OS boundary may use the APIs that rule M2 bans elsewhere.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

pub mod buf;
#[cfg(test)]
mod contract;
mod env;
mod error;
pub mod io;
mod path;
pub mod rng;
pub mod sim;
mod task;
pub mod time;
#[cfg(target_os = "linux")]
pub mod uring;

pub use env::{Disk, Env, FileId, Listener, Net, Stream};
pub use error::{Result, SysError};
pub use task::JoinHandle;
