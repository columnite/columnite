# Persistent formats

Specifications of every byte Columnite writes to disk or sends over the wire. Formats are
versioned and changed only through an ADR or an EGM-reviewed phase decision note (persistent
formats are a critical decision, see CLAUDE.md rule 1). Licensed under Apache-2.0, so other implementations can read them.

| Format | Status | Phase |
| --- | --- | --- |
| Checksums: CRC32C (Castagnoli, reflected, RFC 3720 vectors) | Implemented in `columnite_base::crc32c` | 0 |
| [WAL segments and records](wal.md) | Version 2 (provisional), implemented in `columnite_wal` | 1, 2 |
| [Page file and page header](page.md) | Version 2, implemented in `columnite_buffer::page` | 1 |
| [Manifest](manifest.md) | Version 2 (provisional), implemented in `columnite_storage::manifest` | 1, 2 |
| [Page mapping and free pages](mapping.md) | Space page version 2, others 1, implemented in `columnite_buffer::mapping` | 1 |
| [B+tree](btree.md) | Version 1, implemented in `columnite_btree::node` | 1 |
| [Index keys](key.md) | Version 1, implemented in `columnite_types::key` | 1 |
| [Hot rows](hot.md) | Version 2 (provisional), implemented in `columnite_hot::page` | 2 |
| [System root](system.md) | Version 3 (provisional), implemented in `columnite_storage::system` | 1, 2 |
| Cold column blocks | Not yet specified | 2 |
| [Catalog](catalog.md) | Version 1 (provisional), implemented in `columnite_catalog` | 2 |
| Simulation regression list (`testing/sim/regressions.txt`) | `<scenario> seed=<u64> ops=<n> rng=<RNG_VERSION>` | 0 |

The simulation's random generator is versioned (`columnite_sys::rng::RNG_VERSION`); recorded seeds
replay only with the generator version they were recorded with.
