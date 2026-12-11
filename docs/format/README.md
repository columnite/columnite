# Persistent formats

Specifications of every byte Columnite writes to disk or sends over the wire. Formats are
versioned and changed only through an ADR (persistent formats are a critical decision,
see CLAUDE.md rule 1). Licensed under Apache-2.0, so other implementations can read them.

| Format | Status | Phase |
| --- | --- | --- |
| Checksums: CRC32C (Castagnoli, reflected, RFC 3720 vectors) | Implemented in `columnite_base::crc32c` | 0 |
| WAL segment and record layout | Not yet specified | 1 |
| Page layout (PAX hot pages) | Not yet specified | 1 |
| Cold column blocks | Not yet specified | 2 |
| Catalog | Not yet specified | 2 |
| Simulation regression list (`testing/sim/regressions.txt`) | `<scenario> seed=<u64> ops=<n> rng=<RNG_VERSION>` | 0 |

The simulation's random generator is versioned (`columnite_sys::rng::RNG_VERSION`); recorded seeds
replay only with the generator version they were recorded with.
