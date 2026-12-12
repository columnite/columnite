// SPDX-License-Identifier: AGPL-3.0-only

//! Pages of hot rows in PAX layout: the values of a column lie together
//! (P1-A22, `docs/format/hot.md`).
//!
//! Layer L1. Everything here is a pure function of a page; tables are in
//! `columnite-storage`.

#![forbid(unsafe_code)]

pub mod page;
