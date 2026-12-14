# Phase 1 review, step 7 (page mapping), lens B, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-07-page-mapping.md](../phase-1/step-07-page-mapping.md), lens B
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  Independent Review: Phase 1 Step 7 — Page Mapping (Lens B)
    1. Verdict
    reject
    Two defects fall in the brief's blocking class (docs/review/phase-1/step-07-page-mapping.md:84-88):

    1. Question 5 (blocking): mapping::apply and Pool::redo accept multiple WAL records that Permit::allocate can never produce (INIT on the level-3 root node(3, 0), INIT on a non-empty Base::Image page whose byte 4 is 0, SET mapping Page ID 0 in node(1, 0), SET on
    non-mapping PageIds, and COUNTERS with zero advance or next_id > next_slot), and mutate the page buffer before returning false.
    2. Question 10 (blocking): World::compare in testing/sim/src/pages.rs checks pages/main.db length only after Store::open write-back and only against (3 + found.len()) * 16 KiB (ignoring mapping-page slots), never reads SPACE counters, and overwrites IDs via
    BTreeMap::extend; empirically, 5,000 simulator seeds (0 failed) and a_length_that_is_not_durable_is_not_trusted both miss the brief's deliberate Work::Grow bug (growth.durable = to before fsync).
    ──────
    2. Findings
    Finding 1 (blocking): mapping::apply accepts records allocate cannot produce and mutates pages before failing
    • Location: crates/buffer/src/mapping.rs:161-197, crates/buffer/src/pool.rs:1045-1068
    • Scenario: During recovery (Pool::redo), a damaged or crafted WAL contains:
        1. (RM_MAPPING, INIT) with Base::Image on node(1, 0) where image[4] == 0 (so page_type() is None) and image[32..16320] holds arbitrary pre-populated entries. Pool::redo restores image without header validation, and mapping::apply sets PageType::Mapping without
        checking or zeroing 32..16320, smuggling arbitrary unverified mapping entries into a dirty Ready frame.
        2. (RM_MAPPING, INIT) with Base::Empty on node(3, 0) (ROOT_LEVEL). Permit::allocate never emits INIT for node(3, 0) (which always exists in slot 2 from creation, crates/buffer/src/pool/mapping.rs:161-163), yet parse_node(node(3, 0)) is Some((3, 0)), wiping the
        root mapping page in redo without XX001.
        3. (RM_MAPPING, SET) with index = 0 on node(1, 0), allocating Page ID 0 (forbidden by docs/format/mapping.md:38 and rejected by crates/storage/src/verify.rs:276-290), or SET on a PageType::Mapping image whose page_id fails parse_node.
        4. (RM_MAPPING, COUNTERS) with zero advance ((1, 3) -> (1, 3)) or new_id - id > new_slot - slot ((1, 3) -> (10, 3)), violating count in 1..=MAX_NEW (crates/buffer/src/pool/mapping.rs:198-220).
        5. Any multi-entry SET that fails mid-loop (e.g. index = 1017, count = 2), or a failing COUNTERS/INIT, writes to page before returning false (crates/buffer/src/mapping.rs:171-178, crates/buffer/src/mapping.rs:186-192), leaving dirty in-memory frames partially
        mutated.
    • Evidence: Failing tests mapping::tests::apply_refuses_records_that_allocate_cannot_produce and pool::tests::mapping_redo_refuses_root_init_image_init_and_page_zero on unchanged code (exit code 101).
    • Suggested fix: Validate all preconditions before any page.put_* / set_kind call:
        • In INIT: require parse_node(id) to have level < ROOT_LEVEL, and verify the page equals an empty page (flags == 0, page_lsn == 0, owner == 0, count == 0, free == 0, u16_at(6) == PAGE_FORMAT, byte 4 == 0, and all bytes in 32..BODY.end are 0); in Pool::redo,
        reject INIT records that do not use Base::Empty.
        • In SET: require parse_node(id).is_some(), reject (level, number, index) == (1, 0, 0), and validate all i in 0..count entries before writing any entry.
        • In COUNTERS: require new_id > id (new_id - id <= MAX_NEW as u64) and new_slot - slot >= new_id - id, plus strict counters() checks.
    Finding 2 (blocking): pages simulation checker and crash test miss slots past durable file length and ID/counter anomalies
    • Location: testing/sim/src/pages.rs:190-242, testing/sim/src/pages.rs:277-285, testing/sim/src/pages.rs:328-329, crates/storage/src/store/tests.rs:147-160
    • Scenario:
        1. Allocating even 1 data page consumes 6 slots (0..=2 from creation, slot 3 for data, slots 4..=5 for level-2 and level-1 mapping pages; more across 1,018 / 1,018² boundaries). World::compare only checks len >= (3 + found.len()) * PAGE_SIZE
        (testing/sim/src/pages.rs:220), so a post-crash file truncated to 4 * 16 KiB or 5 * 16 KiB — leaving slots 4 and 5 (or slot 6 for a second data page) past EOF — is accepted.
        2. World::compare queries disk.len(PAGE_FILE) after Store::open (testing/sim/src/pages.rs:170, testing/sim/src/pages.rs:218). During Store::open, Pool::redo recreates Base::Empty/Base::Image pages in memory without reading disk (crates/buffer/src/pool.rs:1031),
        and any eviction write-back calls SimDisk::write_at, which silently extends inode.current_len (crates/sys/src/sim/disk.rs:1143) before compare checks file length.
        3. World::compare never reads SPACE (counters), so an advanced next_id gap on the last round (or once count >= MAX_PAGES, testing/sim/src/pages.rs:250) goes undetected; and World::operate checks new.first() == self.first + self.now.len() before updating self.
        now via BTreeMap::extend, so two concurrent tasks given the same ID while both see the same self.now.len() would both pass and overwrite each other's self.now entry.
    • Evidence: Injecting the brief's deliberate bug in Work::Grow (crates/buffer/src/pool.rs:871-872: setting state.growth.durable = to and waking growth.waiting before self.fsync().await) and running both cargo run -q -p columnite-sim --profile sim -- pages --from 0
    --seeds 5000 (pages: 5000 seeds from 0, 0 failed) and cargo test -p columnite-storage a_length_that (1 passed; 0 failed) produced zero failures (mutation reverted after measurement).
    • Suggested fix: Record post_crash_len of pages/main.db before Store::open; in World::compare, inspect SPACE (counters) and every mapped entry (or run verify's mapping walk) to assert next_id == self.first + found.len() as u64 and post_crash_len >= next_slot *
    PAGE_SIZE as u64; in World::operate, assert self.now.borrow_mut().insert(new_id, cells).is_none() for newly allocated IDs; enable slow_io_ppm in World::faults() and arm crash_after_io in the second opening of a_length_that_is_not_durable_is_not_trusted.
    Finding 3 (major): counters and entry accept corrupt header fields, wrong page_id, and non-zero space-page padding; mapping is omitted from fuzzing
    • Location: crates/buffer/src/mapping.rs:91-121, docs/format/mapping.md:5-22, testing/fuzz/fuzz_targets/pages.rs:86-90
    • Scenario: docs/format/mapping.md:5 requires both page types to have owner 0, flags, count and free 0, docs/format/mapping.md:15-21 requires SPACE (2^63) and bytes 48..16320 (16,272 bytes) to be zero, and docs/format/mapping.md:25-38 fixes mapping node IDs and
    forbids Page ID 0. Neither counters nor entry checks flags == 0, owner == 0, count == 0, free == 0, or page_id (SPACE / parse_node), counters never checks that bytes 48..16320 are zero (nor does PageCodec::verify or storage::verify), and entry accepts an allocated
    slot at index == 0 of node(1, 0). Additionally, testing/fuzz/fuzz_targets/pages.rs fuzzes btree, hot, and system but omits mapping.
    • Evidence: Failing test mapping::tests::counters_and_entry_enforce_mapping_md_strictly on unchanged code (exit code 101).
    • Suggested fix: Check flags == 0 && owner == 0 && count == 0 && free == 0 in both counters and entry; check page.page_id() == SPACE, id <= slot, and page.compare(48..BODY.end, &[0; BODY.end - 48]) == Ordering::Equal (or slice zero-scan) in counters; check
    parse_node(page.page_id()) (and forbid allocated (1, 0) entry 0) in entry; add RM_MAPPING to testing/fuzz/fuzz_targets/pages.rs.
    Finding 4 (major): ID/slot exhaustion returns 54000 (NoMorePages) instead of 53100, PoolError::Full docstring contradicts code, and Linux EFBIG stops the pool
    • Location: crates/buffer/src/pool/error.rs:53-57, crates/buffer/src/pool/error.rs:128-130, crates/buffer/src/pool/error.rs:147-148, crates/buffer/src/pool/mapping.rs:216-232, crates/sys/src/uring/mod.rs:570-589
    • Scenario: P1-D3 (docs/design/05-phase-1-decisions.md:123-124), P1-A14 (docs/design/05-phase-1-decisions.md:439), and P1-A16 (docs/design/05-phase-1-decisions.md:538) all specify SQLSTATE 53100 (DISK_FULL) when IDs (1,018³) or slots (2^32) run out. Instead,
    Permit::allocate returns PoolError::NoMorePages with SQLSTATE 54000 (PROGRAM_LIMIT_EXCEEDED, documented at crates/base/src/error.rs:102 as "an operation is too large"). Meanwhile, PoolError::Full's doc comment still claims "or the page file has reached its largest
    size", and on Linux fallocate hitting a filesystem or RLIMIT_FSIZE limit returns EFBIG, which uring::errno maps to SysError::Os(EFBIG) and Work::Grow (crates/buffer/src/pool.rs:878-881) treats as a fatal 58030 I/O error that permanently stops the pool and WAL.
    Finally, there was no unit test for END_SLOT exhaustion, and Permit::node calls set_body(..., *slot) at crates/buffer/src/pool/mapping.rs:289 before checking *slot < END_SLOT (wrapping *slot << 32 when *slot >= 2^32 before self.fresh catches Slot::new).
    • Evidence: Failing test pool::tests::mapping_exhaustion_sqlstate_is_53100_at_id_and_slot_limits on unchanged code (exit code 101).
    • Suggested fix: Map PoolError::NoMorePages to SqlState::DISK_FULL (53100) while keeping its distinct variant and hint ("move tables to another database", since PoolError::Full's "free space on the device" hint is wrong for permanent format exhaustion), or
    formally amend P1-D3/P1-A14/P1-A16; fix PoolError::Full's doc comment; handle libc::EFBIG in Work::Grow / uring::errno without stopping the pool; check *slot < END_SLOT before map() in Permit::node.

    Finding 5 (major): Missing or damaged SPACE / root pages are not refused with XX001 at opening
    • Location: crates/storage/src/manifests.rs:576-598, crates/storage/src/store.rs:148-203, crates/storage/src/database.rs:83-108, crates/buffer/src/pool.rs:897-916
    • Scenario:
        1. Manifests::open (check_page_file) verifies only slot 0 (0..16 KiB), and Store::open returns Ok(Store) without reading slot 1 (SPACE) or slot 2 (root) when redo has no records for them.
        2. In Database::open, once SYSTEM_ROOT (page 1) exists, Database::prepare pins SYSTEM_ROOT via root (slot 2) and never reads SPACE (slot 1), returning Ok(Database) even when slot 1 is corrupt on disk.
        3. If pages/main.db is truncated to < 48 KiB so slot 1 or slot 2 is missing (past EOF), Pool::read calls read_all (crates/sys/src/io.rs:15-19, crates/sys/src/io.rs:84-99), which turns 0-byte EOF into SysError::Io -> PoolError::Io (58030, hint "check the
        device… then restart"), instead of XX001 (DATA_CORRUPTED).
    • Evidence: Code trace across check_page_file, Store::open, Database::prepare, Pool::read, and read_all.
    • Suggested fix: Check disk.len(file) >= 3 * PAGE_SIZE as u64 in check_page_file (returning XX001 if shorter), verify both SPACE (counters) and root (PageType::Mapping) in Store::open after redo, and distinguish short-file EOF from device EIO in Pool::read.
    Finding 6 (minor): Allocation misuse hazards (silent self-deadlock, unguarded credit ordering) and O(extents) startup fallocate

    • Location: crates/buffer/src/pool/mapping.rs:197-206, crates/buffer/src/pool.rs:596-606, crates/buffer/src/pool.rs:403-409, crates/buffer/src/mapping.rs:156-158
    • Scenario: Calling permit.allocate() twice on one Permit hangs forever waiting for State::allocating instead of panicking immediately (when background tasks/timers exist, UringRuntime never reports SysError::Deadlock); Pool::with_new accepts an ordinary
    WalCredit<E> rather than a credit type produced only by credit_new, and nothing detects calling allocate while holding WalCredit (AB-BA deadlock between State::turns and WAL credit); set_body ORs unmasked u64 fields (index | count << 16 | slot << 32); and because
    Growth::durable starts at 0, the first allocation after opening a multi-hundred-GiB/TiB database runs fallocate(fd, 0, 0, to) from offset 0, walking every extent in the file under i_rwsem.
    • Evidence: Code trace of Permitted, Permit::allocate, Pool::credit_new/with_new, set_body, and Work::Grow(0, len).
    • Suggested fix: Track allocated: Cell<bool> on Permitted to panic on a second permit.allocate(), wrap credit_new's return value in a NewCredit<E> type required by with_new, debug_assert! field bounds in set_body, and note extent-walk latency of fallocate(0, to)
    for multi-TiB files.
    ──────
    3. Answers

    • Q1: no — Pool::with_new appends user changes, Writer::map's COUNTERS/INIT/SET records, and group.finish() in one synchronous WalGroup, panicking in Writer::map before finish() if any fresh page stays uninitialised and logging nothing when changed is false
    (crates/buffer/src/pool.rs:647-672, crates/buffer/src/pool.rs:1388-1400).
    • Q2: unsure — Simulator and journaled Linux filesystems keep logged slots inside durable length because Growth::durable starts at 0 and Permit::allocate awaits Work::Grow's allocate-then-fsync before logging (crates/buffer/src/pool.rs:867-872,
    crates/buffer/src/pool.rs:995, crates/buffer/src/pool/mapping.rs:233), but local_file_system accepts no-journal ext4 where fallocate over already-allocated extents within i_size leaves a previously writeback-failed inode clean, which could not be tested with dm-
    flakey here (crates/sys/src/uring/mod.rs:142-145).
    • Q3: no — Turn serialises allocate through drop(new) in with_new, Allocation declares pages and nodes before _turn so fresh frames unpin and leave State::table before Turn::drop wakes the next waiter, and unchanged Ok or pre-closure Err drops new without logging
    (crates/buffer/src/pool/mapping.rs:29-57, crates/buffer/src/pool.rs:265-275, crates/buffer/src/pool.rs:603-676).
    • Q4: no — Live execution only writes unallocated entries via map/SET and advances SPACE monotonically under Turn without ever freeing or overwriting allocated entries, so Permit::find's single-pin descent cannot read a stale slot (crates/buffer/src/pool/mapping.
    rs:150-178, crates/buffer/src/pool/mapping.rs:220-245, crates/buffer/src/pool/mapping.rs:304-314).
    • Q5: no — Exact body-length matching (0, 8, 16) is safe because WAL alignment (8) divides 24 + 16 [+ 16320] + {0, 8, 16} with zero padding, but mapping::apply accepts INIT on node(3, 0), INIT on non-empty Base::Image pages with byte 4 == 0, SET of page ID 0 or
    non-mapping PageIds, and COUNTERS with zero advance or next_id > next_slot, while mutating pages before returning false (crates/buffer/src/mapping.rs:161-197, crates/buffer/src/pool.rs:1045-1068).
    • Q6: no — Reserved entry bits, non-bit-0 flags, non-zero expected LSN, slots 1..=2, and next_id == 0 are rejected and set_body matches f8 03 02 00 fe ff ff ff, but counters ignores non-zero bytes in space-page padding 48..16320 and neither counters nor entry
    checks flags == 0, owner == 0, count == 0, free == 0, or page_id as mapping.md specifies (crates/buffer/src/mapping.rs:91-121, crates/buffer/src/mapping.rs:156-158).
    • Q7: yes — Across simultaneous leaf and level-2 boundaries with MAX_NEW (64), Permit::node deduplicates root in nodes so peak mapping pins is 6 (space + root + two level-2 + two level-1, plus at most 1 transient pin before the final two fresh nodes), Slot::MAX
    (2^32 - 1) works, and Allocation::cost matches Writer::map's records and images (crates/buffer/src/pool/mapping.rs:24, crates/buffer/src/pool/mapping.rs:74-82, crates/buffer/src/pool/mapping.rs:268-300).
    • Q8: no — Disk full returns PoolError::Full (53100) cleanly, and PoolError::Full's "free space on the device" hint would indeed be wrong for ID/slot exhaustion, but ID and slot exhaustion return PoolError::NoMorePages with SQLSTATE 54000 instead of 53100
    (contradicting P1-D3, P1-A14, P1-A16) while Full's doc comment still claims largest-file exhaustion (crates/buffer/src/pool/error.rs:53-57, crates/buffer/src/pool/error.rs:128-148, crates/buffer/src/pool/mapping.rs:216-232).
    • Q9: no — create_page_file writes and fsyncs slots 0..=2 before MANIFEST.a exists, but Manifests::open only checks slot 0, Store::open succeeds with slots 1..=2 missing or damaged, Database::open ignores a damaged slot 1 once page 1 exists, and missing slots past
    EOF fail in Pool::read/read_all as 58030 (IO_ERROR) instead of XX001 (crates/storage/src/create.rs:171-186, crates/storage/src/manifests.rs:576-598, crates/storage/src/database.rs:83-108, crates/buffer/src/pool.rs:897-916).
    • Q10: yes — World::compare checks disk.len after Store::open write-back and only against (3 + found.len()) * 16 KiB (missing mapping-page slots and passing 5,000 seeds with Work::Grow's fsync-order bug), never checks SPACE counters in compare, and uses
    BTreeMap::extend which can mask concurrent ID reuse if Turn breaks (testing/sim/src/pages.rs:190-242, testing/sim/src/pages.rs:277-329).
    • Q11: yes — Permit::create and Permit::load are pub(crate) and Permit::page refuses 0, >= 1018^3, and mapping IDs with Unmapped (XX001, appropriate for on-disk pointers), but callers can call permit.allocate twice (self-deadlocking on State::allocating) or call
    allocate while holding WalCredit (risking AB-BA deadlock) without compile-time or panic guards (crates/buffer/src/pool/mapping.rs:137-143, crates/buffer/src/pool/mapping.rs:197-206, crates/buffer/src/pool.rs:1249-1276).
    ──────
    4. Tests
    All tests were added in crates/buffer/src/mapping.rs and crates/buffer/src/pool/tests.rs and run on macOS and Linux Docker (COLUMNITE_TARGET_VOLUME=columnite-target-review-07 sh docker/test.sh ...) with the brief's command.
    1. mapping::tests::apply_refuses_records_that_allocate_cannot_produce
        • Tries: Feeds mapping::apply INIT on node(3, 0), INIT on a non-empty body with byte 4 == 0, SET of Page ID 0 on node(1, 0), SET on a non-mapping PageId, COUNTERS with next_id > next_slot and zero advance, and a failing SET(1017, 2, 3) checking for partial
        page mutation.
        • Mutation: None needed — fails on unchanged code (blocking Finding 1).
        • Output (exit code 101):
          thread 'mapping::tests::apply_refuses_records_that_allocate_cannot_produce' panicked at crates/buffer/src/mapping.rs:421:9:
          unproducible records/effects: ["INIT on level-3 root", "INIT on non-empty body", "SET of page ID 0 in leaf 0", "SET on non-mapping page ID", "COUNTERS with next_id > next_slot", "COUNTERS with zero-page advance", "failed SET mutated entry 1017"]
          test result: FAILED. 11 passed; 4 failed; 0 ignored; 0 measured; 67 filtered out; finished in 0.07s

    2. mapping::tests::counters_and_entry_enforce_mapping_md_strictly
        • Tries: Corrupts space-page zero padding at offsets 48, 4096, 16319 and flips flags, page_id, owner, count, and free on space and root to check agreement with mapping.md.
        • Mutation: None needed — fails on unchanged code (Finding 3).
        • Output (exit code 101):
          thread 'mapping::tests::counters_and_entry_enforce_mapping_md_strictly' panicked at crates/buffer/src/mapping.rs:455:9:
          accepted corrupt bytes: ["space non-zero padding at 48", "space non-zero padding at 4096", "space non-zero padding at 16319", "space bad flags", "mapping bad flags", "space bad page_id", "mapping bad page_id", "space bad owner", "mapping bad owner", "space
        bad count", "mapping bad count", "space bad free", "mapping bad free"]
      test result: FAILED. 11 passed; 4 failed; 0 ignored; 0 measured; 67 filtered out; finished in 0.07s
    3. pool::tests::mapping_redo_refuses_root_init_image_init_and_page_zero
        • Tries: Replays CRC-stamped WAL records through Pool::redo: Base::Image + INIT smuggling a pre-allocated entry into node(1, 0), Base::Empty + INIT on node(3, 0), and SET of Page ID 0 on node(1, 0), expecting XX001.
        • Mutation: None needed — fails on unchanged code (blocking Finding 1).
        • Output (exit code 101):
          thread 'pool::tests::mapping_redo_refuses_root_init_image_init_and_page_zero' panicked at crates/buffer/src/pool/tests.rs:978:9:
          redo accepted: ["forged image INIT", "level-3 root INIT", "SET of page ID 0"]
          test result: FAILED. 11 passed; 4 failed; 0 ignored; 0 measured; 67 filtered out; finished in 0.07s
    4. pool::tests::mapping_exhaustion_sqlstate_is_53100_at_id_and_slot_limits
        • Tries: Allocates and reads back Slot::MAX (2^32 - 1), then exhausts END_SLOT (2^32) and END (1,018³), verifying WAL position and reads are undisturbed and checking SQLSTATE 53100.
        • Mutation: None needed — fails on unchanged code (Finding 4).
        • Output (exit code 101):
          thread 'pool::tests::mapping_exhaustion_sqlstate_is_53100_at_id_and_slot_limits' panicked at crates/buffer/src/pool/tests.rs:1020:9:
          assertion `left == right` failed: pages/main.db has the most pages that this format allows
            left: SqlState(54000)
           right: SqlState(53100)
      test result: FAILED. 11 passed; 4 failed; 0 ignored; 0 measured; 67 filtered out; finished in 0.07s

    5. mapping::tests::apply_body_lengths_and_strict_entry_fields
        • Tries: Checks set_body against mapping.md's example bytes, feeds mapping::apply every kind and body length 0..=24, and tests every reserved entry bit, flag bit 1..16, expected-LSN byte, slots 0..=2, and out-of-range counters.
        • Unchanged run (exit code 0):
          test mapping::tests::apply_body_lengths_and_strict_entry_fields ... ok
          test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 81 filtered out; finished in 0.00s
        • Mutation (reverted): In crates/buffer/src/mapping.rs:118, changed slot >= FIRST_SLOT to slot >= 2.
        • Mutated run (exit code 101):
          thread 'mapping::tests::apply_body_lengths_and_strict_entry_fields' panicked at crates/buffer/src/mapping.rs:363:13:
          assertion `left == right` failed: slot 2 flags 1
            left: Ok(Some(Slot(2)))
           right: Err(())
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 81 filtered out; finished in 0.00s

    6. pool::tests::mapping_boundaries_max_new_pins_and_credit
        • Tries: Allocates MAX_NEW (64) pages across 1,018 - 1, 1,018² - 1, and 1,018³ - 64 (cold and warm, with begin_checkpoint() forcing full-page images) using a pool and permit of exactly MAX_NEW + ALLOCATION_PINS (70), then flushes, evicts, and reads every page
        back.
        • Unchanged run (exit code 0):
          test pool::tests::mapping_boundaries_max_new_pins_and_credit ... ok
          test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 81 filtered out; finished in 0.03s
        • Mutation (reverted): In crates/buffer/src/pool/mapping.rs:24, changed pub const ALLOCATION_PINS: usize = 6; to 5.
        • Mutated run (exit code 101):
          thread 'pool::tests::mapping_boundaries_max_new_pins_and_credit' panicked at crates/buffer/src/pool.rs:1176:9:
          more pins than the permit allows
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 81 filtered out; finished in 0.02s
    7. pool::tests::allocations_that_drop_or_abort_at_every_step
        • Tries: Drops permit.allocate(4) across 1..=16 poll steps at 1,018² - 1, drops completed Allocations, and exits with_new with Ok and Err without changes, checking !state.allocating, no leaked Fresh frames, unchanged WAL position, and exact reuse of first.
        • Unchanged run (exit code 0):
          test pool::tests::allocations_that_drop_or_abort_at_every_step ... ok
          test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 81 filtered out; finished in 0.00s
        • Mutation (reverted): In crates/buffer/src/pool.rs:272, removed self.table.remove(&frame.id); on Contents::Fresh unpin.
        • Mutated run (exit code 101):
          thread 'pool::tests::allocations_that_drop_or_abort_at_every_step' panicked at crates/buffer/src/pool/tests.rs:835:41:
          called `Result::unwrap()` on an `Err` value: Mapping(PageId(9367487224930631680))
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 81 filtered out; finished in 0.01s
    Test git diff
      diff --git a/crates/buffer/src/mapping.rs b/crates/buffer/src/mapping.rs
      index cf37550..e75e150 100644
      --- a/crates/buffer/src/mapping.rs
      +++ b/crates/buffer/src/mapping.rs
      @@ -273,4 +273,185 @@ mod tests {
                   assert_eq!(entry(Page::new(&bad), 0), Err(()));
               }
           }
      +
      +    #[test]
      +    fn apply_body_lengths_and_strict_entry_fields() {
      +        // Exact example body from `docs/format/mapping.md`.
      +        assert_eq!(
      +            set_body(1016, 2, END_SLOT - 2),
      +            [0xf8, 0x03, 0x02, 0x00, 0xfe, 0xff, 0xff, 0xff]
      +        );
      +
      +        let codec = PageCodec::new([2; 16]);
      +        let pages = initial(&codec, 1);
      +        let (space, root) = pages.split_at(PAGE_SIZE);
      +        let mut empty_leaf = vec![0; PAGE_SIZE];
      +        let _ = PageMut::empty(&mut empty_leaf, node(1, 0)).unwrap();
      +
      +        // Every body length 0..=24 (including 8-byte WAL padding multiples) is
      +        // refused unless it matches one of the three record forms.
      +        for kind in [0, COUNTERS, INIT, SET, 4, 5, u8::MAX] {
      +            for len in 0..=24 {
      +                let zeros = vec![0u8; len];
      +                assert!(
      +                    !change(kind, &zeros, &mut space.to_vec()),
      +                    "space accepted kind {kind} len {len}"
      +                );
      +                assert!(
      +                    !change(kind, &zeros, &mut root.to_vec()),
      +                    "root accepted kind {kind} len {len}"
      +                );
      +                let ok_empty = kind == INIT && len == 0;
      +                assert_eq!(
      +                    change(kind, &zeros, &mut empty_leaf.clone()),
      +                    ok_empty,
      +                    "empty leaf kind {kind} len {len}"
      +                );
      +            }
      +        }
      +        for len in (0..=24).filter(|&n| n != 16) {
      +            let mut body = counters_body(2, 4).to_vec();
      +            body.resize(len, 0);
      +            assert!(!change(COUNTERS, &body, &mut space.to_vec()), "len {len}");
      +        }
      +        for len in (0..=24).filter(|&n| n != 8) {
      +            let mut body = set_body(1, 1, 3).to_vec();
      +            body.resize(len, 0);
      +            assert!(!change(SET, &body, &mut root.to_vec()), "len {len}");
      +        }
      +
      +        // Strict `counters` ranges.
      +        for bad_id in [0, END + 1, u64::MAX] {
      +            let mut bad = space.to_vec();
      +            bad[32..40].copy_from_slice(&bad_id.to_le_bytes());
      +            assert_eq!(counters(Page::new(&bad)), None, "id {bad_id}");
      +        }
      +        for bad_slot in [0, 1, 2, END_SLOT + 1, u64::MAX] {
      +            let mut bad = space.to_vec();
      +            bad[40..48].copy_from_slice(&bad_slot.to_le_bytes());
      +            assert_eq!(counters(Page::new(&bad)), None, "slot {bad_slot}");
      +        }
      +
      +        // Strict `entry` bits: 16 reserved bits, 15 non-allocated flag bits
      +        // (including bit 15), 8 expected-LSN bytes, and slots 0..=2.
      +        let mut mapped = root.to_vec();
      +        assert!(change(SET, &set_body(1, 1, 3), &mut mapped));
      +        for base in [root, &mapped[..]] {
      +            let at = 32 + 16;
      +            for bit in 0..16 {
      +                let mut bad = base.to_vec();
      +                let prev = u16::from_le_bytes([bad[at + 4], bad[at + 5]]);
      +                bad[at + 4..at + 6].copy_from_slice(&(prev | 1 << bit).to_le_bytes());
      +                assert_eq!(entry(Page::new(&bad), 1), Err(()), "reserved bit {bit}");
      +            }
      +            for bit in 1..16 {
      +                let mut bad = base.to_vec();
      +                let prev = u16::from_le_bytes([bad[at + 6], bad[at + 7]]);
      +                bad[at + 6..at + 8].copy_from_slice(&(prev | 1 << bit).to_le_bytes());
      +                assert_eq!(entry(Page::new(&bad), 1), Err(()), "flag bit {bit}");
      +            }
      +            for byte in 0..8 {
      +                let mut bad = base.to_vec();
      +                bad[at + 8 + byte] = 1;
      +                assert_eq!(entry(Page::new(&bad), 1), Err(()), "lsn byte {byte}");
      +            }
      +        }
      +        for (slot, flags) in [(0u32, ALLOCATED), (1, 0), (1, ALLOCATED), (2, 0), (2, ALLOCATED), (3, 0)] {
      +            let mut bad = root.to_vec();
      +            bad[32..36].copy_from_slice(&slot.to_le_bytes());
      +            bad[38..40].copy_from_slice(&flags.to_le_bytes());
      +            assert_eq!(entry(Page::new(&bad), 0), Err(()), "slot {slot} flags {flags}");
      +        }
      +    }
      +
      +    #[test]
      +    fn apply_refuses_records_that_allocate_cannot_produce() {
      +        let codec = PageCodec::new([4; 16]);
      +        let pages = initial(&codec, 1);
      +        let (space, root) = pages.split_at(PAGE_SIZE);
      +        let mut accepted = Vec::new();
      +
      +        // 1. `allocate` never emits `INIT` for the level-3 root in slot 2.
      +        let mut empty_root = vec![0; PAGE_SIZE];
      +        let _ = PageMut::empty(&mut empty_root, node(ROOT_LEVEL, 0)).unwrap();
      +        if change(INIT, &[], &mut empty_root) {
      +            accepted.push("INIT on level-3 root");
      +        }
      +
      +        // 2. `INIT` requires an empty page (all zero except format and page ID),
      +        // not merely byte 4 == 0 with pre-populated entries in the body.
      +        let mut forged_empty = vec![0; PAGE_SIZE];
      +        let _ = PageMut::empty(&mut forged_empty, node(1, 0)).unwrap();
      +        forged_empty[32..40].copy_from_slice(&(0x03u64 | u64::from(ALLOCATED) << 48).to_le_bytes());
      +        if change(INIT, &[], &mut forged_empty) {
      +            accepted.push("INIT on non-empty body");
      +        }
      +
      +        // 3. Page ID 0 (entry 0 of leaf 0) is never allocated (`mapping.md`).
      +        let mut leaf_zero = vec![0; PAGE_SIZE];
      +        let _ = PageMut::empty(&mut leaf_zero, node(1, 0)).unwrap();
      +        assert!(change(INIT, &[], &mut leaf_zero));
      +        if change(SET, &set_body(0, 1, FIRST_SLOT), &mut leaf_zero) {
      +            accepted.push("SET of page ID 0 in leaf 0");
      +        }
      +
      +        // 4. `SET` on a page whose ID is not a mapping node ID must be refused.
      +        let mut non_mapping = vec![0; PAGE_SIZE];
      +        PageHeader::new(PageType::Mapping, PageId::new(7), Owner::SYSTEM)
      +            .write_to(&mut non_mapping);
      +        if change(SET, &set_body(1, 1, FIRST_SLOT), &mut non_mapping) {
      +            accepted.push("SET on non-mapping page ID");
      +        }
      +
      +        // 5. `allocate` always consumes at least 1 page and at least as many slots as IDs.
      +        if change(COUNTERS, &counters_body(10, FIRST_SLOT), &mut space.to_vec()) {
      +            accepted.push("COUNTERS with next_id > next_slot");
      +        }
      +        if change(COUNTERS, &counters_body(1, FIRST_SLOT), &mut space.to_vec()) {
      +            accepted.push("COUNTERS with zero-page advance");
      +        }
      +
      +        // 6. A rejected `apply` must not partially mutate the page in place.
      +        let mut untouched = root.to_vec();
      +        assert!(!change(SET, &set_body(1017, 2, FIRST_SLOT), &mut untouched));
      +        if untouched != root {
      +            accepted.push("failed SET mutated entry 1017");
      +        }
      +
      +        assert!(accepted.is_empty(), "unproducible records/effects: {accepted:?}");
      +    }
      +
      +    #[test]
      +    fn counters_and_entry_enforce_mapping_md_strictly() {
      +        let codec = PageCodec::new([5; 16]);
      +        let pages = initial(&codec, 1);
      +        let (space, root) = pages.split_at(PAGE_SIZE);
      +        let mut accepted = Vec::new();
      +
      +        // `docs/format/mapping.md`: space page bytes 48..16320 (16,272 bytes) are zero.
      +        for at in [48, 4096, crate::page::BODY.end - 1] {
      +            let mut bad = space.to_vec();
      +            bad[at] = 1;
      +            if counters(Page::new(&bad)).is_some() {
      +                accepted.push(format!("space non-zero padding at {at}"));
      +            }
      +        }
      +
      +        // `docs/format/mapping.md`: both pages have owner 0, flags, count and free 0,
      +        // and fixed/valid mapping page IDs.
      +        for (at, field) in [(5, "flags"), (16, "page_id"), (24, "owner"), (28, "count"), (30, "free")] {
      +            let mut bad_space = space.to_vec();
      +            bad_space[at] ^= 1;
      +            if counters(Page::new(&bad_space)).is_some() {
      +                accepted.push(format!("space bad {field}"));
      +            }
      +            let mut bad_root = root.to_vec();
      +            bad_root[at] ^= 1;
      +            if entry(Page::new(&bad_root), 0).is_ok() {
      +                accepted.push(format!("mapping bad {field}"));
      +            }
      +        }
      +
      +        assert!(accepted.is_empty(), "accepted corrupt bytes: {accepted:?}");
      +    }
       }
      diff --git a/crates/buffer/src/pool/tests.rs b/crates/buffer/src/pool/tests.rs
      index 4cdfa16..f787c43 100644
      --- a/crates/buffer/src/pool/tests.rs
      +++ b/crates/buffer/src/pool/tests.rs
      @@ -755,3 +755,283 @@ fn redo_refuses_a_page_without_an_image() {
               }
           });
       }
      +
      +/// Across leaf, level-2 and end-of-range boundaries, `MAX_NEW` pages fit in
      +/// `MAX_NEW + ALLOCATION_PINS` pins and `Allocation::cost` covers every
      +/// mapping record and full-page image.
      +#[test]
      +fn mapping_boundaries_max_new_pins_and_credit() {
      +    use crate::mapping::{END, FANOUT, SPACE, node};
      +    let max_pins = MAX_NEW + ALLOCATION_PINS;
      +    for first in [FANOUT - 1, FANOUT * FANOUT - 1, END - MAX_NEW as u64] {
      +        for warm in [false, true] {
      +            if warm && first + MAX_NEW as u64 == END {
      +                continue;
      +            }
      +            let start_id = if warm { first - 1 } else { first };
      +            run(first ^ u64::from(warm), move |e| async move {
      +                let (pool, wal) = start_at(&e, max_pins, unlimited(), start_id).await;
      +                if warm {
      +                    assert_eq!(grow(&pool, 1).await, Ok(start_id));
      +                    pool.flush_before(pool.begin_checkpoint()).await.unwrap();
      +                }
      +                let _ = pool.begin_checkpoint();
      +                let permit = pool.permit(max_pins).await.unwrap();
      +                let new = permit.allocate(MAX_NEW).await.unwrap();
      +                assert_eq!((new.first().get(), new.len()), (first, MAX_NEW));
      +                let user_bytes = MAX_NEW * 2 * change_len(8).unwrap();
      +                let credit = pool.credit_new(user_bytes, 0, &new).await.unwrap();
      +                let done = pool
      +                    .with_new(&[], new, credit, |w| {
      +                        for i in 0..MAX_NEW {
      +                            w.init(i, 9, 1, &[]);
      +                            w.change(i, 9, 2, &(first + i as u64).to_le_bytes());
      +                        }
      +                        Ok::<_, ()>(())
      +                    })
      +                    .unwrap();
      +                assert!(done.unwrap().1.is_some());
      +                drop(permit);
      +
      +                pool.flush_before(pool.begin_checkpoint()).await.unwrap();
      +                let evict = pool.permit(max_pins).await.unwrap();
      +                drop(evict);
      +                for id in first..first + MAX_NEW as u64 {
      +                    assert_eq!(mapped(&pool, id).await, Ok(id));
      +                }
      +                for unmapped in [0, start_id - 1, END, SPACE.get(), node(1, 0).get()] {
      +                    assert_eq!(
      +                        mapped(&pool, unmapped).await,
      +                        Err(PoolError::Unmapped(PageId::new(unmapped)))
      +                    );
      +                }
      +                close(pool, wal).await;
      +            });
      +        }
      +    }
      +}
      +
      +/// Dropping `allocate` at any poll step, dropping a completed `Allocation`, or
      +/// leaving `with_new` without a change releases every fresh frame before the
      +/// turn ends and reuses the exact same first ID.
      +#[test]
      +fn allocations_that_drop_or_abort_at_every_step() {
      +    use crate::mapping::FANOUT;
      +    let first = FANOUT * FANOUT - 1;
      +    run(7, move |e| async move {
      +        let (pool, wal) = start_at(&e, 20, unlimited(), first).await;
      +        for max_polls in 1..=16 {
      +            let permit = pool.permit(4 + ALLOCATION_PINS).await.unwrap();
      +            {
      +                let mut fut = Box::pin(permit.allocate(4));
      +                let mut done = None;
      +                for _ in 0..max_polls {
      +                    let step = poll_fn(|cx| match fut.as_mut().poll(cx) {
      +                        Poll::Ready(res) => Poll::Ready(Some(res)),
      +                        Poll::Pending => Poll::Ready(None),
      +                    })
      +                    .await;
      +                    if let Some(res) = step {
      +                        done = Some(res.unwrap());
      +                        break;
      +                    }
      +                    e.sleep(Duration::from_micros(5)).await;
      +                }
      +                if let Some(alloc) = done {
      +                    assert_eq!(alloc.first().get(), first);
      +                }
      +            }
      +            drop(permit);
      +            pool.with(|state| {
      +                assert!(!state.allocating, "turn leaked after {max_polls} polls");
      +                assert!(
      +                    state.frames.iter().all(|f| f.contents != Contents::Fresh),
      +                    "fresh frame leaked after {max_polls} polls"
      +                );
      +            });
      +        }
      +
      +        // Completed `Allocation` passed to `with_new` that returns `Ok` or `Err`
      +        // without changing any page must log nothing and free the IDs.
      +        let before = wal.insert_position();
      +        for abort in [false, true] {
      +            let permit = pool.permit(2 + ALLOCATION_PINS).await.unwrap();
      +            let new = permit.allocate(2).await.unwrap();
      +            assert_eq!(new.first().get(), first);
      +            let credit = pool.credit_new(200, 0, &new).await.unwrap();
      +            let res = pool
      +                .with_new(&[], new, credit, |_| {
      +                    if abort { Err("restart") } else { Ok(42) }
      +                })
      +                .unwrap();
      +            if abort {
      +                assert_eq!(res, Err("restart"));
      +            } else {
      +                assert_eq!(res, Ok((42, None)));
      +            }
      +            assert_eq!(wal.insert_position(), before);
      +        }
      +
      +        assert_eq!(grow(&pool, 4).await, Ok(first));
      +        for id in first..first + 4 {
      +            assert_eq!(mapped(&pool, id).await, Ok(id));
      +        }
      +        close(pool, wal).await;
      +    });
      +}
      +
      +/// Redo must refuse mapping records that `allocate` can never produce with
      +/// `XX001`: `INIT` carrying an image with pre-populated entries, `INIT` on the
      +/// level-3 root, and `SET` of page ID 0.
      +#[test]
      +fn mapping_redo_refuses_root_init_image_init_and_page_zero() {
      +    use crate::mapping::{INIT, RM_MAPPING, ROOT_LEVEL, SET, node, root_slot, set_body};
      +    use columnite_wal::record::{Record, Seed, stamp};
      +    run(11, |e| async move {
      +        let geometry = Geometry::new(128 << 10).unwrap();
      +        let log = LogId {
      +            cluster_id: [3; 16],
      +            timeline: 1,
      +            geometry,
      +        };
      +        let seed = Seed::new(&log);
      +        let mut at = geometry.segment_start(1).unwrap();
      +        let end = Lsn::new(at.get() + (1 << 20));
      +        let file = e.disk().create(FILE).await.unwrap();
      +        let pages = crate::mapping::initial(&PageCodec::new([3; 16]), 1);
      +        let buf = AlignedBuf::from_slice(&pages);
      +        write_all(e.disk(), &|| Ok(file), &|e| e, PAGE_SIZE as u64, buf)
      +            .await
      +            .0
      +            .unwrap();
      +        let config = Config {
      +            file,
      +            codec: PageCodec::new([3; 16]),
      +            budget: unlimited(),
      +            max_frames: 8,
      +            grow_by: 4 * PAGE_SIZE as u64,
      +            apply,
      +        };
      +        let pool = Pool::start(&e, config, at, end);
      +        let permit = pool.permit(2).await.unwrap();
      +
      +        let make_record = |id: PageId, slot: Slot, base: Base<'_>, kind: u8, body: &[u8], lsn: Lsn| {
      +            let images = matches!(base, Base::Image(_));
      +            let encoded = encode(id, slot, base, body);
      +            let mut bytes = Vec::new();
      +            header(RM_MAPPING, kind, images)
      +                .append_to(&encoded, &mut bytes)
      +                .unwrap();
      +            stamp(seed, &mut bytes, lsn, 0, lsn);
      +            bytes
      +        };
      +
      +        let mut accepted = Vec::new();
      +
      +        // 1. `INIT` with a full-page image (`image[4] == 0`) smuggling a
      +        // pre-allocated entry into `node(1, 0)`.
      +        let mut forged = vec![0u8; IMAGE];
      +        forged[6..8].copy_from_slice(&1u16.to_le_bytes());
      +        forged[16..24].copy_from_slice(&node(1, 0).get().to_le_bytes());
      +        forged[32..40].copy_from_slice(&(0x63u64 | 1 << 48).to_le_bytes());
      +        let raw = make_record(node(1, 0), Slot::new(5).unwrap(), Base::Image(&forged), INIT, &[], at);
      +        let record = Record::decode(seed, &raw, at).unwrap();
      +        at = record.end();
      +        if !pool
      +            .redo(&permit, &record)
      +            .await
      +            .is_err_and(|err| err.sqlstate() == SqlState::DATA_CORRUPTED)
      +        {
      +            accepted.push("forged image INIT");
      +        }
      +
      +        // 2. `INIT` on the level-3 root in slot 2 (`allocate` never creates it).
      +        let raw = make_record(node(ROOT_LEVEL, 0), root_slot(), Base::Empty, INIT, &[], at);
      +        let record = Record::decode(seed, &raw, at).unwrap();
      +        at = record.end();
      +        if !pool
      +            .redo(&permit, &record)
      +            .await
      +            .is_err_and(|err| err.sqlstate() == SqlState::DATA_CORRUPTED)
      +        {
      +            accepted.push("level-3 root INIT");
      +        }
      +
      +        // 3. `SET` mapping entry 0 of leaf 0 (page ID 0).
      +        let raw = make_record(node(1, 0), Slot::new(5).unwrap(), Base::Empty, INIT, &[], at);
      +        let init_leaf = Record::decode(seed, &raw, at).unwrap();
      +        at = init_leaf.end();
      +        let _ = pool.redo(&permit, &init_leaf).await;
      +        let raw = make_record(node(1, 0), Slot::new(5).unwrap(), Base::Page, SET, &set_body(0, 1, 7), at);
      +        let set_zero = Record::decode(seed, &raw, at).unwrap();
      +        if !pool
      +            .redo(&permit, &set_zero)
      +            .await
      +            .is_err_and(|err| err.sqlstate() == SqlState::DATA_CORRUPTED)
      +        {
      +            accepted.push("SET of page ID 0");
      +        }
      +
      +        drop(permit);
      +        let _ = pool.close().await;
      +        e.disk().close(file).await.unwrap();
      +        assert!(accepted.is_empty(), "redo accepted: {accepted:?}");
      +    });
      +}
      +
      +/// Exhausting either the 1,018^3 page IDs or the 2^32 slots leaves existing
      +/// pages readable, logs nothing, and reports SQLSTATE `53100` (P1-D3, P1-A14,
      +/// P1-A16).
      +#[test]
      +fn mapping_exhaustion_sqlstate_is_53100_at_id_and_slot_limits() {
      +    use crate::mapping::{END, END_SLOT, SPACE};
      +    run(13, |e| async move {
      +        let (pool, wal) = start_at(&e, 20, unlimited(), 1).await;
      +        assert_eq!(grow(&pool, 1).await, Ok(1));
      +
      +        // Advance `next_slot` to `END_SLOT - 1` (`Slot::MAX`) while leaf 0 exists.
      +        let permit = pool.permit(1).await.unwrap();
      +        let space = permit.try_pin(SPACE).unwrap();
      +        pool.with(|state| {
      +            let buf = state.frames[space.frame].buf.as_mut().unwrap();
      +            buf[40..48].copy_from_slice(&(END_SLOT - 1).to_le_bytes());
      +        });
      +        drop((space, permit));
      +
      +        let before = wal.insert_position();
      +        let too_many = grow(&pool, 2).await.unwrap_err();
      +        assert_eq!(wal.insert_position(), before);
      +        assert_eq!(mapped(&pool, 1).await, Ok(1));
      +
      +        // The very last valid slot (`2^32 - 1`) can still be allocated and read.
      +        assert_eq!(grow(&pool, 1).await, Ok(2));
      +        pool.flush_before(pool.begin_checkpoint()).await.unwrap();
      +        let evict = pool.permit(20).await.unwrap();
      +        drop(evict);
      +        assert_eq!(mapped(&pool, 2).await, Ok(2));
      +
      +        let before = wal.insert_position();
      +        let slot_exhausted = grow(&pool, 1).await.unwrap_err();
      +        assert_eq!(wal.insert_position(), before);
      +        assert_eq!(mapped(&pool, 1).await, Ok(1));
      +        assert_eq!(mapped(&pool, 2).await, Ok(2));
      +        close(pool, wal).await;
      +
      +        assert_eq!(too_many.sqlstate(), SqlState::DISK_FULL, "{too_many}");
      +        assert_eq!(
      +            slot_exhausted.sqlstate(),
      +            SqlState::DISK_FULL,
      +            "{slot_exhausted}"
      +        );
      +    });
      +    run(14, |e| async move {
      +        let (pool, wal) = start_at(&e, 20, unlimited(), END).await;
      +        let id_exhausted = grow(&pool, 1).await.unwrap_err();
      +        close(pool, wal).await;
      +        assert_eq!(
      +            id_exhausted.sqlstate(),
      +            SqlState::DISK_FULL,
      +            "{id_exhausted}"
      +        );
      +    });
      +}
    ──────
    5. Limits

    • Linux kernel fallocate + failed-fsync recovery (Question 2): I could not inject transient block-device EIO (dm-flakey) followed by power-loss simulation on real ext4, xfs, and btrfs mounts inside the unprivileged Docker container (docker/test.sh), nor inspect
    the host kernel's exact fs/ext4 source tree, so Question 2 is marked unsure regarding non-journaled ext4 (^has_journal) and transient writeback errors.
    • Real 64 TiB physical allocation: Slot::MAX (2^32 - 1) and END_SLOT (2^32) were exercised end-to-end against Pool<SimEnv> (sparse SimDisk), not on a physical 64 TiB Linux filesystem (ext4 with 4 KiB blocks caps files at 16 TiB with EFBIG).
    • Rule 1 confirmation: Confirmed. Before and while writing these findings, I read only the brief (docs/review/phase-1/step-07-page-mapping.md), the documents it names (docs/review/s4-review-prompt.md, docs/design/05-phase-1-decisions.md, docs/format/mapping.md,
    docs/format/wal.md), and the codebase; I did not read docs/review/reports/, docs/review/audits/, commit messages, or historical git diffs (git log, git show), and made no fixes or commits to the code under review.

  ─────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
````

## Disposition

The review read `192deb5`. Review 7A had reported most of the same defects, and they were fixed on `phase1-close` before
this round (`0d9e24b`, `503cee0`). Each finding was checked against the current code with the reviewer's tests and, for F2,
with the reviewer's mutation. P1-A20 records the outcome.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 records an allocation cannot produce, and changes before a refusal | Already fixed by review 7A: `mapping::apply` checks a whole record before it changes anything (root `init`, a page that is not empty, page ID 0, a page that is not a mapping page, counters that do not advance or advance the slots less than the IDs), and any redo error stops the pool. The reviewer's tests pass. | `0d9e24b` (7A) |
| F2 the pages checker misses a length that is not durable; counters; IDs given out twice | The length and counters check was already added by review 7A (`Permit::counters`). With the reviewer's mutation (the length marked durable before the fsync), the scenario `pages` now fails 5 of 3,000 seeds. Fixed: the model refuses a new page whose ID it already holds. Not done: slow I/O in that scenario's faults and a crash in the second opening of the store test; the length check does not depend on them. | `503cee0` (7A), `ca14066` |
| F3 header fields, page ID and padding not checked; no fuzz target for the mapping | Flags, owner, count and free (review 11A) and the space page's padding (review 7A) were already checked. Fixed: the space page must carry its own ID, a mapping page an ID of a mapping page; this was the only part of the reviewer's test that still failed. Not done: a fuzz target, since the mapping's records have three fixed lengths and are checked whole by unit tests over every kind and length. | `ca14066` |
| F4 exhaustion is 54000; EFBIG stops the pool; a slot checked after it is planned | 53100 and the doc of `Full` were already fixed by review 7A. Fixed: `EFBIG` becomes `SysError::TooLarge`, and a growth that the file system refuses ends in `PoolError::NoMorePages` (53100) while the pool goes on; an allocation checks the slots before it plans the mapping's entries. | `0d9e24b` (7A), `ca14066` |
| F5 a missing or damaged space page or root at opening | Already fixed by review 7A: a slot past the end of the file is damage (XX001) in `Pool::read`, and the first use refuses a damaged page. | `0d9e24b` (7A) |
| F6 misuse: a second allocation, the credit order, unmasked fields, the first growth | Fixed: a second allocation while the permit's first one lives panics. Not done: a credit type that only `credit_new` makes (a credit too small for the mapping's records panics when they are appended); a `debug_assert!` in `set_body`, since tests build invalid records with it and the slots are now checked before; starting the durable length at the file's length, since that length is not durable after a kill, and the walk over the extents is to be measured first (P4). | `ca14066` |

The reviewer's seven tests are kept (`7b60ce2`). Adapted: one renamed, as review 7A has a test of that name;
`Pool::start` takes the geometry; the counters are set in memory through `Permit::load`, since `try_pin` no longer returns a
mapping page; the redo test gives each case a pool of its own, since a refused record stops the pool and the later cases
would otherwise pass on the first error, and it requires the leaf's start to apply. On `ba21d5f`, before this round, all
passed but the page ID part of the header test (F3); accepting an `init` of the root makes the redo test fail.
`ca14066` adds tests of the file that is too large, the second allocation, the page IDs and the model's refusal of a
duplicate; removing the handling of `TooLarge` or the guard makes them fail.
