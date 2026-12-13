// SPDX-License-Identifier: AGPL-3.0-only

//! SQL types, `Datum`, `Vector`, schemas and order-preserving key encoding.
//!
//! Layer L0. Phase 1 has the basic types (P1-D9); `numeric`, vectors and
//! schemas follow.
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`datum`] | Types and values |
//! | [`key`] | The encoding of index keys, compared with `memcmp` |

#![forbid(unsafe_code)]

pub mod datum;
pub mod key;

pub use datum::{DataType, Datum};
