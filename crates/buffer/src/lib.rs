// SPDX-License-Identifier: AGPL-3.0-only

//! Page pool, eviction and the logical-to-physical page map.
//!
//! Layer L1. Phase 1 builds it step by step (`docs/design/05-phase-1-decisions.md`):
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`access`] | Typed access to the contents of a page |
//! | [`change`] | The records that change pages (`docs/format/wal.md`) |
//! | [`mapping`] | From page IDs to slots: pages and records (`docs/format/mapping.md`, P1-A20) |
//! | [`page`] | The page file format: page header, verification, file header (P1-D2) |
//! | [`pool`] | The pages in memory: reading, changing, writing (P1-A19) |

#![forbid(unsafe_code)]

pub mod access;
pub mod change;
pub mod mapping;
pub mod page;
pub mod pool;
