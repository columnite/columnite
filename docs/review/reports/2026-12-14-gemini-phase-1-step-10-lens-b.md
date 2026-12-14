# Phase 1 review, step 10 (hot row page, system root, row ID tree, indexes and the table), lens B, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-10-rows-and-tables.md](../phase-1/step-10-rows-and-tables.md), lens B
- **Verdict:** reject. Most findings repeat those of lens A, fixed before on `phase1-close`. All
  were checked; what was done with each is under [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
   Phase 1 Step 10 Independent Review — Lens B

    1. Verdict
    reject — Four blocking defects were confirmed with failing tests on the unchanged code (Questions 6, 7/2, and 11), alongside five non-blocking defects in format validation, schema checking, error hints, and overflow safety.
    ──────
    2. Findings
    F1 (Blocking — Q7, Q2): Damaged HotPage bytes accepted by HotPage::open panic table.rs inside Writer::change after logging
    • Location: crates/storage/src/table.rs:408, crates/storage/src/table.rs:640-650, crates/storage/src/table.rs:738-748, crates/hot/src/page.rs:191-207, crates/buffer/src/pool.rs:1413-1424.
    • Scenario: An untrusted or damaged HotPage (even with a valid slot CRC32C) has an exaggerated GARBAGE header (<= END - heap, e.g. 1000 when actual dead heap bytes are 0 and gap = 106). Database::open and Database::table (find_end) succeed because Table::read only
    calls HotPage::open, never HotPage::problem. When Table::insert or Table::update needs 500 variable bytes (106 < 500 <= 1106), place/update schedules COMPACT + INSERT/UPDATE. Inside Pool::with_write, Writer::record appends COMPACT (reclaiming 0 bytes) and then
    appends INSERT to the WAL before calling hot::apply, which returns false (at < floor) and panics on assert!(apply(...)) (panic = "abort" in Cargo.toml:81). The same panic triggers during COMPACT if any sibling slot has a state byte outside 0..=2 or a bad reference,
    if overlapping live references expand past floor during COMPACT, or during UPDATE if two columns overlap in the directory.
    • Evidence: Test database::tests::damaged_garbage_field_returns_damaged_without_panicking fails on unchanged code with panicked at crates/buffer/src/pool.rs:1418:9: change 3/2 does not fit to PageId(3).
    • Suggested fix: Check hot.problem().is_none() before modifying a hot page (or in Table::read / HotPage::open once problem also rejects overlapping references per F5), returning Err(TableError::Damaged(page_id)) before with_write.
    F2 (Blocking — Q7): Unchecked base + slot addition overflows u64 and panics table.rs on damaged pages that pass both HotPage::open and HotPage::problem

    • Location: crates/storage/src/table.rs:511, crates/storage/src/table.rs:518, crates/storage/src/table.rs:767, crates/storage/src/table.rs:795, crates/hot/src/page.rs:191-207, crates/hot/src/page.rs:432-478.
    • Scenario: Both [profile.dev] and [profile.release] enable overflow-checks = true (Cargo.toml:78-82). Neither HotPage::open, HotPage::problem, nor hot::init checks base >= 1 or base.checked_add(capacity). A page (and row ID tree key) with base = u64::MAX and
    count = 2 passes HotPage::open, HotPage::problem() == None, and Table::find_end, then panics with attempt to add with overflow on table.scan(RowId::MAX) (table.rs:511, 518) and table.insert (table.rs:767, 795).
    • Evidence: Test database::tests::damaged_base_max_returns_damaged_without_overflow_panic fails on unchanged code at crates/storage/src/table.rs:511:47: attempt to add with overflow.
    • Suggested fix: Require base >= 1 and base.checked_add(u64::from(capacity)).is_some() in HotPage::open and hot::init, and use checked_add in table.rs.

    F3 (Blocking — Q6): system::apply(INIT) and hot::apply(INIT) accept impossible WAL records and leave unopenable pages
    • Location: crates/storage/src/system.rs:160-170, crates/hot/src/page.rs:626-638, crates/buffer/src/pool.rs:1045-1064.
    • Scenario:
        1. system::apply(INIT) checks only !change.body.is_empty() || page.as_page().page_type().is_some() and writes PageType::SystemRoot, NEXT_TABLE, NEXT_INDEX, and free = 64 without zeroing count, flags, or BODY. On a page whose type byte is 0 (or unassigned 6, 8.
        .=255, where page_type() is None) and count = 1 — reachable in redo via a Base::Image record that database.rs:102 never produces — system::apply returns true and leaves a SystemRoot page with count = 1, free = 64 that System::read refuses (None).
        2. hot::init checks only page.as_page().count() != 0, ignoring page_type() and owner. Applied in redo to an empty SystemRoot (count == 0), empty BTreeLeaf (count == 0), or Mapping page (count == 0), hot::apply(INIT) returns true and overwrites the page into a
        HotRow page that System::read / Node::open refuses to open.
    • Evidence: Tests system::tests::init_over_non_empty_untyped_page_leaves_openable_root_or_refuses and page::tests::hot_init_refuses_non_hot_page_zero_columns_and_base_overflow fail on unchanged code.
    • Suggested fix: In system::apply(INIT), verify the page is a clean empty page (all header/body fields zero except format = 1 and page_id = SYSTEM_ROOT) and clear flags, count, and BODY. In hot::init, require either a clean empty page or a valid HotRow page of the
    same owner with count == 0, plus (1..=MAX_COLUMNS).contains(&count) and base >= 1 with base.checked_add(capacity as u64).is_some().
    F4 (Blocking — Q11): testing/sim/src/table.rs accepts reused acknowledged RowIds across crashes, unconfirmed 23505 refusals, and zeroed negative-read / index-scan LSNs

    • Location: testing/sim/src/table.rs:381-394, testing/sim/src/table.rs:443-455, testing/sim/src/table.rs:503-528, testing/sim/src/table.rs:576-609, testing/sim/src/table.rs:687-688.
    • Scenario:
        1. Row ID reuse across a crash (Q5): World::compare resets self.highest to found.keys().next_back() (table.rs:687-688), where found comes from table.scan and holds only live rows. When the highest acknowledged row(s) are deleted before a crash, self.highest
        moves backwards after recovery, allowing already-acknowledged RowIds to be issued again without triggering World::new_id.
        2. Unconfirmed Unique refusals (Q3, Q4): Removing self.confirm(...) from Table::refuse (crates/storage/src/table.rs:726) passes 1,000/1,000 sim::table seeds: check_unique never checks wal.durable(), compare forgets prior refusals across crashes, and
        World::update (table.rs:526, _ => Ok(())) accepts bogus Unique errors when old is None.
        3. Missing LSN checks (Q4): operate skips check_lsn when get returns None (table.rs:451), delete returns false (table.rs:443), or update returns None (table.rs:504), and scan_index (table.rs:598-606) never inspects answer.lsn() or calls confirm. Zeroing lsn in
        both Table::get (None branch) and Table::scan_index passes 1,000/1,000 sim::table seeds.
    • Evidence: Test table::tests::checker_rejects_reused_deleted_row_id_after_crash fails on unchanged code; two 1,000-seed --profile sim mutation runs exit 0 (0 failed).
    • Suggested fix: Track base_highest across every Some(_) entry in the recovered prefix since[..recovered_len] (never lowering it on deletes); record confirmed Unique refusals' required durability LSNs; call check_lsn on get -> None, delete -> false, update -> None,
    deleted scan slots, and scan_index, and confirm scans.
    F5 (Major — Q7): System::read and HotPage::problem accept format-1 violations (system.md, hot.md)
    • Location: crates/storage/src/system.rs:59-145, crates/hot/src/page.rs:432-478.
    • Scenario:
        • System::read does not check that bytes 40..64 (or end..16320), page.owner(), and page.flags() are zero (docs/format/system.md:8-15), and Roots::decode / System::add accept root PageIds of 0, 1 (SYSTEM_ROOT), >= mapping::END, or duplicates (also accepted by
        system::apply(ADD)).
        • HotPage::problem checks live + garbage == END - heap without checking that live variable slices are disjoint (hot.md:45), so two live rows referencing the same (16315, 5) slice with heap = 16310, garbage = 0 pass problem() == None and an in-place UPDATE of
        one corrupts the other. problem also misses capacity == 0 (hot.md:20), page.flags() != 0 (hot.md:13), alignment-padding / unused-slot / null-value array zeros (hot.md:30-31, 43), and base == 0.
    • Evidence: Tests system::tests::system_read_and_add_refuse_reserved_bytes_and_zero_root and page::tests::problem_rejects_overlapping_references_and_base_overflow fail on unchanged code.
    • Suggested fix: Check owner == 0, flags == 0, zero bytes in 40..64 and end..BODY.end, and distinct valid non-zero/non-system root PageIds in System::read/Roots::decode; in HotPage::problem, sort and check disjointness of non-empty live variable ranges, check
    capacity >= 1 and flags == 0, and check all unused bitmap/array/padding/null-slot bytes are zero.
    F6 (Major — Q6): hot::apply accepts duplicate columns in UPDATE, non-zero unused null-bitmap bits in INSERT, and mutates page before failing halfway
    • Location: crates/hot/src/page.rs:717-752, crates/hot/src/page.rs:766-805.
    • Scenario: Table::update panics if a column is named twice (crates/storage/src/table.rs:614), and insert_body leaves trailing bits columns..columns.next_multiple_of(8) zero (crates/hot/src/page.rs:539), yet hot::update accepts repeated columns and hot::insert
    ignores trailing bits in null_bits instead of rejecting them as XX001 in redo. Both functions also write header/column bytes to page before finishing validation, leaving a half-mutated page when returning false (safe in Store::open only because redo closes the
    pool immediately on error).
    • Evidence: Test page::tests::hot_apply_refuses_duplicate_update_columns_and_unused_null_bits fails on unchanged code.
    • Suggested fix: Validate the entire INSERT/UPDATE body (including a 256-bit seen-column bitset in update and null_bits trailing-bit mask in insert, plus total heap growth against floor and body.end()) before mutating page.
    F7 (Medium — Q10): Misleading TableError::Limits message/hint, ignored HotPage::schema_version() on reopen, and unvalidated index-schema key bounds
    • Location: crates/storage/src/table.rs:74-88, crates/storage/src/table.rs:168, crates/storage/src/table.rs:208-210, crates/storage/src/table.rs:370-376, crates/storage/src/database.rs:63-65.
    • Scenario:
        1. Database::open checks config.log_buffer < MIN_LOG_BUFFER || config.max_frames < MAX_PINS (never memory_limit). When max_frames < 43 is the cause, Display says "log_buffer or memory_limit is too small" (naming two innocent settings), while hint() says
        "log_buffer needs 1 MiB at least, and max_frames room for the pins of a change" (exposing internal struct field max_frames without stating 43, and blaming log_buffer).
        2. While cached in Database::tables, db.table(id, schema) rejects a mismatched schema.version (crates/storage/src/database.rs:195), but after reopen Table::find_end checks only columns and ignores hot.schema_version() (dead code outside unit tests). Also,
        wrong IndexSchema on reopen causes update/delete to misreport caller error as TableError::Damaged (XX001 at crates/storage/src/table.rs:884).
        3. Schema::check does not check that an index's minimum encoded key + 8 fits in MAX_KEY (2040), allowing create_table to persist unusable tables, and From<TreeError> (crates/storage/src/table.rs:233) drops TreeError::TooLong's hint.
    • Evidence: Test database::tests::reopening_rejects_wrong_schema_version fails on unchanged code (left: None, right: Some(Schema)).
    • Suggested fix: Distinguish log_buffer vs max_frames (stating 43 frames) in TableError::Limits; compare hot.schema_version() == t.schema.version in find_end; check minimum encoded index key length in Schema::check.
    F8 (Minor — Q8): Arithmetic overflow panic in pub fn hot::capacity on large average or first

    • Location: crates/hot/src/page.rs:158, crates/hot/src/page.rs:169.
    • Scenario: Layout::new(columns, rows).end + first.max(rows * average) evaluates rows = 8160 with unchecked * and +. Passing large inputs (e.g. average = usize::MAX / 2 or first = usize::MAX) panics with overflow instead of returning None.
    • Evidence: Test page::tests::capacity_does_not_overflow_on_large_inputs panics at crates/hot/src/page.rs:158:73: attempt to multiply with overflow.
    • Suggested fix: Use rows.saturating_mul(average) and .saturating_add(...).
    F9 (Minor — Q11): Gaps in multi-table concurrency, non-empty index values, and IEEE-754 float bit tests

    • Location: testing/sim/src/table.rs:603, testing/sim/src/table.rs:613, crates/storage/src/check.rs:141, crates/storage/src/database/tests.rs:162.
    • Scenario: sim::table creates only one table per seed (many_tables in database/tests.rs:514 is sequential without crashes/reopens); neither check.rs:141 nor sim::table:603 checks value.is_empty() on index entries (hot.md:72); and Datum's PartialEq equates -0.0 ==
    0.0, so float sign/NaN bit preservation (hot.md:37) is never asserted via .to_bits().
    • Suggested fix: Exercise 2–3 tables concurrently in sim::table, assert value.is_empty() in check.rs and scan_index, and assert float bit patterns with to_bits().
    ──────
    3. Answers

    Q1: yes — insert, update (in-place/compact and move), and delete commit all hot and index records in one Pool::with_write atomic WAL group, while preceding splits and add_page commit complete groups whose empty last page find_end rediscovers via floor(RowId::MAX)
    and place/add_page reuses or re-initialises in place at the same base without row-ID gaps (crates/storage/src/table.rs:363-380, 738-754, 785-830, 876-912; crates/storage/src/store.rs:267-281).
    Q2: yes — on undamaged pages written through Table, t.turns, cached Table instances, Schema::value, duplicate-column assertion, and place/add_page prevent any logged record from failing apply (crates/storage/src/table.rs:561-588, 611-669, 738-811), but on a
    damaged page accepted by HotPage::open (e.g. exaggerated GARBAGE or a bad sibling slot), Table::read never calls HotPage::problem, so commit logs COMPACT/INSERT/UPDATE and panics at Writer::record when hot::apply returns false (crates/storage/src/table.rs:408,
    899-901; crates/buffer/src/pool.rs:1418).
    Q3: no — under t.turns (held from before conflict until commit logs the group), prefix-free key encoding with Tree::ceiling and starts_with detects duplicates, keys with any null column are excluded matching SQL UNIQUE, moved rows with before == after keep
    uniqueness by atomically replacing old||id with after||new_id under the turn, and refuse awaits confirm before returning 23505 (crates/storage/src/table.rs:572-588, 632-664, 706-728; crates/types/src/key.rs:140-217).
    Q4: yes — get/find/scan return max(rows_leaf.page_lsn, hot_page.page_lsn), scan_index returns leaf.page_lsn, no-op delete/update return find's LSN, refuse calls confirm, WAL durability advances only at group boundaries so in-group page_lsns wait for the whole
    group, and unconfirmed RowIds only reach callers via peek while subsequent operations carry higher LSNs (crates/storage/src/table.rs:258, 422-434, 463-493, 545-547, 620, 686, 726; crates/btree/src/tree.rs:545, 570, 611).
    Q5: yes — on undamaged pages, find_end locates the last page via floor(RowId::MAX), insertion and add_page compute base + count from FIRST_ROW = 1 without gaps, used_slot runs only after commit succeeds, answers wait on confirm before acknowledgement, and update
    cannot move a row into its own page because variable(&new) >= hot.update_space(slot, values) > room and last.count >= 1 forces add_page to allocate a distinct page (crates/storage/src/table.rs:366, 587, 641-667, 735-816; crates/hot/src/page.rs:419-425).
    Q6: no — hot::init checks count() != 0 (refusing pages with rows) and store/Body::end handle floor and 0..=7 zero padding bytes, but hot::init accepts non-HotRow pages with count == 0 (leaving SystemRoot/BTree pages unopenable), 0 columns, base == 0, and base +
    capacity > u64::MAX; hot::update accepts duplicate columns; hot::insert accepts unused null-bitmap bits and both mutate page before failing halfway; and system::apply(INIT) checks body first but checks only page_type().is_some() without clearing count/flags/BODY,
    leaving an unopenable SystemRoot when page_type() is None and count != 0 (crates/hot/src/page.rs:600-602, 626-638, 681-684, 724-804; crates/storage/src/system.rs:160-170).
    Q7: no — damaged pages accepted by HotPage::open panic table.rs in Writer::record (exaggerated GARBAGE/bad sibling slot/overlapping arrays) and base = u64::MAX with count = 2 passes both open and problem and panics on u64 overflow in table.rs; problem also misses
    overlapping live variable references, capacity == 0, and flags != 0; and System::read refuses index IDs > u32::MAX (and > i32::MAX) but accepts non-zero bytes 40..64 and root PageId 0 (crates/hot/src/page.rs:191-207, 432-478; crates/storage/src/table.rs:408, 511,
    518, 767, 795; crates/storage/src/system.rs:69-79, 100-145).
    Q8: yes — for all inputs reachable from table.rs, capacity reserves average.max(32) bytes per row for variable schemas and falls back to 1 row whenever Layout::new(columns, 1).end + first <= END (matching Schema::fits), and MAX_VALUE = 2048 is enforced in both
    Schema::value and hot::apply's store/reference, though direct calls to pub fn capacity with near-usize::MAX arguments overflow usize (crates/hot/src/page.rs:151-173, 304, 682; crates/storage/src/table.rs:118, 124-127).
    Q9: yes — Database::open enforces log_buffer >= 1 MiB and max_frames >= 43, Schema::check enforces 1..=256 columns and <= 16 indexes, Schema::key enforces key + 8 <= 2040, and a 16-index moving update touches at most 34 existing pages requiring 611,112 <=
    1,048,576 bytes of WAL charge and peaking at 32 + SPLIT_PINS (9) = 41 <= 43 pins during leaf_with_room splits (crates/storage/src/database.rs:26, 63; crates/storage/src/table.rs:43, 50, 79-80, 103, 850-874; crates/btree/src/tree.rs:30, 384-411).
    Q10: no — Database::turns and Database::tables prevent duplicate Table objects per TableId and TableError SQLSTATEs match F0000/XX000, but TableError::Limits falsely blames memory_limit (unchecked at open) and log_buffer when max_frames < 43 is the cause while its
    hint names internal max_frames without 43, Table::find_end ignores HotPage::schema_version() on reopen, and unverified IndexSchema differences on reopen trigger spurious XX001 Damaged errors (crates/storage/src/database.rs:63-65, 136, 175, 190-211;
    crates/storage/src/table.rs:168, 191-213, 370-376, 881-884).
    Q11: yes — while the checker catches wrong index keys and stale moved-row entries via scan_index/check, World::compare resets highest from live rows only (missing deleted acknowledged RowIds reissued across crashes), ignores durability of 23505 refusals and zeroed
    LSNs on get -> None, delete -> false, update -> None, and scan_index, and tests only one table per seed with multi-table concurrency/crashes untested elsewhere (testing/sim/src/table.rs:381-394, 443-455, 504, 526, 595-616, 687-688;
    crates/storage/src/database/tests.rs:514).
    ──────
    4. Tests
    All tests were executed natively on macOS and verified on Linux via COLUMNITE_TARGET_VOLUME=columnite-target-review-10 sh docker/test.sh cargo nextest run .... All production code mutations were reverted.
    1. database::tests::damaged_garbage_field_returns_damaged_without_panicking (crates/storage/src/database/tests.rs)
        • Tries: Seals an exaggerated GARBAGE = 1000 (<= END - heap) onto a hot page with gap = 106, reopens Database/Table, and inserts a 500-byte row (gap < 500 <= room).
        • Mutation: None — fails on unchanged code.
        • Output (exit code 101; Linux nextest 100):
          thread 'database::tests::damaged_garbage_field_returns_damaged_without_panicking' panicked at crates/buffer/src/pool.rs:1418:9:
          change 3/2 does not fit to PageId(3)
    2. database::tests::damaged_base_max_returns_damaged_without_overflow_panic (crates/storage/src/database/tests.rs)
        • Tries: Sets a 2-row hot page's BASE and row-ID-tree key to u64::MAX (verifying HotPage::open returns Some and hot.problem() returns None), reopens, and runs table.scan(RowId::MAX).
        • Mutation: None — fails on unchanged code.
        • Output (exit code 101; Linux nextest 100):
          thread 'database::tests::damaged_base_max_returns_damaged_without_overflow_panic' panicked at crates/storage/src/table.rs:511:47:
          attempt to add with overflow
    3. system::tests::init_over_non_empty_untyped_page_leaves_openable_root_or_refuses (crates/storage/src/system.rs)
        • Tries: Applies system::INIT to a page with page_type() == None and count == 1, requiring either refusal (false) or a page System::read opens.
        • Mutation: None — fails on unchanged code.
        • Output (exit code 101):
          thread 'system::tests::init_over_non_empty_untyped_page_leaves_openable_root_or_refuses' panicked at crates/storage/src/system.rs:277:9:
          system::INIT accepted a non-empty page and left one that System::read refuses
    4. system::tests::system_read_and_add_refuse_reserved_bytes_and_zero_root (crates/storage/src/system.rs)
        • Tries: Feeds system::ADD a table with PageId::ZERO roots and sets byte 45 (40..64) non-zero before System::read.
        • Mutation: None — fails on unchanged code.
        • Output (exit code 101):
          thread 'system::tests::system_read_and_add_refuse_reserved_bytes_and_zero_root' panicked at crates/storage/src/system.rs:293:9:
          system::ADD accepted root PageId(0)

    5. page::tests::hot_init_refuses_non_hot_page_zero_columns_and_base_overflow (crates/hot/src/page/tests.rs)
        • Tries: Applies hot::INIT over an empty SystemRoot page (count == 0), with 0 columns, and with base = u64::MAX, capacity = 2.
        • Mutation: None — fails on unchanged code.
        • Output (exit code 101):
          thread 'page::tests::hot_init_refuses_non_hot_page_zero_columns_and_base_overflow' panicked at crates/hot/src/page/tests.rs:353:5:
          hot::INIT overwrote an empty SystemRoot page
    6. page::tests::hot_apply_refuses_duplicate_update_columns_and_unused_null_bits (crates/hot/src/page/tests.rs)
        • Tries: Applies hot::UPDATE naming column 0 twice and hot::INSERT with unused high null-bitmap bits 0xFE.
        • Mutation: None — fails on unchanged code.
        • Output (exit code 101):
          thread 'page::tests::hot_apply_refuses_duplicate_update_columns_and_unused_null_bits' panicked at crates/hot/src/page/tests.rs:377:5:
          hot::UPDATE accepted the same column twice
    7. page::tests::problem_rejects_overlapping_references_and_base_overflow (crates/hot/src/page/tests.rs)
        • Tries: Points two live slots' variable references to the same (16315, 5) slice with heap = 16310, GARBAGE = 0 and checks page.problem().is_some().
        • Mutation: None — fails on unchanged code.
        • Output (exit code 101):
          thread 'page::tests::problem_rejects_overlapping_references_and_base_overflow' panicked at crates/hot/src/page/tests.rs:409:5:
          HotPage::problem missed overlapping live variable references
    8. page::tests::capacity_does_not_overflow_on_large_inputs (crates/hot/src/page/tests.rs)
        • Tries: Calls hot::capacity with average = usize::MAX / 2 and first = usize::MAX.
        • Mutation: None — fails on unchanged code.
        • Output (exit code 101):
          thread 'page::tests::capacity_does_not_overflow_on_large_inputs' panicked at crates/hot/src/page.rs:158:73:
          attempt to multiply with overflow
    9. database::tests::reopening_rejects_wrong_schema_version (crates/storage/src/database/tests.rs)
        • Tries: Writes a version: 1 row page, closes and reopens Database, and calls db.table(id, &Schema { version: 2, .. }).
        • Mutation: None — fails on unchanged code.
        • Output (exit code 101):
          thread 'database::tests::reopening_rejects_wrong_schema_version' panicked at crates/storage/src/database/tests.rs:823:9:
          assertion `left == right` failed: left: None, right: Some(Schema)

    10. table::tests::checker_rejects_reused_deleted_row_id_after_crash (testing/sim/src/table.rs) + Simulation Checker Mutation Probes
        • Tries: Durably inserts RowId(1) and RowId(2), durably deletes RowId(2), crashes, runs world.compare(&db), and checks world.new_id(RowId(2)).is_err(). In addition, cargo run -q -p columnite-sim --profile sim -- table --from 0 --seeds 1000 was run against (a)
        Table::refuse skipping self.confirm(...) (table.rs:726), (b) Table::get returning Lsn::ZERO on None (table.rs:467) + Table::scan_index returning Lsn::ZERO (table.rs:546), (c) Table::conflict skipping columns.len() > 1 (table.rs:714), and (d) Table::update
        skipping unchanged-key index edits on move (table.rs:658).
        • Mutation: Unit test fails on unchanged code; mutations (a) and (b) erroneously exited 0 (table: 1000 seeds from 0, 0 failed), while (c) exited 1 (20/100 failed) and (d) exited 1 (9/20 failed). All mutations reverted.
        • Output (exit code 101; Linux nextest 100):
          thread 'table::tests::checker_rejects_reused_deleted_row_id_after_crash' panicked at testing/sim/src/table.rs:999:17:
          checker accepted RowId(2) being handed out twice across a crash

    11. database::tests::worst_case_move_concurrent_unique_and_crash_after_add_page (crates/storage/src/database/tests.rs)
        • Tries: Under exact MIN_LOG_BUFFER and MAX_PINS, moves a row across 16 indexes with 2,032-byte keys (2,040 with RowId), races two unique-key inserts against a delete on a second table, and kills after durable add_page on a third table before verifying empty-
        page reuse at FIRST_ROW and verify.
        • Mutation (reverted): In crates/storage/src/table.rs:714, changed if !schema.unique ... to if true || !schema.unique ....
        • Unchanged output (exit code 0; Linux nextest 0):
          test database::tests::worst_case_move_concurrent_unique_and_crash_after_add_page ... ok
          test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 72 filtered out; finished in 0.05s
        • Mutated output (exit code 101):
          thread 'database::tests::worst_case_move_concurrent_unique_and_crash_after_add_page' panicked at crates/storage/src/database/tests.rs:887:17:
          two rows with unique key 42 survived
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 72 filtered out; finished in 0.02s
    Full Test git diff
      diff --git a/crates/hot/src/page/tests.rs b/crates/hot/src/page/tests.rs
      index 175d7d2..e42c47b 100644
      --- a/crates/hot/src/page/tests.rs
      +++ b/crates/hot/src/page/tests.rs
      @@ -342,3 +342,78 @@ fn bytes_of_the_format() {
           let body = update_body(1, &[(1, Datum::Text("z".into())), (0, Datum::Null)]);
           assert_eq!(body, [1, 0, 2, 0, 1, 0, 1, 0, b'z', 0, 0, 0xFF, 0xFF]);
       }
      +
      +#[test]
      +fn hot_init_refuses_non_hot_page_zero_columns_and_base_overflow() {
      +    let cols = [col(DataType::Int4, false)];
      +    let mut bytes = vec![0; PAGE_SIZE];
      +    let mut sys = PageMut::empty(&mut bytes, PageId::new(1)).unwrap();
      +    sys.set_kind(PageType::SystemRoot, Owner::SYSTEM);
      +    sys.set_free(64);
      +    assert!(
      +        !apply(change(INIT, &init_body(OWNER, 1, RowId::new(1), 4, &cols)), &mut sys),
      +        "hot::INIT overwrote an empty SystemRoot page"
      +    );
      +
      +    let mut empty = vec![0; PAGE_SIZE];
      +    let mut page = PageMut::empty(&mut empty, PageId::new(9)).unwrap();
      +    assert!(
      +        !apply(change(INIT, &init_body(OWNER, 1, RowId::new(1), 4, &[])), &mut page),
      +        "hot::INIT accepted zero columns"
      +    );
      +    assert!(
      +        !apply(
      +            change(INIT, &init_body(OWNER, 1, RowId::MAX, 2, &cols)),
      +            &mut page
      +        ),
      +        "hot::INIT accepted base + capacity overflowing u64"
      +    );
      +}
      +
      +#[test]
      +fn hot_apply_refuses_duplicate_update_columns_and_unused_null_bits() {
      +    let mut twin = Twin::new(&[col(DataType::Int4, false)], 4);
      +    assert!(twin.apply(INSERT, &insert_body(0, &[Datum::Int4(10)])));
      +    assert!(
      +        !twin.apply(
      +            UPDATE,
      +            &update_body(0, &[(0, Datum::Int4(1)), (0, Datum::Int4(2))])
      +        ),
      +        "hot::UPDATE accepted the same column twice"
      +    );
      +    // Slot 1, unused null-bitmap bits 1..8 set to 1 (0xFE), Int4 = 3.
      +    assert!(
      +        !twin.apply(INSERT, &[1, 0, 0xFE, 3, 0, 0, 0]),
      +        "hot::INSERT accepted non-zero unused bits in null bitmap"
      +    );
      +}
      +
      +#[test]
      +fn problem_rejects_overlapping_references_and_base_overflow() {
      +    let cols = [col(DataType::Text, false), col(DataType::Bytea, false)];
      +    let mut twin = Twin::new(&cols, 2);
      +    assert!(twin.apply(
      +        INSERT,
      +        &insert_body(0, &[Datum::Text("hello".into()), Datum::Bytea(b"".as_slice().into())])
      +    ));
      +    assert!(twin.apply(
      +        INSERT,
      +        &insert_body(1, &[Datum::Text("".into()), Datum::Bytea(b"world".as_slice().into())])
      +    ));
      +    let mut bytes = twin.0[0].clone();
      +    // Directory: col 0 values at 88, col 1 values at 96. Point slot 1's Bytea
      +    // reference (offset 96 + 4 = 100) to slot 0's Text slice (16315, 5).
      +    bytes[100..102].copy_from_slice(&16_315_u16.to_le_bytes());
      +    bytes[102..104].copy_from_slice(&5_u16.to_le_bytes());
      +    let page = HotPage::open(Page::from_bytes(&bytes).unwrap()).unwrap();
      +    assert!(
      +        page.problem().is_some(),
      +        "HotPage::problem missed overlapping live variable references"
      +    );
      +}
      +
      +#[test]
      +fn capacity_does_not_overflow_on_large_inputs() {
      +    assert_eq!(capacity(&[col(DataType::Text, true)], usize::MAX / 2, 0), None);
      +    assert_eq!(capacity(&[col(DataType::Int4, false)], 0, usize::MAX), None);
      +}
      diff --git a/crates/storage/src/database/tests.rs b/crates/storage/src/database/tests.rs
      index 90773bb..87c5947 100644
      --- a/crates/storage/src/database/tests.rs
      +++ b/crates/storage/src/database/tests.rs
      @@ -678,3 +678,245 @@ fn an_entry_that_is_there_already() {
               db.close().await.unwrap();
           });
       }
      +
      +async fn tamper_first_hot_page(
      +    e: &SimEnv,
      +    cluster_id: [u8; 16],
      +    f: impl FnOnce(&mut [u8]),
      +) {
      +    use columnite_base::id::Slot;
      +    use columnite_buffer::page::{PageCodec, slot_offset};
      +    use columnite_sys::Disk;
      +    use columnite_sys::buf::AlignedBuf;
      +
      +    let disk = e.disk();
      +    let file = disk.open(crate::manifests::PAGE_FILE).await.unwrap();
      +    let codec = PageCodec::new(cluster_id);
      +    let mut found = false;
      +    for raw in 1..64_u64 {
      +        let slot = Slot::new(raw).unwrap();
      +        let buf = AlignedBuf::zeroed(PAGE_SIZE);
      +        let (res, mut buf) = disk.read_at(file, slot_offset(slot), buf).await;
      +        if res.unwrap() < PAGE_SIZE {
      +            break;
      +        }
      +        if buf[4] == 5 {
      +            f(&mut buf);
      +            codec.seal(slot, &mut buf);
      +            let (res, _) = disk.write_at(file, slot_offset(slot), buf).await;
      +            assert_eq!(res.unwrap(), PAGE_SIZE);
      +            found = true;
      +            break;
      +        }
      +    }
      +    assert!(found, "no hot page found in pages/main.db");
      +    disk.fsync(file).await.unwrap();
      +    disk.close(file).await.unwrap();
      +}
      +
      +#[test]
      +fn damaged_garbage_field_returns_damaged_without_panicking() {
      +    run(|e| async move {
      +        let db = start(&e).await;
      +        let cluster_id = db.store().log().cluster_id;
      +        let s = Schema {
      +            version: 1,
      +            columns: vec![column(DataType::Text, false)],
      +            indexes: vec![],
      +        };
      +        let table = db.create_table(s.clone()).await.unwrap();
      +        // Capacity 9 (128 + 9 * 1750 <= 16320); fill 8 of 9 slots leaving gap = 106.
      +        insert(&table, &[Datum::Text("a".repeat(1750).into())])
      +            .await
      +            .unwrap();
      +        for _ in 0..7 {
      +            insert(&table, &[Datum::Text("b".repeat(2048).into())])
      +                .await
      +                .unwrap();
      +        }
      +        drop(table);
      +        db.close().await.unwrap();
      +
      +        // Exaggerate GARBAGE to 1000 (<= END - heap = 16086, so HotPage::open passes).
      +        tamper_first_hot_page(&e, cluster_id, |buf| {
      +            buf[48..50].copy_from_slice(&1000_u16.to_le_bytes());
      +        })
      +        .await;
      +
      +        let db = Database::open(e.clone(), config()).await.unwrap();
      +        let table = db.table(TableId::new(1), &s).await.unwrap();
      +        let res = table.insert(&[Datum::Text("z".repeat(500).into())]).await;
      +        assert!(matches!(res, Err(TableError::Damaged(_))), "{res:?}");
      +        drop(table);
      +        db.close().await.unwrap();
      +    });
      +}
      +
      +#[test]
      +fn damaged_base_max_returns_damaged_without_overflow_panic() {
      +    run(|e| async move {
      +        let db = start(&e).await;
      +        let cluster_id = db.store().log().cluster_id;
      +        let s = Schema {
      +            version: 1,
      +            columns: vec![column(DataType::Int4, false)],
      +            indexes: vec![],
      +        };
      +        let table = db.create_table(s.clone()).await.unwrap();
      +        insert(&table, &[Datum::Int4(10)]).await.unwrap();
      +        insert(&table, &[Datum::Int4(20)]).await.unwrap();
      +
      +        // Rewrite row ID tree key from 1 to u64::MAX so page_of(RowId::MAX) matches base.
      +        let roots = db.tables().await.unwrap().remove(0);
      +        let pool = db.store().pool().clone();
      +        let tree = Tree::new(pool.clone(), roots.rows, Owner::table(roots.table).unwrap());
      +        let permit = pool.permit(SPLIT_PINS).await.unwrap();
      +        let old_key = 1_u64.to_be_bytes();
      +        let (target, _) = tree.get(&permit, &old_key).await.unwrap();
      +        assert!(tree.delete(&permit, &old_key).await.unwrap().0);
      +        tree.put(&permit, &u64::MAX.to_be_bytes(), &target.unwrap())
      +            .await
      +            .unwrap();
      +        drop((permit, table));
      +        db.close().await.unwrap();
      +
      +        tamper_first_hot_page(&e, cluster_id, |buf| {
      +            buf[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
      +            let page = columnite_buffer::access::Page::from_bytes(buf).unwrap();
      +            let hot = columnite_hot::page::HotPage::open(page).unwrap();
      +            // Even HotPage::problem currently misses base + count > u64::MAX!
      +            assert_eq!(hot.problem(), None);
      +        })
      +        .await;
      +
      +        let db = Database::open(e.clone(), config()).await.unwrap();
      +        let table = db.table(TableId::new(1), &s).await.unwrap();
      +        let res = table.scan(RowId::MAX).await;
      +        assert!(matches!(res, Err(TableError::Damaged(_))), "{res:?}");
      +        drop(table);
      +        db.close().await.unwrap();
      +    });
      +}
      +
      +#[test]
      +fn reopening_rejects_wrong_schema_version() {
      +    run(|e| async move {
      +        let db = start(&e).await;
      +        let table = db.create_table(schema()).await.unwrap();
      +        insert(&table, &row(1, "v1", None)).await.unwrap();
      +        drop(table);
      +        db.close().await.unwrap();
      +
      +        let db = Database::open(e.clone(), config()).await.unwrap();
      +        let wrong_version = Schema {
      +            version: 2,
      +            ..schema()
      +        };
      +        assert_eq!(
      +            db.table(TableId::new(1), &wrong_version).await.err(),
      +            Some(TableError::Schema)
      +        );
      +        db.close().await.unwrap();
      +    });
      +}
      +
      +#[test]
      +fn worst_case_move_concurrent_unique_and_crash_after_add_page() {
      +    let env = SimEnv::new(1, SimConfig::default());
      +    let cluster_id = env
      +        .block_on({
      +            let e = env.clone();
      +            async move {
      +                // 1. Table with 16 distinct unique indexes and 2,032-byte encoded keys
      +                // (2,040 with RowId = MAX_KEY) under exact MIN_LOG_BUFFER and MAX_PINS:
      +                // fill a page and grow a text column so the row moves across all 16 indexes.
      +                let db = start(&e).await;
      +                let mut cols = vec![column(DataType::Text, false), column(DataType::Text, false)];
      +                cols.extend(std::iter::repeat_n(column(DataType::Int2, false), 16));
      +                let idx: Vec<_> = (0..16)
      +                    .map(|i| index(&[(0, i % 2 == 1), (2 + i, false)], true))
      +                    .collect();
      +                let wide_schema = Schema {
      +                    version: 1,
      +                    columns: cols,
      +                    indexes: idx,
      +                };
      +                let wide = db.create_table(wide_schema).await.unwrap();
      +                // Text of 2,026 non-zero ASCII bytes (2,029 encoded) + Int2 (3 encoded) = 2,032 bytes.
      +                let make_row = |tag: i16, pad: usize| {
      +                    let key_str = format!("{tag:03}{}", "k".repeat(2023));
      +                    assert_eq!(key_str.len(), 2026);
      +                    let mut r = vec![
      +                        Datum::Text(key_str.into()),
      +                        Datum::Text("p".repeat(pad).into()),
      +                    ];
      +                    r.extend((0..16).map(|i| Datum::Int2(tag * 100 + i)));
      +                    r
      +                };
      +                let id1 = insert(&wide, &make_row(1, 1500)).await.unwrap();
      +                for tag in 2..=4 {
      +                    insert(&wide, &make_row(tag, 2048)).await.unwrap();
      +                }
      +                // Grow column 1 to 2,048 bytes so row 1 outgrows its full page and moves.
      +                let moved = update(&wide, id1, &[(1, Datum::Text("g".repeat(2048).into()))])
      +                    .await
      +                    .unwrap()
      +                    .unwrap();
      +                assert_ne!(moved, id1);
      +                assert_eq!(checked(&db).await.unwrap().rows, 4);
      +
      +                // 2. Second table on the same database: two tasks insert the same unique key
      +                // while a third deletes the existing row with that key.
      +                let other = db.create_table(schema()).await.unwrap();
      +                let existing = insert(&other, &row(42, "same", Some(1.0))).await.unwrap();
      +                let (t1, t2, t3) = (other.clone(), other.clone(), other.clone());
      +                let h1 = e.spawn(async move { insert(&t1, &row(42, "a", Some(2.0))).await });
      +                let h2 = e.spawn(async move { insert(&t2, &row(42, "b", Some(3.0))).await });
      +                let h3 = e.spawn(async move {
      +                    let ans = t3.delete(existing).await.unwrap();
      +                    t3.confirm(ans).await.unwrap()
      +                });
      +                let (r1, r2, deleted) = (h1.await, h2.await, h3.await);
      +                assert!(deleted);
      +                let live_42 = rows(&other)
      +                    .await
      +                    .into_iter()
      +                    .filter(|(_, r)| r[0] == Datum::Int4(42))
      +                    .count();
      +                let acked_inserts = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
      +                assert!(live_42 <= 1, "two rows with unique key 42 survived");
      +                assert_eq!(live_42, acked_inserts);
      +
      +                // 3. Persist add_page's group on a fresh third table, then kill before any insert group.
      +                let third = db.create_table(schema()).await.unwrap();
      +                let permit = db.store().pool().permit(MAX_PINS).await.unwrap();
      +                let pin = third.add_page(&permit, 64, 64).await.unwrap();
      +                let lsn = pin.read(|p| p.page_lsn()).unwrap();
      +                drop((pin, permit));
      +                db.store().wal().wait_durable(lsn).await.unwrap();
      +                db.store().log().cluster_id
      +            }
      +        })
      +        .unwrap();
      +
      +    env.kill();
      +
      +    env.block_on({
      +        let e = env.clone();
      +        async move {
      +            let db = Database::open(e.clone(), config()).await.unwrap();
      +            let reopened = db.table(TableId::new(3), &schema()).await.unwrap();
      +            assert_eq!(
      +                insert(&reopened, &row(7, "reused", None)).await,
      +                Ok(FIRST_ROW)
      +            );
      +            db.checkpoint().await.unwrap();
      +            let end = db.store().wal().insert_position();
      +            drop(reopened);
      +            db.close().await.unwrap();
      +            let report = crate::verify::verify(&e, cluster_id, end).await.unwrap();
      +            assert_eq!(report.tables.tables, 3);
      +        }
      +    })
      +    .unwrap();
      +}
      diff --git a/crates/storage/src/system.rs b/crates/storage/src/system.rs
      index 3b21d2d..c937b6b 100644
      --- a/crates/storage/src/system.rs
      +++ b/crates/storage/src/system.rs
      @@ -266,4 +266,39 @@ mod tests {
                   );
               }
           }
      +
      +    #[test]
      +    fn init_over_non_empty_untyped_page_leaves_openable_root_or_refuses() {
      +        let mut bytes = vec![0; PAGE_SIZE];
      +        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
      +        // As in redo with Base::Image where byte 4 is 0 (no valid PageType) and count is 1.
      +        page.set_count(1);
      +        let accepted = apply(change(INIT, &[]), &mut page);
      +        assert!(
      +            !accepted || System::read(page.as_page()).is_some(),
      +            "system::INIT accepted a non-empty page and left one that System::read refuses"
      +        );
      +    }
      +
      +    #[test]
      +    fn system_read_and_add_refuse_reserved_bytes_and_zero_root() {
      +        let mut clean = vec![0; PAGE_SIZE];
      +        let mut sys = PageMut::empty(&mut clean, SYSTEM_ROOT).unwrap();
      +        assert!(apply(change(INIT, &[]), &mut sys));
      +        let zero_root = Roots {
      +            table: TableId::new(1),
      +            rows: PageId::ZERO,
      +            indexes: vec![(IndexId::new(1), PageId::ZERO)],
      +        };
      +        assert!(
      +            !apply(change(ADD, &zero_root.encode()), &mut sys),
      +            "system::ADD accepted root PageId(0)"
      +        );
      +        sys.put(45, &[0xFF]);
      +        assert_eq!(
      +            System::read(sys.as_page()),
      +            None,
      +            "System::read accepted non-zero reserved bytes in 40..64"
      +        );
      +    }
       }
      diff --git a/testing/sim/src/table.rs b/testing/sim/src/table.rs
      index 0fe07c6..131dfcf 100644
      --- a/testing/sim/src/table.rs
      +++ b/testing/sim/src/table.rs
      @@ -912,4 +912,97 @@ mod tests {
               assert!(sum.refused > 1000 && sum.moved > 150, "{sum:?}");
               assert!(sum.pages > 3000 && sum.verified == 150, "{sum:?}");
           }
      +
      +    #[test]
      +    fn checker_rejects_reused_deleted_row_id_after_crash() {
      +        let env = SimEnv::new(7, SimConfig::default());
      +        let geometry = Geometry::new(1 << 20).unwrap();
      +        let world = Rc::new(World {
      +            env: env.clone(),
      +            config: Config {
      +                geometry,
      +                log_buffer: MIN_LOG_BUFFER,
      +                budget: MemoryBudget::root("test", Limit::Unlimited),
      +                max_frames: MAX_PINS + 8,
      +                grow_by: 16 * PAGE_SIZE as u64,
      +                apply: |_, _| false,
      +                checkpoints: crate::checkpoints(&env),
      +            },
      +            schema: schema(&env),
      +            now: RefCell::default(),
      +            base: RefCell::default(),
      +            since: RefCell::default(),
      +            acked: Cell::new(Lsn::ZERO),
      +            highest: Cell::new(RowId::ZERO),
      +            silent: false,
      +            corrupt: Cell::new(false),
      +            coverage: Cell::default(),
      +        });
      +        env.block_on({
      +            let (env, world) = (env.clone(), Rc::clone(&world));
      +            async move {
      +                create(env.clone(), geometry, &world.config.budget)
      +                    .await
      +                    .unwrap();
      +                let db = Database::open(env.clone(), world.config.clone())
      +                    .await
      +                    .unwrap();
      +                let table = world.compare(&db).await.ok().unwrap();
      +                let r1: Row = (0..world.schema.columns.len())
      +                    .map(|c| world.value(c))
      +                    .collect();
      +                let a1 = table.insert(&r1).await.unwrap();
      +                let id1 = *a1.peek();
      +                world.new_id(id1).ok().unwrap();
      +                world.changed(&table, &a1, vec![(id1, Some(r1))]).await.ok().unwrap();
      +
      +                let r2: Row = (0..world.schema.columns.len())
      +                    .map(|c| world.value(c))
      +                    .collect();
      +                // Clear unique conflicts by deleting only after inserting if needed, or retry until distinct.
      +                let mut r2 = r2;
      +                let a2 = loop {
      +                    match table.insert(&r2).await {
      +                        Ok(a) => break a,
      +                        Err(TableError::Unique { .. }) => {
      +                            r2 = (0..world.schema.columns.len())
      +                                .map(|c| world.value(c))
      +                                .collect();
      +                        }
      +                        Err(e) => panic!("{e}"),
      +                    }
      +                };
      +                let id2 = *a2.peek();
      +                assert_eq!(id2, RowId::new(2));
      +                world.new_id(id2).ok().unwrap();
      +                world.changed(&table, &a2, vec![(id2, Some(r2))]).await.ok().unwrap();
      +
      +                // Durably delete RowId(2), then crash and reopen.
      +                let del = table.delete(id2).await.unwrap();
      +                assert!(*del.peek());
      +                world.changed(&table, &del, vec![(id2, None)]).await.ok().unwrap();
      +            }
      +        })
      +        .unwrap();
      +
      +        env.crash();
      +
      +        env.block_on({
      +            let (env, world) = (env.clone(), Rc::clone(&world));
      +            async move {
      +                let db = Database::open(env.clone(), world.config.clone())
      +                    .await
      +                    .unwrap();
      +                let _table = world.compare(&db).await.ok().unwrap();
      +                // RowId(2) was durably acknowledged to a client before the crash;
      +                // handing it out again after recovery must be rejected by new_id!
      +                assert!(
      +                    world.new_id(RowId::new(2)).is_err(),
      +                    "checker accepted RowId(2) being handed out twice across a crash"
      +                );
      +                db.close().await.unwrap();
      +            }
      +        })
      +        .unwrap();
      +    }
       }
    ──────
    5. Limits

    • Out-of-scope components named by the brief (B+tree internals from step 8, key encoding internals from step 9, buffer pool / WAL recovery internals from steps 3–6, and columnitectl check / verify from step 11) were inspected only at their call boundaries with hot,
    system, table, and database.
    • Real io_uring filesystem behavior on Linux was not benchmarked; simulation and unit tests ran on SimEnv both natively on macOS and in the Linux Docker test container (1,000 --profile sim seeds plus the 300 debug unit-test seeds, rather than the 10-million-seed
    gate run).
    • Rule 1 confirmation: Confirmed. Before and while writing these findings, I read only the brief, the design and format documents it names (05-phase-1-decisions.md, hot.md, system.md, and their directly linked format specs page.md, wal.md, key.md), and the
    codebase; I did not read docs/review/reports/, docs/review/audits/, commit messages, or git history (git log, git show).

  ─────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
````

## Disposition

On `phase1-close` before these fixes, two of the reviewer's eleven tests failed: the overflow in
`hot::capacity` (F8) and the test of *base* `u64::MAX`, which now fails earlier, as the page no longer
opens. The other nine pass on the fixes of lens A and of review 11A. Fixes in `730ee35` and `3f1f2b0`;
P1-A22 states the rules under "Review 10B".

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 inflated `GARBAGE`, a bad slot or overlapping columns: records are logged, then the pool panics | Fixed in 10A: every hot record is a plan that the table asks inside its write group before logging (`hot::accepts`); the reviewer's test passes. | `ed86c7b` (10A) |
| F2 *base* + slot overflows | Fixed in 10A: a page opens only if its last slot's ID exists; INIT refuses such a base. | `ed86c7b` (10A) |
| F3 system and hot INIT over foreign or dirty pages | Fixed in 10A. | `ed86c7b` (10A) |
| F4.1 the checker forgets deleted row IDs after a crash | Fixed in 10A. | `ed86c7b` (10A) |
| F4.2 a 23505 refusal that did not wait passes the simulation | Fixed: a refusal must rest on a row that was durable after it, in a state between the start of the operation and the durable end of the log. Refusing without waiting fails 416 of 1,000 seeds. | `730ee35` |
| F4.3 negative answers and index scans are not checked for durability | Negative answers were fixed in 10A. Index scans: each returned entry must wait for the change that made it, the earliest of the row's last changes with that key (later changes that keep the key leave the entry as it is, which is why 10A left scans out). A scan answering position 0 fails 802 of 1,000 seeds. | `730ee35` |
| F5 `System::read` and `problem` accept format violations | Mostly fixed in 10A and 11A (header, reserved bytes, zero roots, overlapping values, flags, padding, capacity 0). New: no two trees may share a root, and every root must be below the first page that cannot be mapped, in `System::read` and in ADD. | `730ee35` |
| F6 duplicate UPDATE columns, unused null bits, changes before a refusal | Fixed in 10A (the plans). | `ed86c7b` (10A) |
| F7.1 the `Limits` text and hint | The text names `memory_limit`, the setting a user changes (10A); the hint now gives the 43 pages of 16 KiB and the 1 MiB, pinned by a compile-time assert. | `730ee35` |
| F7.2 schema version on reopening; another index schema gives `XX001` | The version is checked at opening since 10A. Index schemas cannot be checked against the disk in Phase 1, which has no catalog: the caller's schema and its version are the promise. Not changed. | |
| F7.3 an index whose shortest key does not fit; the hint of a long key | Fixed: `Schema::check` encodes the shortest value of each column and refuses the schema if a key with its row ID would exceed 2,040 bytes. `TooLong` has a hint with the limits. | `730ee35` |
| F8 `hot::capacity` overflows | Fixed: it saturates. | `730ee35` |
| F9 one table per seed, empty index values, float bits | Empty values are checked by `columnitectl check` since 11A and now by the simulation's index scans; a test proves that `real` and `double precision` keep -0.0 and NaN payloads bit for bit. Several tables at once are covered by the reviewer's test, kept; the simulation stays at one table. | `730ee35` |

**Update in place on values that share bytes.** Review 8B left open whether hot records keep the
B+tree's promise on a damaged page whose values share bytes. They did not: an UPDATE writes a value
that is not longer than the old one in its place, so it changed another row, and the next compaction
hid it. An EGM review (`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`, `egm-codebase-details`)
weighed a scan per update (measured at 0.85 to 2.5 µs on full pages), writing every update below the
heap (rows would move out of full pages) and accepting it. Adopted: the table checks a page whole once
before its first update since it was opened and remembers it in a bitset (`3f1f2b0`).

The reviewer's tests are kept (`90dd3f6`). Changes: the test of *base* `u64::MAX` expects the damage
when the table is opened, since such a page no longer opens; `capacity` gives one row for a first row
that fits whatever average is expected, as the one-row fallback intends; the checker's test sets the
fields that the checker has now; the system root tests go into its test module.
