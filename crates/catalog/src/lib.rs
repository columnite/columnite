// SPDX-License-Identifier: AGPL-3.0-only

//! The catalog: names and definitions of tables, columns and indexes, and
//! DDL in transactions (`docs/design/06-phase-2-decisions.md`, P2-A9).
//!
//! Layer L1, above storage, which knows tables and indexes only by their IDs.
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`definition`] | What a table, a column and an index are |
//! | [`error`] | Why something was refused |
//! | [`catalog`] | The open catalog: lookups and DDL |
//! | `rows` | The rows of its own tables (`docs/format/catalog.md`) |

#![forbid(unsafe_code)]

pub mod catalog;
pub mod definition;
pub mod error;
mod rows;

pub use catalog::Catalog;
pub use definition::{ColumnDef, IndexDef, NewColumn, NewIndex, NewTable, SchemaId, TableDef};
pub use error::CatalogError;
