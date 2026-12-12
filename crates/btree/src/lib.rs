// SPDX-License-Identifier: AGPL-3.0-only

//! B+tree over the page pool (P1-A21).
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`node`] | One page of a tree and the records that change it (`docs/format/btree.md`) |
//! | [`tree`] | Finding, changing and splitting |
//! | [`check`] | Checks a whole tree |

#![forbid(unsafe_code)]

pub mod check;
pub mod node;
pub mod tree;
