# Review brief: Phase 1 step 11, `columnitectl check`, the scenario `storage` and the measurement tools

Step 11 of the order of work in `docs/design/05-phase-1-decisions.md` adds the tools that judge the
storage engine before the gate. `columnitectl check <DIR>` opens a stopped database with the engine
itself, on an overlay that reads the real files and keeps every write in memory, takes a checkpoint
there, closes it, and then reads every page from its slot without the pool (`storage::verify`).
`storage::check` walks the system root, every tree and every page of rows. The scenario `storage` is
the scenario `table` on a disk that also flips bits, loses writes and puts them elsewhere, judged by
the fault oracle. `columnite-bench` loads, verifies and measures a table on `uring`. The fuzz target
`pages` runs record programs on one page. `dump-page` shows the common header of a page whose type
format is newer. P1-A23 governs; it makes P1-D12 more precise and replaces the bare tree of P1-D13 by
a table. P1-D12, P1-D13, P1-A24 (no links below the data directory), the last row of the order of
work, and in P1-A13 "`check` diagnoses a failed checksum by its seed fingerprint (step 11)" apply
too. Reviewers get the [prompt](../s4-review-prompt.md) with this brief and one lens below.

## Scope

- Design: `docs/design/05-phase-1-decisions.md`, P1-A23 (all of it), P1-D12, P1-D13, P1-A24, the
  step 11 item of P1-A13, and step 11 of "Order of work".
- Specification: `docs/format/page.md`, `docs/format/mapping.md`, `docs/format/hot.md` and
  `docs/format/system.md`, as far as `verify` and `check` enforce them.
- Code: `crates/storage/src/check.rs`; `crates/storage/src/verify.rs`; `tools/columnitectl/src/check.rs`
  and `tools/columnitectl/src/check/overlay.rs`; in `tools/columnitectl/src/lib.rs`, `dump_page` and
  `run_check` (exit codes); `testing/bench/engine/src/lib.rs` and `testing/bench/engine/src/main.rs`;
  `testing/fuzz/fuzz_targets/pages.rs`.
- Tests: `crates/storage/src/verify/tests.rs`; `tools/columnitectl/src/check/tests.rs`
  (`good_databases`, `damaged_databases`, `what_cannot_be_checked`, `the_overlay_is_a_disk`); the
  `dump_page` tests in `tools/columnitectl/src/lib.rs` (`newer_file_with_cluster_id_is_not_interpreted_silently`
  and the one that follows it); the tests in `testing/bench/engine/src/lib.rs`.
- Checker: `testing/sim/src/oracle.rs` (`expect`, `file_class`, `StateCheck`) and the silent path of
  `testing/sim/src/table.rs` (`Params::silent`, `World::faults`, `World::explain`, the end of `round`
  that calls `verify`). What they accept is a claim of the author too.
- Used: `crates/btree/src/check.rs`; `crates/storage/src/database.rs` (`Database::open`, `prepare`);
  `crates/buffer/src/mapping.rs` (`counters`, `entry`, `node`); `crates/sys/src/sim/disk.rs` for the
  faults (`bit_rot_in`, `lost_write_ppm`, `dropped_write_ppm`, `misdirected_write_ppm`, `injected`).

Out of scope: the tree, the pages of rows and the table themselves (steps 8 and 10); the mapping's
allocation (step 7); recovery (step 6); the gate report and the long runs, which come after these
reviews.

## Questions

1. Does `check` change nothing in the directory, on every path? The overlay reads files with
   `std::fs` and keeps writes, creations, renames, removals and `set_len` in memory. Is there any
   path, also an error or a panic, on which the engine writes, creates or removes a real file? Is the
   lock the same `flock` on the directory that the server takes (`crates/sys/src/uring/fd.rs`), so
   that a running server and a check exclude each other?
2. Does `check` judge the state that the server would recover? It uses the engine's
   `Database::open`, then a checkpoint and `close` in the overlay, then `verify` with the log end
   after the checkpoint. Can `prepare` (which creates the system root in a new database) or the
   checkpoint hide damage that the server would meet, or report damage that the server would not?
   Is the manifest copy the tool shows (`manifest()`, newest by sequence) always the one the engine
   used?
3. Is the overlay a faithful `Disk`? Compare it with `SimDisk` for: reads past the end and inside a
   partial last block, `set_len` down and up again, a file that is removed while open, a rename over
   an existing name, `allocate`, and the accounting of `used` (blocks of a removed file are never
   subtracted). Can the 4 GiB limit be hit by a checkpoint that recycles segments, although recovery
   changed little? Does the walk in `OverlayEnv::new` refuse every link and special file, and can a
   link be swapped in between `symlink_metadata` and `File::open`?
4. Does `verify` find every contradiction it claims: header and cluster ID, the counters of the
   space page, every mapping entry below and none above the counters, every slot and every page ID
   used exactly once, every checksum, `page_lsn` not above the log end, and all that `check` finds?
   Is "nothing refers to it" right for every page ID from 1 to the next ID, also after an operation
   that allocated a page and then failed (P1-A23: "nothing of Phase 1 may leave one")?
5. Does `storage::check` prove that every index has exactly one entry per live row and nothing else,
   that the row ID tree's keys are the bases of their pages without gaps, and that each page is seen
   once? It cannot check that an entry's key matches its row or that a unique index has no duplicate
   key, because the page file has no schema. Is that limit stated wherever a user reads the result?
   Is its memory bounded by the number of rows, even for a damaged page that claims a huge row ID?
6. Are faults reported as P1-A23 says? First fault ends the check; exit 0 good, 1 cannot be checked,
   2 usage, 3 damaged; one unusable manifest copy is a note, not a fault. Does every `XX001` from the
   engine's opening become exit 3 and every I/O error exit 1? Does the text name the file, the page
   and the slot? P1-A13 promised that `check` diagnoses a failed checksum by its seed fingerprint
   (another database, another slot); does `verify` or `dump-page` do that, or only say that it could
   be either?
7. Does the fault oracle match P1-D12 and P1-A23? In `expect`, a bit flip in the page file allows a
   refusal and keeps the exact check; any other fault of the page file sets `Skip`; any fault of the
   log sets `AnyPrefix`. `injected()` is never cleared, so a fault in round 0 relaxes the checks of
   every later round of that seed. In `explain`, under `Skip` any wrong answer is accepted and ends
   the seed. How many seeds of `storage` are then checked exactly, and could a real bug of step 10 hide
   in the rest?
8. After bit rot in the page file alone, must every answer still be right and must the error name a
   slot whose bits were flipped? Follow `explain`: it accepts a refusal if the message contains
   `slot N` and `checksum` for some flipped sector, or starts with the page file's name for slot 0.
   Could a refusal for a different, real defect pass that test because a bit was flipped elsewhere
   in the same seed?
9. Does the fuzz target reach what it claims? It applies records of all three resource managers to one
   page, with byte overwrites that keep the checksum valid, then reads everything. Does it ever build
   a node with entries and fences of the full lengths, a page of rows with all twelve types, or a
   system root with 16 indexes? Would it find a page for which `problem` says nothing but a later read
   panics?
10. Do the measurements measure what P1-D13 and P1-A23 name? `load` inserts in key order through
    `Table::insert` with one unique index and confirms every 10,000th row; `verify` scans and looks up
    through the index; `commit` lets clients wait for durability; `empty` reports process memory.
    Are errors in the checkpoint task or a client reported, or can a run end "ok" with fewer rows?
    Is the one-billion-key gate check (count, checksum, random lookups) fully covered by `verify`?
11. Does `dump-page` show the common header of a page whose type format is newer, as the order of work
    asks, without claiming that the page is good? Does it handle the new page types 3, 4, 5 and 7, a
    truncated slot and a page of another database with the right status line?

**Blocking:** a "no" to the first question of 1 or to the second (the lock); a "no" to the first
question of 2; a contradiction in 4 or 5 that `verify` or `check` claims to find and misses; a
damaged database that exits 0 in 6; for 7 and 8, a violation of P1-D12 that the scenario `storage` is
meant to find and accepts; a fault in the overlay in 3 that lets `check` pass a database the server
would refuse, or the reverse.

## How to try to break it

- Tests go in `crates/storage/src/verify/tests.rs` (see `closed`, `read` and `write`, which damage a
  slot of a closed database), in `tools/columnitectl/src/check/tests.rs` (see `database(crash)` and
  `the_overlay_is_a_disk`), or in the `tests` modules of `testing/sim/src/table.rs` and
  `testing/sim/src/oracle.rs`.
- Commands: `cargo test -p columnite-storage verify` (2 tests, under a second);
  `cargo test -p columnitectl check` (8 tests, about 2 seconds); `cargo test -p columnite-sim
  oracle::` (8 tests); `cargo test -p columnite-sim table::` (includes `damage_is_noticed`, the
  `storage` scenario on 150 seeds; about 35 seconds in debug); `cargo test -p columnite-bench` (about
  15 seconds); many random runs: `cargo run -q -p columnite-sim --profile sim -- storage --from 0
  --seeds 10000` (about 30 seconds on 10 cores after the build). The fuzz target needs nightly:
  `cd testing/fuzz && cargo +nightly fuzz run --fuzz-dir . pages -- -max_total_time=60`. Linux:
  `sh docker/test.sh cargo nextest run -p columnite-storage -p columnitectl -p columnite-sim
  -p columnite-bench`; `columnite-bench` itself runs only on Linux.
- Ideas:
  - A deliberate bug: in `verify::walk`, drop the test "nothing refers to it", or in `storage::check`,
    compare `found.entries` with `live.len` only when the index is not empty. A test should fail; if
    none does, that is a finding for questions 4 and 5.
  - Run `check` on a copy of a directory after a crash while watching the real files (`stat`, a
    checksum of every file before and after, `fs_usage` or `strace -e trace=file`); then run it while
    a server holds the lock.
  - Remove a large WAL segment through the overlay in a loop and watch `used`; build a directory whose
    recovery changes little but whose checkpoint recycles many segments.
  - Count, over 10,000 seeds of `storage`, how many rounds run with `StateCheck::Exact`, `AnyPrefix`
    and `Skip` (add a counter to `Coverage`). Then add a one-line bug to `Table::update` and see
    whether `storage` finds it as often as `table`.
  - Flip one bit in a mapping page and one in a page of rows of a closed database and check the exit
    code, the slot in the message, and that the other page is not blamed.

## Lenses

**Lens A, durability and correctness of the judgement.** Questions 1 to 5, 7 and 8: the tool changes
nothing, judges the state the server would recover, finds every contradiction it claims, and the
scenario `storage` holds the engine to P1-D12.

**Lens B, tools, errors, interface, security and performance.** Questions 3, 5, 6 and 9 to 11: the
overlay as a disk, links and the lock, exit codes and messages, memory bounds, the fuzz target, the
benchmark tool and `dump-page`.
