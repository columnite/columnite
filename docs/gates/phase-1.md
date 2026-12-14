# Phase 1 gate report

- **Status:** open. Five of the seven gate items are met at `7e6d803`: the state the four broad reviews of
  ADR 0021 left, and one fix that the gate run found. The billion-key load and the empty engine's memory on the measurement rig (ADR 0018) need a
  round on the rig; the empty engine is measured on Linux in Docker meanwhile.
- **Date:** 2026-12-14
- **Scope and decisions:** [Phase 1 decisions](../design/05-phase-1-decisions.md) (P1-D1–P1-D14, amendments
  P1-A1–P1-A29), [ADR 0021](../adr/0021-reviews-per-milestone.md) (reviews per milestone)

The engine is frozen at `55edbfc` plus the fixes of the four broad reviews and of the gate run; `7e6d803` is the
last commit of the engine, and the runs below use it unless they name `77b57de`, which differs only in the text of
one error. A later change of the engine or of a format repeats them (Closing Phase 1). Evidence comes
from two environments, with Rust 1.98.1:

- **macOS arm64** (the development machine, 10 cores), with the `sim` backend.
- **Linux arm64 in Docker** (`sh docker/test.sh`; kernel 7.0, ext4 named volume, Columnite seccomp profile), with
  both backends.

## Exit gate

| # | Gate item | Status | Evidence |
| --- | --- | --- | --- |
| 1 | Simulation: across ten million seeds, no acknowledged write is lost and no unacknowledged write appears partially; one million at this gate (P1-A29) | **Met** | `storage --seeds 1000000` at `7e6d803`: 0 failed (32 minutes on 10 cores). Each seed runs several rounds of opening, recovery, five tasks writing at once, checkpoints and a crash at a random I/O, with torn, lost, dropped, misdirected and stray writes, bit rot, a full disk and I/O errors, and compares every opening with a model of what was acknowledged. The first run, at `77b57de`, failed 3 seeds; see *Found by the gate run*. |
| 2 | Every injected bit corruption is caught by a checksum; no silent corruption | **Met** | The gate run of item 1 flips bits in the page file in one round in three, and in any file in one round in nine: every answer must still be right, and a refusal must name a slot in which a bit was flipped (`names_slot`). Without that rule a refusal anywhere would be excused; with it, the scenario's own tests show that a wrong slot is not (`explain_rejects_wrong_slot_substring_on_bit_rot`). `wal` judges bit rot in the log exactly, 10,000 seeds. Page reads also check the format of every page that passes its checksum (broad review B1). |
| 3 | Full page images repair every torn page during recovery | **Met** | Torn writes are injected in every round of `storage` (60 % of sectors with several versions at a crash) and of `pages`, which checks the page file against a model after every crash; both pass 10,000 seeds at `7e6d803`, and `storage` the million of item 1. The image rule of the log is checked exactly in debug builds (P1-A19). |
| 4 | The B+tree was loaded with one billion keys and verified; concurrent search and insert are clean in the simulator | **Part met** | Concurrent search and insert: `table` and `storage` run 5 tasks that insert, update, delete, scan and look up at once, with checkpoints between them, and `tree` runs 5 tasks on the same few keys of one tree; all pass 10,000 seeds, `storage` a million. The billion-key load needs the rig's large VM (ADR 0018); `columnite-bench load` and `verify` are ready for it (verify: a full scan against the count and the values, `columnitectl check`, and random lookups on a cold pool with their page misses). |
| 5 | Modules containing `unsafe` are clean under Miri | **Met** | No Phase 1 crate has `unsafe` (all `forbid(unsafe_code)`). The modules that have it, run again at `77b57de`: `columnite-sys` `buf` and `task` (13 tests) and `columnite-crc32c` (10 tests, the software path) clean with `-Zmiri-strict-provenance` on macOS; the `uring` test `kernel_pointers_survive_moves_into_the_slab` clean under Stacked and Tree Borrows on Linux in Docker (nightly 2026-12-13), since `uring` changed in Phase 1. |
| 6 | The empty engine's memory use was measured and compared with the 50 MB target | **Part met** | `columnite-bench empty` on Linux arm64 in Docker with `uring`, 64 MiB segments, a 16 MiB log buffer and a 1 GiB pool, three runs: resident 6.2 MiB (6,316–6,320 KiB), at most 7.1 MiB (7,160–7,312 KiB) for the whole process, against 50 MB. The rig's metric (cgroup memory, ADR 0018) is still to come. The budget counts more than is resident (P1-D13): the log reserves its buffers and credit at opening without touching their pages. |
| 7 | Documentation of the four persistent formats is under `docs/format/` | **Met** | Version 1 of the [WAL](../format/wal.md), the [page file](../format/page.md), the [manifest](../format/manifest.md) and, inside the page file, the [mapping](../format/mapping.md), [B+tree](../format/btree.md), [index keys](../format/key.md), [hot rows](../format/hot.md) and [system root](../format/system.md), each with what a reader must refuse. |

## Test and coverage figures

| Run | Tests | Line coverage |
| --- | --- | --- |
| macOS, `cargo xtask ci` | 787 passed | 96.86 % |
| Linux arm64, `sh docker/test.sh`, all code | 857 passed | 96.90 % |

Both at `7e6d803`.

Seeds at `7e6d803` (10 cores):

| Scenario | Seeds | Failed |
| --- | --- | --- |
| `storage` (the gate scenario) | 1,000,000 | 0 |
| `pages`, `tree`, `table`, `wal`, `manifest`, `crash-durability` | 10,000 each | 0 |

Other evidence:

- **Found by the gate run.** At `77b57de`, 3 of the million seeds failed (336969, 561628, 659261): a stray write
  landed on slot 0, the opening refused the database as damaged, as it should, but its error read
  `pages/main.db: page was never written (all zero)` and named no slot, so the oracle could not tie it to the hit.
  Bit rot cannot zero a header; only the stray write of broad review A2 can, and it did so in 3 seeds of a million,
  none of ten thousand. Since `7e6d803` the opening and `verify` say `the file header (slot 0)`; the seeds are in
  the regression list.
- **Fuzzing**, five minutes per target on macOS at `77b57de`, no failure: `config_parser` 12.5 million runs,
  `key` 53.5 million, `manifest` 8.7 million, `page_decode` 7.1 million, `pages` 0.51 million, `wal_scan`
  0.31 million.
- **Mutation checks**: each rule added by the broad reviews was removed in turn, and a test failed each time
  (the review records in `docs/review/reports/`).
- **Growth after a failed fsync** (P1-A22, review 7A; `sh docker/growth-test.sh`, kernel 7.0, device-mapper
  `error` in place of `flakey`, which the kernel lacks; three runs, the same each time). A file of 1 MiB is
  durable; while the device refuses writes it grows to 4 MiB and is synced; the device works again and the growth
  is repeated and synced; then the power fails:

  | File system | Growth while failing | Growth again | Length after the power loss |
  | --- | --- | --- | --- |
  | ext4 | fsync: EIO | fallocate: read-only file system | 1 MiB |
  | ext4 `^has_journal` | fsync: EIO | ok | 4 MiB |
  | xfs | fsync: EIO | EIO (shut down) | 1 MiB |

  Journaled file systems stop after a failed write, so the engine gets an error and nothing it believes durable is
  lost. Without a journal the repeated growth made the length durable: the failure that review 7A read in the kernel
  did not occur. The requirement of a journaled file system stays, since one kernel is not all of them.

## Reviews

All 22 step reviews and the four broad reviews of ADR 0021 are done and recorded in
[docs/review/reports/](../review/reports/README.md), each with what was done with every finding. No review is open
(ADR 0021 rule 5).

| Broad review | Verdict | Fixes |
| --- | --- | --- |
| Lens A, part 1: the running engine | reject | `a19ae1b` |
| Lens B, part 1: security and errors | reject | `3039673` |
| Lens A, part 2: opening, redo, checking, simulator | reject | `8250c78` |
| Lens B, part 2: performance, resources, measurement | approve with findings | `054194d` |

## Before the gate can close

1. **Ten million seeds** of every gate scenario run once all phases are done, before the first release (P1-A29);
   the million of item 1 is done.
2. **A round on the rig** (ADR 0018, about 8 hours, under $10): the billion-key load and verification (item 4) and
   the empty engine with the rig's metric (item 6). It needs the maintainer's approval.
3. **Merge** of pull requests #23–#29 into `main`, and a green `pr` and `nightly` run there.
