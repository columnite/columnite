# Review brief: Phase 1 step 7, page mapping with high-water allocation

Step 7 of the order of work in `docs/design/05-phase-1-decisions.md` maps logical page IDs to
slots of `pages/main.db`. A three-level radix tree of mapping pages holds the slots. A space page
in slot 1 holds the next page ID and the next slot (the high-water mark). Allocation gives out
consecutive IDs and consecutive slots, one operation at a time. It grows and fsyncs the file before
anything is logged, and logs the mapping's own records in the group that initialises the new pages.
Nothing is ever freed (P1-A6). P1-A20 governs. It replaces P1-D3 where they differ and moves the
counters out of the checkpoint record (P1-D6, P1-A14, P1-A18). P1-A14 (slot range, `53100` on
exhaustion) and P1-A7 (the reserved expected-LSN field) apply too. Reviewers get the
[prompt](../s4-review-prompt.md) with this brief and one lens below.

## Scope

- Design: `docs/design/05-phase-1-decisions.md`, P1-A20 (all of it, including "For later steps"),
  P1-D3, P1-A6, P1-A7, and the "Duty for step 7" in P1-A19, Frames.
- Specification: `docs/format/mapping.md`; `docs/format/wal.md`, Page records.
- Code: `crates/buffer/src/mapping.rs` (IDs of mapping pages, `counters`, `entry`, `initial`,
  `apply`); `crates/buffer/src/pool/mapping.rs` (`Permit::page`, `find`, `allocate`, `node`, `map`,
  `Pool::credit_new`, `reserve`); in `crates/buffer/src/pool.rs`, `Pool::with_new`, `Writer::map`
  and the `Work::Grow` branch of `run_writer`; `crates/storage/src/create.rs`, the function that
  writes the page file with `mapping::initial`.
- Tests: the `tests` module of `mapping.rs`; in `crates/buffer/src/pool/tests.rs`
  `pages_are_mapped_on_all_levels`, `the_last_page_ids`, `growing_on_a_full_disk`,
  `allocations_that_are_given_up`, `a_mapping_that_contradicts_itself`,
  `a_new_page_that_is_forgotten`; in `crates/storage/src/store/tests.rs`
  `a_length_that_is_not_durable_is_not_trusted`.
- Checker: `testing/sim/src/pages.rs`. Its first page ID is drawn near the ends of the mapping's
  pages (`first` in `run_counted`, `start_at`), and checker rule 3 demands IDs without gaps.
- Used: `crates/buffer/src/page.rs` (`Slot` range, seal and verify), `crates/sys/src/sim/disk.rs`
  (`allocate`, `capacity`, what a crash does to a file's length).

Out of scope: the pool's frames, write-back and images (step 5); recovery and checkpoints
(step 6); the first allocation of the system root in `Database::prepare` (steps 6 and 10); `check`
and `verify`, which walk the mapping (step 11).

## Questions

1. Can an entry exist without its page, or a page without its entry, after any crash or kill?
   Follow `allocate` and `with_new`: the counters, `SET` and `INIT` records of the mapping and the
   `init` records of the new pages must be in one group. Can `with_new` log a change without
   initialising every new page, or initialise them without the mapping records?
2. Is every slot that the log mentions inside the durable length of the file, also after a power
   loss? Check `Growth::durable` (0 at each opening), `reserve`, `Work::Grow` (`allocate`, then
   fsync) and the order against `credit_new` and `with_new`. Is the assumption of P1-A20 sound on
   Linux: that after a failed fsync in the last run, `allocate` over a range that the file system
   already reports as allocated, followed by fsync, makes the length durable? Could `fallocate`
   on blocks that are already there be a no-op that leaves the inode clean?
3. Can two operations get the same ID or the same slot? The turn (`State::allocating`, `turns`)
   is held from `allocate` until `with_new` returns or the `Allocation` is dropped. Check the
   field order of `Allocation` (fresh pages must vanish before `_turn` ends), a closure that
   returns `Ok` without a change, and an `Err` from `with_new` before the closure runs.
4. Can a reader find a slot that is wrong? `find` starts at the lowest mapping page in memory and
   drops each pin before it loads the next. This is safe only because entries never change in
   Phase 1. Is there any path that changes an entry, or that maps a page to a slot that holds
   another page?
5. Does `mapping::apply` refuse every record that `allocate` cannot produce, in redo as `XX001`
   and live as a panic: counters that fall or leave their range, `SET` over an allocated entry,
   past entry 1,017 or past slot 2^32 − 1, a `SET` with count 0, `INIT` of a page that is not
   empty or whose ID is not a mapping ID? It matches on the exact body length. Is that safe given
   that redo may append up to 7 zero bytes of padding (`change.rs`, `Change::body`)?
6. Are `counters` and `entry` strict? Any set bit in the 16 reserved bits, a flag other than bit 0,
   a non-zero expected LSN, slot 1 or 2 in an entry, or a next ID of 0 must be corruption. Does
   `mapping.md` agree with the code byte for byte, including the example body?
7. At the ends: IDs near 1,018, 1,018² and 1,018³ (a run that crosses a leaf and a level-2
   boundary), the last slot 2^32 − 1, and `MAX_NEW` pages at once. Is `ALLOCATION_PINS` (6) enough
   for the worst case of new and existing mapping pages, and is the credit of `Allocation::cost`
   enough (an image for each existing mapping page and the space page)?
8. Exhaustion: when IDs or slots run out, or the disk is full, does the operation fail with
   `53100`, change nothing, and leave the database usable for reads and for later allocations
   once space is freed? The hint of `PoolError::Full` says "free space on the device". Is that
   right when the mapping's ID range or the 2^32 slots are used up?
9. Creation: are slots 0 to 2 written and fsynced before the manifest exists, and is an opening
   that finds the space page or the root missing or damaged refused with `XX001`?
10. Can the checker miss a violation of questions 1 to 3? `World::compare` accepts `Unmapped`
    pages of lost operations and checks the file length only as `(3 + pages) × 16 KiB`. Would it
    notice a gap or a reuse of IDs, a page mapped to a slot past the durable length, or a mapping
    page lost in a crash?
11. Interface: can a caller allocate twice in one operation (P1-A20: it would wait for itself),
    take the turn while holding credit, or create or load a page by slot from outside the crate?
    Does `Permit::page` refuse IDs 0, ≥ 1,018³ and mapping IDs with `Unmapped`, and is `XX001`
    right for an ID that was simply never allocated?

**Blocking:** a "yes" to 1 (first question) or 3; a "no" to 2 (first question); a "yes" to the
second question of 4 (a path that changes an entry or maps a slot to another page); a record
accepted in 5 that `allocate` cannot produce; for 10, a violation that the checker is meant to find
and accepts. If the assumption in 2 is false on Linux, that blocks too, unless the design is
amended.

## How to try to break it

- Tests go in the `tests` module of `crates/buffer/src/mapping.rs` (pure functions) or in
  `crates/buffer/src/pool/tests.rs` (allocation through a pool; see `start_at` there, which
  starts the IDs at any value).
- Commands: `cargo test -p columnite-buffer -- mapping pages_are_mapped the_last_page_ids
  growing_on allocations_that a_new_page_that` (8 tests, under a second);
  `cargo test -p columnite-storage a_length_that`; many random runs:
  `cargo run -q -p columnite-sim --profile sim -- pages --from 0 --seeds 100000` (about three
  minutes after the build). Linux: `sh docker/test.sh cargo nextest run -p columnite-buffer
  -p columnite-storage`.
- Ideas:
  - A deliberate bug: in `Work::Grow`, set `growth.durable = to` before the fsync instead of after
    it, or start `Growth::durable` at the length that the file system reports. A crash test should
    find a slot beyond the end of the file.
  - Allocate across every boundary: start IDs at 1,018 − 1, 1,018² − 1 and 1,018³ − 64 and
    allocate `MAX_NEW` pages. Count pins and credit used against the reserved amounts.
  - Kill the process between `allocate` and fsync of a growth, then crash again after the next
    opening has allocated. Look at the file length and the slots in the log.
  - Feed `mapping::apply` every body length from 0 to 24 and every flag value. Check that
    nothing but the three forms of `mapping.md` is accepted.
  - Drop an `Allocation` at every await point of `allocate` and check that the next allocation
    gets the same first ID.

## Lenses

**Lens A, durability and correctness.** Questions 1 to 5 and 7 to 9: entries and pages together,
durable file length, unique IDs and slots, strict records, edges and exhaustion, creation.

**Lens B, checker, errors, interface, security and performance.** Questions 5, 6, 8, 10 and 11:
what the tests and the `pages` checker miss, parsing of untrusted page bytes, error texts and
hints, misuse of the allocation interface, agreement between `mapping.md` and the code.
