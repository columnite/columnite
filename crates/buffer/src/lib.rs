// SPDX-License-Identifier: AGPL-3.0-only

//! Page pool, latches, eviction and the logical-to-physical page map.
//!
//! Layer L1. Phase 1 builds it step by step (`docs/design/05-phase-1-decisions.md`):
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`page`] | The page file format: page header, verification, file header (P1-D2) |

#![forbid(unsafe_code)]

pub mod page;
