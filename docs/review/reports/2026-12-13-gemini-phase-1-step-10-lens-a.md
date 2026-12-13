# Phase 1 review, step 10 (hot row page, system root, row ID tree, indexes and the table), lens A, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-10-rows-and-tables.md](../phase-1/step-10-rows-and-tables.md), lens A
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  Independent S4 Review — Phase 1 Step 10 (Lens A: Durability and Correctness)

    1. Verdict

    reject
    On undamaged pages, atomic WAL groups, per-table writer serialization (Turns), unique-key probing, page-reuse across interrupted add_page groups, capacity math, and MIN_LOG_BUFFER / MAX_PINS bounds are sound. However, the code has five blocking defects under the
    brief's blocking criteria (Questions 2, 4, 5, 6, 7, and 11), each reproduced by a failing adversarial test on the unchanged code:
    1. Damaged sealed hot-row pages pass HotPage::open and Table::read, causing Writer::change to log records and then panic (panic = "abort" in release) when hot::apply fails (Q2, Q7).
    2. Damaged non-last hot-row pages whose directories have fewer columns than Schema cause slice out-of-bounds panics in Table::update and Table::delete (Q2, Q7).
    3. Unchecked base + slot / base + count arithmetic panics on u64 overflow across Table::scan, Table::insertion, and Table::add_page when a damaged page carries base near u64::MAX (Q5, Q7).
    4. Database::tables returns newly created tables from the buffer pool without waiting for WAL durability, exposing unconfirmed answers that vanish after a crash (Q4).
    5. system::apply (INIT) over an untyped dirty Base::Image returns true and leaves an unreadable SystemRoot page, hot::apply (INIT) overwrites non-hot pages whose count == 0 (Q6), and the simulator checker resets highest to the highest live row ID after recovery,
    missing reused IDs of deleted rows (Q11).
    ──────
    2. Findings

    F1 (Blocking — Q2, Q7): Inflated GARBAGE or mismatched directory on a damaged hot page logs records and panics in Writer::change

    • Location: crates/storage/src/table.rs:400-412, crates/storage/src/table.rs:640-649, crates/storage/src/table.rs:741-747, crates/storage/src/table.rs:899-901, crates/hot/src/page.rs:191-207.
    • Scenario: A sealed hot page on disk has header GARBAGE (offset 48..50) set to 1000 while actual unreferenced heap bytes are 0 (with 1000 <= END - heap). HotPage::open checks only garbage() <= END - heap, and Table::read never calls HotPage::problem(). When
    insert or update needs 600 variable bytes (gap < 600 <= gap + 1000), place/update queues [(COMPACT, []), (INSERT/UPDATE, ...)]. Inside Pool::with_write, Writer::change logs and applies COMPACT (which resets GARBAGE to 0 without freeing space), then appends
    INSERT/UPDATE to the WAL and asserts hot::apply at crates/buffer/src/pool.rs:1418-1424, which fails (at < floor) and aborts the process. The same post-log panic occurs if an older hot page's directory marks a column non-nullable (nulls == 0) while Table.schema
    marks it nullable: true and Table::update sets it to Datum::Null.
    • Evidence: Failing test database::tests::damaged_garbage_does_not_panic_after_logging (panicked at crates/buffer/src/pool.rs:1418:9: change 3/2 does not fit to PageId(3)).
    • Suggested fix: Validate hot.problem().is_none() and verify that the page's directory columns equal self.0.schema.columns inside Table::read (or cache verified frame page_lsn per page), returning TableError::Damaged(page_id) before commit.

    F2 (Blocking — Q2, Q7): Older hot page with fewer columns panics out of bounds in Table::update and Table::delete
    • Location: crates/storage/src/table.rs:363-380, crates/storage/src/table.rs:622-625, crates/storage/src/table.rs:98.
    • Scenario: Table::find_end compares columns == t.schema.columns only on the last page (page_of(RowId::MAX)). If an earlier hot page on disk is damaged and carries a 1-column directory while the table schema has 3 columns, Table::find returns old with length 1.
    Table::update(FIRST_ROW, &[(2, val)]) passes Schema::value (2 < 3) and panics at new[*column] = value.clone() (table.rs:624); Table::delete(FIRST_ROW) panics at row[column].clone() in Schema::key (table.rs:98).
    • Evidence: Failing test database::tests::damaged_older_page_schema_does_not_panic (panicked at crates/storage/src/table.rs:624:16: index out of bounds: the len is 1 but the index is 2).
    • Suggested fix: Check hot.columns() == self.0.schema.columns.len() and (0..hot.columns()).all(|c| hot.column(c) == Some(self.0.schema.columns[c])) in Table::read.

    F3 (Blocking — Q5, Q7): Unchecked base + slot / base + count overflows u64 and panics on damaged pages
    • Location: crates/storage/src/table.rs:511, crates/storage/src/table.rs:518, crates/storage/src/table.rs:767, crates/storage/src/table.rs:795, crates/hot/src/page.rs:191-207, crates/hot/src/page.rs:634.
    • Scenario: [profile.release] enables both overflow-checks = true and panic = "abort" (Cargo.toml:80-82). Neither HotPage::open, HotPage::problem, nor hot::init checks base >= 1 or base.checked_add(capacity as u64). A sealed hot page with base = u64::MAX and count
    = 2 (matching row ID tree key u64::MAX) opens cleanly and panics in Table::rows_from at base.get() + slot as u64 (table.rs:511) during scan, or at last.base + last.count as u64 during insert.
    • Evidence: Failing test database::tests::damaged_base_overflow_does_not_panic (panicked at crates/storage/src/table.rs:511:47: attempt to add with overflow).
    • Suggested fix: Require this.base().get() >= 1 && this.base().get().checked_add(this.capacity as u64).is_some() in HotPage::open and hot::init, and use checked_add in Table.
    F4 (Blocking — Q4): Database::tables exposes unconfirmed tables before WAL durability
    • Location: crates/storage/src/database.rs:119-124, crates/storage/src/database.rs:164-178.
    • Scenario: Database::create_table modifies SYSTEM_ROOT via pool.with_new (database.rs:164-170) and then awaits wal.wait_durable(end) (database.rs:176). While create_table is suspended waiting for the WAL flush, a concurrent Database::tables() call takes no turn,
    reads SYSTEM_ROOT's updated in-memory frame, and returns Ok(Vec<Roots>) immediately without waiting for SYSTEM_ROOT.page_lsn() to become durable. A crash before the flush finishes loses the reported table.
    • Evidence: Failing test database::tests::tables_does_not_expose_unconfirmed_table (Database::tables() returned 1 unconfirmed table(s), then crash left 0).
    • Suggested fix: Read (System::read(page), page.page_lsn()) in Database::tables and await self.store.wal().wait_durable(lsn) (or return Unconfirmed<Vec<Roots>>) before returning.
    F5 (Blocking — Q6): system::apply (INIT) leaves an unreadable SystemRoot over dirty untyped images, and hot::apply (INIT) overwrites foreign pages with count == 0
    • Location: crates/storage/src/system.rs:160-170, crates/hot/src/page.rs:626-638.
    • Scenario:
        1. In Pool::redo (crates/buffer/src/pool.rs:1048-1065), a record with Base::Image restores 16,320 untrusted bytes before calling apply. If byte 4 (page_type) is 0 (None) while count (28..30) is non-zero (5), system::apply (INIT) checks only change.body.
        is_empty() and page_type().is_none(), does not check page_id() == SYSTEM_ROOT, and never clears count, flags, or BODY. It returns true, leaving a SystemRoot page with count == 5 and free == 64 that System::read refuses (None).
        2. hot::init checks page.as_page().count() != 0 (page.rs:628) without checking page_type(). Any empty SystemRoot, empty BTreeLeaf, or Mapping/Space page has count == 0, so a corrupt RM_HOT / INIT record in redo overwrites it instead of failing with XX001.
    • Evidence: Failing tests system::tests::init_over_dirty_untyped_image_is_refused_or_readable and page::tests::strict_redo_rejects_foreign_page_init_and_duplicate_update_columns.
    • Suggested fix: In system::apply (INIT), verify page.as_page().page_id() == SYSTEM_ROOT, count() == 0, flags() == 0, and zero BODY (page.fill(BODY, 0)). In hot::init, require match p.page_type() { None => p.count() == 0, Some(PageType::HotRow) => p.count() == 0
    && p.owner() == owner.raw(), _ => false }.
    F6 (Blocking — Q11): Simulation checker resets highest to highest live row ID after crash, missing reused deleted row IDs
    • Location: testing/sim/src/table.rs:687-688, testing/sim/src/table.rs:534-539.
    • Scenario: After crash recovery, World::compare sets self.highest to found.keys().next_back() (only live rows). If row 2 was inserted, acknowledged, deleted, and acknowledged before a crash (leaving only row 1 live), self.highest drops from 2 back to 1, so
    World::new_id(RowId(2)) accepts RowId(2) being issued again. World also omits check_lsn on scan_index and negative (None/false) get/delete/update answers.
    • Evidence: Failing test table::tests::deleted_row_id_reused_after_crash_is_rejected.
    • Suggested fix: Track acked_highest: Cell<RowId> across crashes (updated whenever an insert or moving update is confirmed) and initialize self.highest after recovery to acked_highest.get().max(live_highest).

    F7 (Non-blocking — Q6): hot::apply accepts duplicate UPDATE columns, 0-column / base == 0 INIT, trailing null_bits, and mutates PageMut before failing

    • Location: crates/hot/src/page.rs:634-638, crates/hot/src/page.rs:724-751, crates/hot/src/page.rs:773-804.
    • Scenario: hot::update accepts the same column index multiple times (table.rs:614 forbids it); hot::init accepts count == 0 and base == 0; hot::insert ignores unused high bits in null_bits; and both insert and update write into PageMut before validating later
    columns and body.end() (safe in Pool::redo only because Store::open aborts without flushing uncheckpointed frames).
    • Evidence: Failing test page::tests::strict_redo_rejects_foreign_page_init_and_duplicate_update_columns.
    • Suggested fix: Reject count == 0, base == 0, non-zero trailing null_bits, and duplicate column indices (via a 256-bit mask), and validate the full Body before mutating PageMut.

    F8 (Non-blocking — Q7, Q10): HotPage::problem misses overlapping references and capacity == 0; System::read misses reserved bytes and zero roots; Database::table skips schema_version on reopen
    • Location: crates/hot/src/page.rs:191-207, crates/hot/src/page.rs:432-478, crates/storage/src/system.rs:69-79, crates/storage/src/system.rs:100-127, crates/storage/src/table.rs:370-376.
    • Scenario: Two live (offset, len) references overlapping in heap..END alongside unreferenced bytes can still satisfy live + garbage == END - heap, passing problem() (page.rs:463) and causing a later in-place shrinking UPDATE on one row to corrupt the other (page.
    rs:793-798). open and problem also accept capacity == 0 when count == 0. System::read does not verify owner == 0, flags == 0, zero bytes 40..64, or root PageId > SYSTEM_ROOT. find_end does not check hot.schema_version() == t.schema.version, and TableError::Limits
    Display (table.rs:168) says memory_limit while Config checks max_frames.
    • Suggested fix: Sort and check live variable intervals for non-overlap and check capacity >= 1 in problem(); check header fields, zero bytes 40..64, and valid root PageIds in System::read.
    ──────
    3. Answers
    • Q1: yes — Every logical write (commit, create_table, prepare) logs one atomic WalGroup via with_write/with_new (crates/storage/src/table.rs:877-912, crates/storage/src/database.rs:101-105, crates/storage/src/database.rs:164-170); after a crash between add_page
    and commit, find_end recovers the empty last page (count == 0) and the next insert either fills slot 0 or re-initialises that page in place with the same base and no gap (crates/storage/src/table.rs:363-379, crates/storage/src/table.rs:738-753,
    crates/storage/src/table.rs:800-811).
    • Q2: yes — On undamaged pages Turns and Schema checks make live hot records infallible (crates/storage/src/table.rs:561-587, crates/storage/src/table.rs:611-665), but Table::read (crates/storage/src/table.rs:400-412) calls only HotPage::open without problem() or
    per-page schema checks, so a damaged page with inflated GARBAGE or mismatched older-page nullability passes pre-checks, logs in Writer::change, and panics when hot::apply returns false (crates/buffer/src/pool.rs:1413-1424).
    • Q3: no — Two rows with the same unique key cannot both be acknowledged: Database shares one Table (Turns) per TableId (crates/storage/src/database.rs:174-175, crates/storage/src/database.rs:192-210), writers hold Turns across conflict and commit
    (crates/storage/src/table.rs:572-588, crates/storage/src/table.rs:616-669), prefix-free key encoding makes ceiling + starts_with exact (crates/types/src/key.rs:118-217, crates/storage/src/table.rs:718-721), keys with any NULL column are excluded per SQL
    (crates/storage/src/table.rs:714), moved rows with unchanged keys swap (key || old_id) for (key || new_id) atomically (crates/storage/src/table.rs:658-664), and refuse awaits confirm(lsn) before returning 23505 (crates/storage/src/table.rs:725-728).
    • Q4: no — All six Table operations track the group end LSN or maximum page_lsn read (safe because WAL durability advances only at group ends, crates/storage/src/table.rs:422-434, crates/storage/src/table.rs:545-547, crates/storage/src/table.rs:618-620,
    crates/storage/src/table.rs:684-687, crates/storage/src/table.rs:725-728) and peek cannot leak across a crash if callers confirm before replying (crates/storage/src/table.rs:249-265), but Database::tables (crates/storage/src/database.rs:119-124) returns
    unconfirmed tables from SYSTEM_ROOT without waiting for wal.wait_durable.
    • Q5: no — On undamaged pages row IDs are contiguous (last.base + last.count), used_slot runs only after commit, find_end recovers last via floor(RowId::MAX), confirmed IDs never recur, and update cannot move a row into its own page because variable(&new) >= need
    > room (crates/storage/src/table.rs:363-379, crates/storage/src/table.rs:586-587, crates/storage/src/table.rs:644-656, crates/storage/src/table.rs:745-796), but unchecked base + slot / base + count overflows u64 and panics on damaged pages
    (crates/storage/src/table.rs:511, crates/storage/src/table.rs:767, crates/storage/src/table.rs:795).
    • Q6: no — hot::init checks count() == 0 (crates/hot/src/page.rs:628), store handles at == floor (crates/hot/src/page.rs:682), and Body::end checks 0..=7 zero padding bytes (crates/hot/src/page.rs:600-602), but hot::init accepts non-hot pages with count == 0, 0
    columns, and base == 0 (crates/hot/src/page.rs:628-638); hot::update accepts duplicate columns (crates/hot/src/page.rs:773-803); insert/update mutate PageMut before failing (crates/hot/src/page.rs:725-751); and system::apply (INIT) checks body.is_empty() and
    page_type().is_none() first (crates/storage/src/system.rs:162) without zeroing count/flags/BODY (crates/storage/src/system.rs:165-169).
    • Q7: no — Damaged sealed pages trigger three panics in table.rs/pool.rs (inflated GARBAGE at crates/buffer/src/pool.rs:1418, fewer columns on older pages at crates/storage/src/table.rs:624, base + slot overflow at crates/storage/src/table.rs:511);
    HotPage::problem misses overlapping live references and capacity == 0 (crates/hot/src/page.rs:432-478); and System::read rejects index IDs > u32::MAX (crates/storage/src/system.rs:70) but accepts non-zero bytes 40..64 and root 0 (crates/storage/src/system.rs:71-74,
    crates/storage/src/system.rs:100-127).
    • Q8: yes — hot::capacity uses average.max(32) for variable schemas, binary-searches a monotone fit predicate, and falls back to 1 slot iff Layout::new(columns, 1).end + first <= END, matching Schema::fits (crates/hot/src/page.rs:151-173,
    crates/storage/src/table.rs:124-127); MAX_VALUE (2,048) is enforced in Schema::value (crates/storage/src/table.rs:118) and in hot::apply (crates/hot/src/page.rs:304, crates/hot/src/page.rs:682).
    • Q9: yes — Limits are checked at Database::open (MIN_LOG_BUFFER = 1 MiB, MAX_PINS = 43, crates/storage/src/database.rs:63), Schema::check (1..=256 columns, <= 16 indexes, crates/storage/src/table.rs:79-80), and Schema::key (key.len() + 8 <= 2040,
    crates/storage/src/table.rs:103); the worst moving update across 16 indexes touches 34 pages and charges <= 16,416 + 16 * 2,232 + 34 * 16,320 + 4,112 = 611,120 <= 1,048,576 bytes (crates/storage/src/table.rs:850-874, crates/buffer/src/pool.rs:546,
    crates/wal/src/credit.rs:43), and splitting index 15 in commit holds 32 + SPLIT_PINS (9) = 41 <= 43 pins (crates/storage/src/table.rs:49-51, crates/storage/src/table.rs:864).
    • Q10: no — Database prevents two Table objects for one table via Database.turns and self.tables (crates/storage/src/database.rs:136, crates/storage/src/database.rs:192-210), SQLSTATEs match (Limits -> F0000, Schema | Columns | Changed -> XX000,
    crates/storage/src/table.rs:195-200), and Limits::hint mentions both log_buffer and max_frames (crates/storage/src/table.rs:208-210), but on reopen Database::table cannot verify empty-table columns, index columns/uniqueness, hot.schema_version(), or older pages'
    directories (crates/storage/src/database.rs:200-208, crates/storage/src/table.rs:363-380).
    • Q11: yes — World::compare catches wrong index keys and stale moved entries via full scan_index equality (testing/sim/src/table.rs:595-609, testing/sim/src/table.rs:692-694), but resets self.highest to found.keys().next_back() (testing/sim/src/table.rs:687-688),
    missing reused row IDs of deleted rows across a crash; it also omits check_lsn on negative reads and scan_index, and multi-table usage is tested only sequentially in crates/storage/src/database/tests.rs:514-540.
    ──────
    4. Tests

    All tests were run both natively on macOS and in the Linux container (COLUMNITE_TARGET_VOLUME=columnite-target-review-10 sh docker/test.sh ...).

    Defects Failing on Unchanged Code
    1. page::tests::strict_redo_rejects_foreign_page_init_and_duplicate_update_columns (crates/hot/src/page/tests.rs)
        • Tries: Feeds hot::apply an RM_HOT / INIT over a SystemRoot page (count == 0) and an UPDATE naming column 0 twice.
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'page::tests::strict_redo_rejects_foreign_page_init_and_duplicate_update_columns' panicked at crates/hot/src/page/tests.rs:366:5:
          accepted foreign INIT (true) or duplicate UPDATE column (true)
          test result: FAILED. 6 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
    2. system::tests::init_over_dirty_untyped_image_is_refused_or_readable (crates/storage/src/system.rs)
        • Tries: Feeds system::apply (INIT) an untyped buffer (page_type == None) with count = 5 (as restored by Base::Image in redo) and checks System::read.
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'system::tests::init_over_dirty_untyped_image_is_refused_or_readable' panicked at crates/storage/src/system.rs:279:13:
          system::apply accepted INIT and left an unreadable SystemRoot
    3. database::tests::damaged_garbage_does_not_panic_after_logging (crates/storage/src/database/tests.rs)
        • Tries: Inflates GARBAGE to 1000 (<= END - heap) on a sealed hot page and inserts a 600-byte row (gap < 600 <= room).
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'database::tests::damaged_garbage_does_not_panic_after_logging' panicked at crates/buffer/src/pool.rs:1418:9:
          change 3/2 does not fit to PageId(3)

    4. database::tests::damaged_older_page_schema_does_not_panic (crates/storage/src/database/tests.rs)
        • Tries: Replaces the first (non-last) hot page of a 3-column table with a sealed 1-column hot page and calls table.update(FIRST_ROW, &[(2, Float8(1.0))]).
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'database::tests::damaged_older_page_schema_does_not_panic' panicked at crates/storage/src/table.rs:624:16:
          index out of bounds: the len is 1 but the index is 2

    5. database::tests::damaged_base_overflow_does_not_panic (crates/storage/src/database/tests.rs)
        • Tries: Sets base = u64::MAX on a sealed 2-row hot page (and its row ID tree entry) and calls table.scan(RowId::MAX).
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'database::tests::damaged_base_overflow_does_not_panic' panicked at crates/storage/src/table.rs:511:47:
          attempt to add with overflow
    6. database::tests::tables_does_not_expose_unconfirmed_table (crates/storage/src/database/tests.rs)
        • Tries: Polls create_table once until it suspends on wal.wait_durable, calls db.tables(), crashes, and checks whether the returned table survived.
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'database::tests::tables_does_not_expose_unconfirmed_table' panicked at crates/storage/src/database/tests.rs:914:5:
          Database::tables() returned 1 unconfirmed table(s), then crash left 0
    7. table::tests::deleted_row_id_reused_after_crash_is_rejected (testing/sim/src/table.rs)
        • Tries: Acknowledges rows 1 and 2, acknowledges deletion of 2, crashes, runs World::compare, and checks world.new_id(RowId(2)).
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'table::tests::deleted_row_id_reused_after_crash_is_rejected' panicked at testing/sim/src/table.rs:998:9:
          checker failed to reject acknowledged RowId(2) re-issued after crash
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 41 filtered out
    Stress Tests Passing on Unchanged Code (Verified by Reverted 1-Line Mutations)
    8. database::tests::kill_and_crash_after_add_page_reuses_empty_page_without_gaps (crates/storage/src/database/tests.rs)
        • Tries: Sweeps crash_after_io (kill and crash) across add_page and commit (using a non-unique index + group-commit waiter so add_page's group flushes before commit), then inserts a 14,188-byte row forcing layout re-init of the empty page, checking contiguous
        row IDs and verify.
        • Unchanged run (exit code 0): test database::tests::kill_and_crash_after_add_page_reuses_empty_page_without_gaps ... ok
        • 1-line mutation (crates/storage/src/table.rs:801, && last.count == 0 -> && false, reverted; exit code 101):
          called `Result::unwrap()` on an `Err` value: Fault { page: Some(PageId(4)), problem: "nothing refers to it" }
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 74 filtered out
    9. database::tests::concurrent_unique_inserts_and_delete_under_eviction (crates/storage/src/database/tests.rs)
        • Tries: Runs concurrent unique-key inserts and deletes after evicting index leaves across >120 pages in a 51-frame pool, asserting at most one live row ever holds the key.
        • Unchanged run (exit code 0): test database::tests::concurrent_unique_inserts_and_delete_under_eviction ... ok
        • 1-line mutation (crates/storage/src/table.rs:572, let turn = t.turns.take().await; -> let turn = { drop(t.turns.take().await); () };, reverted; exit code 101):
          thread 'database::tests::concurrent_unique_inserts_and_delete_under_eviction' panicked at crates/storage/src/database/tests.rs:1085:35:
          unexpected error: page 3 is damaged
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 74 filtered out
    10. database::tests::largest_moving_update_with_16_indexes_at_min_limits (crates/storage/src/database/tests.rs)
        • Tries: Moves a row out of a full page in a 16-index table with 2,032-byte keys (MAX_KEY = 2,040 with RowId) and a 2,048-byte value after a checkpoint, touching 34 full-imaged pages and splitting index 15's leaf inside commit with 32 pins already held, under
        MIN_LOG_BUFFER (1 MiB) and MAX_PINS (43).
        • Unchanged run (exit code 0): test database::tests::largest_moving_update_with_16_indexes_at_min_limits ... ok
        • 1-line mutation (crates/storage/src/table.rs:50, 2 + 2 * indexes + SPLIT_PINS -> 2 + 2 * indexes + SPLIT_PINS - 7, reverted; exit code 101):
          thread 'database::tests::largest_moving_update_with_16_indexes_at_min_limits' panicked at crates/buffer/src/pool.rs:1176:9:
          more pins than the permit allows
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 74 filtered out
    Full Test git diff
      diff --git a/crates/hot/src/page/tests.rs b/crates/hot/src/page/tests.rs
      index 175d7d2..213ccf1 100644
      --- a/crates/hot/src/page/tests.rs
      +++ b/crates/hot/src/page/tests.rs
      @@ -342,3 +342,29 @@ fn bytes_of_the_format() {
           let body = update_body(1, &[(1, Datum::Text("z".into())), (0, Datum::Null)]);
           assert_eq!(body, [1, 0, 2, 0, 1, 0, 1, 0, b'z', 0, 0, 0xFF, 0xFF]);
       }
      +
      +#[test]
      +fn strict_redo_rejects_foreign_page_init_and_duplicate_update_columns() {
      +    let columns = [col(DataType::Int4, false)];
      +    // An existing non-hot page whose header `count` happens to be 0 (such as
      +    // an empty system root or empty B+tree leaf) must not be overwritten by a
      +    // stray `RM_HOT / INIT` record in redo.
      +    let mut foreign = vec![0; PAGE_SIZE];
      +    let mut page = PageMut::empty(&mut foreign, PageId::new(1)).unwrap();
      +    page.set_kind(PageType::SystemRoot, Owner::SYSTEM);
      +    page.set_free(64);
      +    let init = init_body(OWNER, 1, RowId::new(1), 4, &columns);
      +    let accepted_foreign = apply(change(INIT, &init), &mut page);
      +
      +    // `table.rs` and `hot.md` forbid naming the same column twice in an
      +    // `UPDATE` record; `hot::apply` must refuse it in redo as `XX001`.
      +    let mut twin = Twin::new(&columns, 4);
      +    assert!(twin.apply(INSERT, &insert_body(0, &[Datum::Int4(10)])));
      +    let dup = update_body(0, &[(0, Datum::Int4(20)), (0, Datum::Int4(30))]);
      +    let accepted_dup = twin.apply(UPDATE, &dup);
      +
      +    assert!(
      +        !accepted_foreign && !accepted_dup,
      +        "accepted foreign INIT ({accepted_foreign}) or duplicate UPDATE column ({accepted_dup})"
      +    );
      +}
      diff --git a/crates/storage/src/database/tests.rs b/crates/storage/src/database/tests.rs
      index 90773bb..a567723 100644
      --- a/crates/storage/src/database/tests.rs
      +++ b/crates/storage/src/database/tests.rs
      @@ -678,3 +678,500 @@ fn an_entry_that_is_there_already() {
               db.close().await.unwrap();
           });
       }
      +
      +/// Modifies the first page in `pages/main.db` matching `filter` and reseals
      +/// its slot checksum.
      +async fn tamper_page_where(
      +    e: &SimEnv,
      +    cluster_id: [u8; 16],
      +    filter: impl Fn(&columnite_buffer::page::PageHeader, &[u8]) -> bool,
      +    edit: impl FnOnce(&mut [u8]),
      +) {
      +    use columnite_base::id::Slot;
      +    use columnite_buffer::page::{PageCodec, PageHeader, slot_offset};
      +    use columnite_sys::buf::AlignedBuf;
      +    use columnite_sys::{Disk, Env};
      +
      +    let disk = e.disk();
      +    let file = disk.open("pages/main.db").await.unwrap();
      +    let codec = PageCodec::new(cluster_id);
      +    let mut found = false;
      +    for raw in 1..128_u64 {
      +        let slot = Slot::new(raw).unwrap();
      +        let (res, buf) = disk
      +            .read_at(file, slot_offset(slot), AlignedBuf::zeroed(PAGE_SIZE))
      +            .await;
      +        if res.unwrap_or(0) < PAGE_SIZE {
      +            break;
      +        }
      +        if let Ok(h) = PageHeader::read_from(&buf)
      +            && filter(&h, &buf)
      +        {
      +            let mut bytes = buf.to_vec();
      +            edit(&mut bytes);
      +            codec.seal(slot, &mut bytes);
      +            let (w, _) = disk
      +                .write_at(file, slot_offset(slot), AlignedBuf::from_slice(&bytes))
      +                .await;
      +            assert_eq!(w.unwrap(), PAGE_SIZE);
      +            found = true;
      +            break;
      +        }
      +    }
      +    assert!(found, "target page not found in pages/main.db");
      +    disk.fsync(file).await.unwrap();
      +    disk.close(file).await.unwrap();
      +}
      +
      +/// A damaged `GARBAGE` header value on a sealed hot page must return
      +/// `TableError::Damaged`, not log `COMPACT` + `INSERT` and panic in
      +/// `Writer::change` (Questions 2 and 7).
      +#[test]
      +fn damaged_garbage_does_not_panic_after_logging() {
      +    run(|e| async move {
      +        let s = Schema {
      +            version: 1,
      +            columns: vec![column(DataType::Text, false)],
      +            indexes: vec![],
      +        };
      +        let db = start(&e).await;
      +        let table = db.create_table(s.clone()).await.unwrap();
      +        // First row is empty -> capacity ~439 slots, ~14,048 bytes of heap.
      +        insert(&table, &[Datum::Text("".into())]).await.unwrap();
      +        let chunk = "x".repeat(1950);
      +        for _ in 0..7 {
      +            insert(&table, &[Datum::Text(chunk.as_str().into())])
      +                .await
      +                .unwrap();
      +        }
      +        let cluster_id = db.store().log().cluster_id;
      +        drop(table);
      +        db.close().await.unwrap();
      +
      +        // Inflate `GARBAGE` (offset 48..50) to 1,000 bytes (still <= END - heap,
      +        // so `HotPage::open` and `find_end` accept it).
      +        tamper_page_where(
      +            &e,
      +            cluster_id,
      +            |_, b| b[4] == 5,
      +            |bytes| bytes[48..50].copy_from_slice(&1000_u16.to_le_bytes()),
      +        )
      +        .await;
      +
      +        let db = Database::open(e.clone(), config()).await.unwrap();
      +        let table = db.table(TableId::new(1), &s).await.unwrap();
      +        // Needs 600 variable bytes (> ~398 gap, <= ~1,398 claimed room).
      +        let res = table.insert(&[Datum::Text("y".repeat(600).into())]).await;
      +        assert!(matches!(res, Err(TableError::Damaged(_))), "{res:?}");
      +        drop(table);
      +        db.close().await.unwrap();
      +    });
      +}
      +
      +/// An older hot page whose directory has fewer columns than `Schema` must
      +/// return `TableError::Damaged`, not panic out of bounds in `Table::update`
      +/// (Questions 2 and 7).
      +#[test]
      +fn damaged_older_page_schema_does_not_panic() {
      +    run(|e| async move {
      +        let db = start(&e).await;
      +        let table = db.create_table(schema()).await.unwrap();
      +        for n in 0..400 {
      +            insert(&table, &row(n, "text", None)).await.unwrap();
      +        }
      +        let cluster_id = db.store().log().cluster_id;
      +        drop(table);
      +        db.close().await.unwrap();
      +
      +        // Replace the first hot page (`base == 1`, not `last`) with a valid
      +        // 1-column hot page of the same table ID, page ID and page LSN.
      +        tamper_page_where(
      +            &e,
      +            cluster_id,
      +            |_, b| b[4] == 5 && u64::from_le_bytes(b[32..40].try_into().unwrap()) == 1,
      +            |bytes| {
      +                let id = PageId::new(u64::from_le_bytes(bytes[16..24].try_into().unwrap()));
      +                let lsn = Lsn::new(u64::from_le_bytes(bytes[8..16].try_into().unwrap()));
      +                let owner = Owner::table(TableId::new(1)).unwrap();
      +                let one_col = [column(DataType::Int4, false)];
      +                let mut page = PageMut::empty(bytes, id).unwrap();
      +                assert!(hot::apply(
      +                    Change {
      +                        rm: hot::RM_HOT,
      +                        kind: hot::INIT,
      +                        body: &hot::init_body(owner, 1, FIRST_ROW, 4, &one_col),
      +                    },
      +                    &mut page,
      +                ));
      +                assert!(hot::apply(
      +                    Change {
      +                        rm: hot::RM_HOT,
      +                        kind: hot::INSERT,
      +                        body: &hot::insert_body(0, &[Datum::Int4(0)]),
      +                    },
      +                    &mut page,
      +                ));
      +                bytes[8..16].copy_from_slice(&lsn.get().to_le_bytes());
      +            },
      +        )
      +        .await;
      +
      +        let db = Database::open(e.clone(), config()).await.unwrap();
      +        let table = db.table(TableId::new(1), &schema()).await.unwrap();
      +        let res = table.update(FIRST_ROW, &[(2, Datum::Float8(1.0))]).await;
      +        assert!(matches!(res, Err(TableError::Damaged(_))), "{res:?}");
      +        drop(table);
      +        db.close().await.unwrap();
      +    });
      +}
      +
      +/// A hot page with `base = u64::MAX` and `count = 2` must be rejected as
      +/// `TableError::Damaged`, not panic on `base + slot` overflow in `Table::scan`
      +/// (Questions 5 and 7).
      +#[test]
      +fn damaged_base_overflow_does_not_panic() {
      +    run(|e| async move {
      +        let s = Schema {
      +            version: 1,
      +            columns: vec![column(DataType::Int4, false)],
      +            indexes: vec![],
      +        };
      +        let db = start(&e).await;
      +        let table = db.create_table(s.clone()).await.unwrap();
      +        insert(&table, &[Datum::Int4(1)]).await.unwrap();
      +        insert(&table, &[Datum::Int4(2)]).await.unwrap();
      +
      +        let roots = db.tables().await.unwrap().remove(0);
      +        let pool = db.store().pool();
      +        let tree = Tree::new(pool.clone(), roots.rows, Owner::table(roots.table).unwrap());
      +        let permit = pool.permit(SPLIT_PINS).await.unwrap();
      +        let key1 = 1_u64.to_be_bytes();
      +        let (target, _) = tree.get(&permit, &key1).await.unwrap();
      +        assert!(tree.delete(&permit, &key1).await.unwrap().0);
      +        tree.put(&permit, &u64::MAX.to_be_bytes(), &target.unwrap())
      +            .await
      +            .unwrap();
      +        drop(permit);
      +        let cluster_id = db.store().log().cluster_id;
      +        drop(table);
      +        db.close().await.unwrap();
      +
      +        tamper_page_where(
      +            &e,
      +            cluster_id,
      +            |_, b| b[4] == 5,
      +            |bytes| bytes[32..40].copy_from_slice(&u64::MAX.to_le_bytes()),
      +        )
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
      +/// `Database::tables` must not expose a newly created table before its WAL
      +/// group is durable (Question 4).
      +#[test]
      +fn tables_does_not_expose_unconfirmed_table() {
      +    let env = SimEnv::new(9, SimConfig::default());
      +    let e = env.clone();
      +    let listed = env
      +        .block_on(async move {
      +            let c = Config {
      +                checkpoints: crate::store::Checkpoints::OFF,
      +                ..config()
      +            };
      +            create(e.clone(), c.geometry, &c.budget).await.unwrap();
      +            let db = Database::open(e.clone(), c).await.unwrap();
      +            let listed = {
      +                let mut creating = std::pin::pin!(db.create_table(schema()));
      +                std::future::poll_fn(|cx| {
      +                    // First poll appends `system::ADD` to `SYSTEM_ROOT` and
      +                    // suspends inside `wal.wait_durable`.
      +                    assert!(creating.as_mut().poll(cx).is_pending());
      +                    std::task::Poll::Ready(())
      +                })
      +                .await;
      +                db.tables().await.unwrap().len()
      +            };
      +            listed
      +        })
      +        .unwrap();
      +    env.crash();
      +    let e = env.clone();
      +    let survived = env
      +        .block_on(async move {
      +            let db = Database::open(e, config()).await.unwrap();
      +            let count = db.tables().await.unwrap().len();
      +            db.close().await.unwrap();
      +            count
      +        })
      +        .unwrap();
      +    assert!(
      +        listed == 0 || survived == listed,
      +        "Database::tables() returned {listed} unconfirmed table(s), then crash left {survived}"
      +    );
      +}
      +
      +/// Kills and crashes at every I/O across `add_page` and `commit`: any empty
      +/// hot page left behind is reused (even when the next row needs a different
      +/// layout), row IDs have no gaps, and `verify` finds no leaked page
      +/// (Questions 1, 2 and 5).
      +#[test]
      +fn kill_and_crash_after_add_page_reuses_empty_page_without_gaps() {
      +    use columnite_sys::sim::DiskFaults;
      +
      +    let wide = Schema {
      +        version: 1,
      +        columns: vec![column(DataType::Text, false); 7],
      +        // Non-unique so `conflict` does not preload the index leaf; `commit`
      +        // then suspends on loading it right after `add_page`'s group finishes.
      +        indexes: vec![index(&[(0, false)], false)],
      +    };
      +    let mut reused_empty = 0;
      +    for use_kill in [false, true] {
      +        for cut in 1..=12_u64 {
      +            let env = SimEnv::new(100 + cut, SimConfig::default());
      +            {
      +                let (e, s) = (env.clone(), wide.clone());
      +                env.block_on(async move {
      +                    let db = start(&e).await;
      +                    let _ = db.create_table(s).await.unwrap();
      +                    db.close().await.unwrap();
      +                })
      +                .unwrap();
      +            }
      +            {
      +                let (e, s) = (env.clone(), wide.clone());
      +                let _ = env.block_on(async move {
      +                    let db = Database::open(e.clone(), config()).await.unwrap();
      +                    let t = db.table(TableId::new(1), &s).await.unwrap();
      +                    let base_io = e.sim_disk().io_count();
      +                    e.sim_disk().set_faults(DiskFaults {
      +                        crash_after_io: Some(base_io + cut),
      +                        torn_ppm: 500_000,
      +                        ..DiskFaults::default()
      +                    });
      +                    // A concurrent waiter on another operation triggers group
      +                    // commit while `t.insert` is suspended loading the index
      +                    // leaf between `add_page` and `commit`.
      +                    let wal = db.store().wal().clone();
      +                    let e2 = e.clone();
      +                    let _flusher = e.spawn(async move {
      +                        for _ in 0..8 {
      +                            let pos = wal.insert_position();
      +                            let _ = wal.wait_durable(pos).await;
      +                            e2.sleep(std::time::Duration::from_nanos(1)).await;
      +                        }
      +                    });
      +                    let small = vec![Datum::Text("a".into()); 7];
      +                    if let Ok(u) = t.insert(&small).await {
      +                        let _ = t.confirm(u).await;
      +                    }
      +                });
      +            }
      +            if use_kill {
      +                env.kill();
      +            } else {
      +                env.crash();
      +            }
      +            env.sim_disk().set_faults(DiskFaults::default());
      +
      +            let (e, s) = (env.clone(), wide.clone());
      +            let empty_hit = env
      +                .block_on(async move {
      +                    let db = Database::open(e.clone(), config()).await.unwrap();
      +                    let table = db.table(TableId::new(1), &s).await.unwrap();
      +                    let before = rows(&table).await;
      +                    let summary_before = checked(&db).await.unwrap();
      +                    // 1 system root + 2 tree roots = 3 pages without hot pages;
      +                    // 4 pages with 0 rows means `add_page` survived alone.
      +                    let empty_page_present = before.is_empty() && summary_before.pages == 4;
      +
      +                    let mut big = vec![Datum::Text("z".repeat(2048).into()); 7];
      +                    big[0] = Datum::Text("z".repeat(1900).into());
      +                    let id = insert(&table, &big).await.unwrap();
      +                    assert_eq!(id, RowId::new(before.len() as u64 + 1));
      +
      +                    let after = rows(&table).await;
      +                    let ids: Vec<u64> = after.iter().map(|(r, _)| r.get()).collect();
      +                    let expected: Vec<u64> = (1..=after.len() as u64).collect();
      +                    assert_eq!(ids, expected, "gap in row IDs at cut={cut} kill={use_kill}");
      +
      +                    db.checkpoint().await.unwrap();
      +                    let cluster_id = db.store().log().cluster_id;
      +                    let end = db.store().wal().insert_position();
      +                    drop(table);
      +                    db.close().await.unwrap();
      +                    let report = crate::verify::verify(&e, cluster_id, end).await.unwrap();
      +                    assert_eq!(report.tables.pages, 3 + after.len() as u64);
      +                    empty_page_present
      +                })
      +                .unwrap();
      +            reused_empty += usize::from(empty_hit);
      +        }
      +    }
      +    assert!(
      +        reused_empty > 0,
      +        "sweep never landed between add_page and commit"
      +    );
      +}
      +
      +/// Two tasks concurrently insert the same unique key while a third deletes the
      +/// row holding it, with index leaf page misses in a minimum-sized pool
      +/// (`MAX_PINS` frames). At most one live row ever holds the key (Question 3).
      +#[test]
      +fn concurrent_unique_inserts_and_delete_under_eviction() {
      +    run(|e| async move {
      +        // 51 frames lets three 3-index writers (`3 * pins(3) = 51`) hold pool
      +        // permits concurrently while >120 database pages force real evictions.
      +        let c = Config {
      +            max_frames: 51,
      +            ..config()
      +        };
      +        create(e.clone(), c.geometry, &c.budget).await.unwrap();
      +        let db = Database::open(e.clone(), c).await.unwrap();
      +        let table = db.create_table(schema()).await.unwrap();
      +        let pad = "p".repeat(1400);
      +        let target = row(42, &format!("target{pad}"), Some(3.25));
      +        let mut holder = insert(&table, &target).await.unwrap();
      +        for n in 100..360 {
      +            insert(&table, &row(n, &format!("{n}{pad}"), Some(f64::from(n))))
      +                .await
      +                .unwrap();
      +        }
      +        db.checkpoint().await.unwrap();
      +        let (mut acked, mut refused) = (0_usize, 0_usize);
      +
      +        for round in 0..15 {
      +            if round % 3 == 0 {
      +                // Also test two concurrent inserts after the holder was deleted
      +                // and its leaves evicted from the pool.
      +                let u = table.delete(holder).await.unwrap();
      +                assert!(table.confirm(u).await.unwrap());
      +            }
      +            // Sweep >51 clean background pages to evict `target`'s leaves.
      +            let _ = rows(&table).await;
      +            let mut cursor = Some(Vec::new());
      +            while let Some(from) = cursor.take() {
      +                let batch = table.scan_index(1, &from).await.unwrap();
      +                cursor.clone_from(&batch.peek().next);
      +            }
      +
      +            let (t1, r1) = (table.clone(), target.clone());
      +            let (t2, r2) = (table.clone(), target.clone());
      +            let t3 = table.clone();
      +            let c_del = (round % 3 != 0).then(|| {
      +                e.spawn(async move {
      +                    let u = t3.delete(holder).await.unwrap();
      +                    t3.confirm(u).await.unwrap()
      +                })
      +            });
      +            let a = e.spawn(async move { insert(&t1, &r1).await });
      +            let b = e.spawn(async move { insert(&t2, &r2).await });
      +
      +            if let Some(c_del) = c_del {
      +                assert!(c_del.await);
      +            }
      +            let (ra, rb) = (a.await, b.await);
      +            for res in [ra, rb] {
      +                match res {
      +                    Ok(_) => acked += 1,
      +                    Err(TableError::Unique { .. }) => refused += 1,
      +                    Err(other) => panic!("unexpected error: {other}"),
      +                }
      +            }
      +
      +            let live: Vec<(RowId, Row)> = rows(&table)
      +                .await
      +                .into_iter()
      +                .filter(|(_, r)| r[0] == Datum::Int4(42))
      +                .collect();
      +            assert!(live.len() <= 1, "duplicate unique key acknowledged: {}", live.len());
      +            holder = match live.first() {
      +                Some((id, _)) => *id,
      +                None => insert(&table, &target).await.unwrap(),
      +            };
      +        }
      +        assert!(acked > 0 && refused > 0, "acked={acked} refused={refused}");
      +        checked(&db).await.unwrap();
      +        drop(table);
      +        db.close().await.unwrap();
      +    });
      +}
      +
      +/// An update that grows a `Text` column to `MAX_VALUE` (2,048 bytes) in a full
      +/// page of a table with 16 indexes and 2,032-byte keys (`MAX_KEY` = 2,040 with
      +/// the row ID), touching 34 existing pages with full page images under
      +/// `MIN_LOG_BUFFER` (1 MiB) and `MAX_PINS` (43 frames) (Questions 8 and 9).
      +#[test]
      +fn largest_moving_update_with_16_indexes_at_min_limits() {
      +    run(|e| async move {
      +        let mut columns = vec![column(DataType::Text, false)];
      +        columns.extend((0..16).map(|_| column(DataType::Int2, false)));
      +        columns.push(column(DataType::Text, false));
      +        let indexes = (0..16)
      +            .map(|i| index(&[(0, i % 2 == 0), (1 + i, false)], true))
      +            .collect();
      +        let max_schema = Schema {
      +            version: 1,
      +            columns,
      +            indexes,
      +        };
      +        let make_row = |ch: char, n: i16, extra: usize| {
      +            // 2,026 ASCII bytes -> 2,029 encoded bytes; Int2 -> 3 encoded bytes;
      +            // total key = 2,032 bytes (+ 8-byte RowId = 2,040 == MAX_KEY).
      +            let mut r = vec![Datum::Text(ch.to_string().repeat(2026).into())];
      +            r.extend((0..16).map(|i| Datum::Int2(n * 32 + i)));
      +            r.push(Datum::Text("g".repeat(extra).into()));
      +            r
      +        };
      +        for idx in 0..16 {
      +            assert_eq!(max_schema.key(idx, &make_row('a', 0, 0)).unwrap().len(), 2032);
      +        }
      +
      +        let db = start(&e).await;
      +        let table = db.create_table(max_schema.clone()).await.unwrap();
      +        // 7 rows fill Page 1; 5 `'y'` rows + 2 `'b'`/`'d'` rows fill Page 2
      +        // and open Page 3 while filling index 15's rightmost (`'m'..'y'`) leaf
      +        // to 6 entries + 1 low fence (14,316 bytes), so moving `FIRST_ROW` to
      +        // `'z'` splits index 15's leaf inside `commit` with 32 pins held.
      +        for n in 0..7_i16 {
      +            let ch = char::from(b'a' + u8::try_from(n * 2).unwrap());
      +            insert(&table, &make_row(ch, n, 0)).await.unwrap();
      +        }
      +        for n in 7..12_i16 {
      +            insert(&table, &make_row('y', n, 0)).await.unwrap();
      +        }
      +        insert(&table, &make_row('b', 12, 0)).await.unwrap();
      +        insert(&table, &make_row('d', 13, 0)).await.unwrap();
      +        // Force every one of the 34 pages touched next to log a full page image.
      +        db.checkpoint().await.unwrap();
      +
      +        let updates = [
      +            (0, Datum::Text("z".repeat(2026).into())),
      +            (17, Datum::Text("g".repeat(2048).into())),
      +        ];
      +        let moved_id = update(&table, FIRST_ROW, &updates)
      +            .await
      +            .unwrap()
      +            .unwrap();
      +        assert_ne!(moved_id, FIRST_ROW, "row did not move out of full page");
      +        assert_eq!(get(&table, FIRST_ROW).await, None);
      +        assert_eq!(get(&table, moved_id).await.unwrap()[17], updates[1].1);
      +
      +        let summary = checked(&db).await.unwrap();
      +        assert_eq!((summary.indexes, summary.rows), (16, 14));
      +        db.checkpoint().await.unwrap();
      +        let cluster_id = db.store().log().cluster_id;
      +        let end = db.store().wal().insert_position();
      +        drop(table);
      +        db.close().await.unwrap();
      +        let report = crate::verify::verify(&e, cluster_id, end).await.unwrap();
      +        assert_eq!(report.tables.rows, 14);
      +    });
      +}
      diff --git a/crates/storage/src/system.rs b/crates/storage/src/system.rs
      index 3b21d2d..7980717 100644
      --- a/crates/storage/src/system.rs
      +++ b/crates/storage/src/system.rs
      @@ -266,4 +266,20 @@ mod tests {
                   );
               }
           }
      +
      +    #[test]
      +    fn init_over_dirty_untyped_image_is_refused_or_readable() {
      +        let mut bytes = vec![0; PAGE_SIZE];
      +        let mut page = PageMut::empty(&mut bytes, SYSTEM_ROOT).unwrap();
      +        // A crafted `Base::Image` in redo can have `page_type == None` (byte 4
      +        // zero) while `count` (bytes 28..30) is non-zero.
      +        page.set_count(5);
      +        page.put_u32(44, 0xDEAD_BEEF);
      +        if apply(change(INIT, &[]), &mut page) {
      +            assert!(
      +                System::read(page.as_page()).is_some(),
      +                "system::apply accepted INIT and left an unreadable SystemRoot"
      +            );
      +        }
      +    }
       }
      diff --git a/testing/sim/src/table.rs b/testing/sim/src/table.rs
      index 0fe07c6..4f29f76 100644
      --- a/testing/sim/src/table.rs
      +++ b/testing/sim/src/table.rs
      @@ -912,4 +912,92 @@ mod tests {
               assert!(sum.refused > 1000 && sum.moved > 150, "{sum:?}");
               assert!(sum.pages > 3000 && sum.verified == 150, "{sum:?}");
           }
      +
      +    #[test]
      +    fn deleted_row_id_reused_after_crash_is_rejected() {
      +        let env = SimEnv::new(7, SimConfig::default());
      +        let geometry = Geometry::new(1 << 20).unwrap();
      +        let world = Rc::new(World {
      +            env: env.clone(),
      +            config: Config {
      +                geometry,
      +                log_buffer: MIN_LOG_BUFFER,
      +                budget: MemoryBudget::root("table-test", Limit::Unlimited),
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
      +        let (e, budget) = (env.clone(), world.config.budget.clone());
      +        env.block_on(async move { create(e, geometry, &budget).await.unwrap() })
      +            .unwrap();
      +        let id2 = {
      +            let (e, w) = (env.clone(), Rc::clone(&world));
      +            env.block_on(async move {
      +                let db = Database::open(e, w.config.clone()).await.unwrap();
      +                let table = w.compare(&db).await.ok().unwrap();
      +                let cols = w.schema.columns.len();
      +                let r1: Row = (0..cols).map(|c| w.value(c)).collect();
      +                let u1 = table.insert(&r1).await.unwrap();
      +                let id1 = *u1.peek();
      +                w.new_id(id1).ok().unwrap();
      +                w.changed(&table, &u1, vec![(id1, Some(r1))])
      +                    .await
      +                    .ok()
      +                    .unwrap();
      +
      +                // Second row with distinct values if needed; keep trying until
      +                // unique indexes accept it.
      +                let (u2, r2) = loop {
      +                    let candidate: Row = (0..cols).map(|c| w.value(c)).collect();
      +                    if let Ok(u2) = table.insert(&candidate).await {
      +                        break (u2, candidate);
      +                    }
      +                };
      +                let id2 = *u2.peek();
      +                w.new_id(id2).ok().unwrap();
      +                w.changed(&table, &u2, vec![(id2, Some(r2))])
      +                    .await
      +                    .ok()
      +                    .unwrap();
      +
      +                // Delete `id2` and confirm durability before the crash.
      +                let del = table.delete(id2).await.unwrap();
      +                assert!(*del.peek());
      +                w.changed(&table, &del, vec![(id2, None)])
      +                    .await
      +                    .ok()
      +                    .unwrap();
      +                db.close().await.unwrap();
      +                id2
      +            })
      +            .unwrap()
      +        };
      +        env.crash();
      +        let (e, w) = (env.clone(), Rc::clone(&world));
      +        let reused = env
      +            .block_on(async move {
      +                let db = Database::open(e, w.config.clone()).await.unwrap();
      +                let _table = w.compare(&db).await.ok().unwrap();
      +                // Simulate a buggy engine giving out `id2` again after recovery.
      +                let res = w.new_id(id2).is_err();
      +                db.close().await.unwrap();
      +                res
      +            })
      +            .unwrap();
      +        assert!(
      +            reused,
      +            "checker failed to reject acknowledged RowId({id2}) re-issued after crash"
      +        );
      +    }
       }
    ──────
    5. Limits

    • Out-of-scope dependencies assumed correct: Per the brief, I did not audit WAL segment durability/recovery internals (crates/wal beyond credit.rs charge arithmetic), B+tree split/search correctness beyond tree.rs and node::apply, or crates/storage/src/check.rs
    and verify.rs (step 11).
    • Physical 1018^2 mapping boundary pin count: I verified SPLIT_PINS (3 + ALLOCATION_PINS = 9) analytically against crates/buffer/src/pool/mapping.rs:24 and tested index-15 splits inside commit with 32 pins held, but did not allocate > 1,036,324 pages in a single
    test to trigger a three-level mapping boundary simultaneously with an index-15 root split.
    • Simulation seed budget: I ran 1,000 seeds of columnite-sim --profile sim -- table --from 0 --seeds 1000 (0 failures) rather than the multi-hour ten-million-seed gate.
    • Rule 1 confirmation: I followed Rule 1 strictly. Before and during this review, I read only the brief, docs/review/s4-review-prompt.md, the design/format documents named by the brief, and the workspace source/test files; I did not read docs/review/reports/,
    docs/review/audits/, commit messages, or git history (git log, git show), and all non-test code remains unmodified and uncommitted.
````

## Disposition

All eight findings were confirmed by reading the code and by the reviewer's tests; the fixes are on `phase1-close`, and P1-A22
states the rules under "Damaged pages of rows (review 10A)". They went through an EGM review (`egm-design`,
`egm-inventive-catalyst`, `egm-zoom-out`), which replaced the draft's checks in the table, parallel to those of `apply`, with one
plan per record that both call; P1-A22 records the outcome.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 inflated `GARBAGE` or another directory: records are logged, then the pool panics | Fixed, for every way a record can be refused rather than these two: each hot record is a plan with every check and a change that cannot fail on the planned page. The table asks the plan (`hot::accepts`) inside its write group, before anything is logged, on the pages as they are then; COMPACT followed by INSERT or UPDATE is tried on a copy. COMPACT refuses sizes that do not add up. | `ed86c7b` |
| F2 an older page with fewer columns: index out of bounds | Fixed: every read of a page of rows checks its directory (count, types, nullability) and schema version against the table's, O(columns); a page made for another schema is damage in Phase 1. | `ed86c7b` |
| F3 `base + slot` overflows | Fixed: a page opens only if *base* is at least 1 and *base* + *capacity* does not overflow, so the last slot's ID is below `RowId::MAX`; INIT refuses such a base. Every addition of the table is bounded by that. | `ed86c7b` |
| F4 `Database::tables` lists a table before it is durable | Fixed as suggested: it waits until the system root's page LSN is durable. `create_table` also adds the table to the open tables only after its wait. | `ed86c7b` |
| F5 system INIT over a dirty image; hot INIT over foreign pages | Fixed: system INIT only on page 1 without a type, clearing flags, count and body; hot INIT only on a page without a type or an empty page of the same owner, with count 0. | `ed86c7b` |
| F6 the checker forgets deleted row IDs after a crash | Fixed: it keeps the highest row ID of the shortest prefix of changes that matches the recovered state, and of the earlier openings. Negative answers of get, delete and update are now checked against the changes they may have seen; a get that answers "none" with position 0 fails 69 of 300 seeds. Index scans are not: an index entry does not change with the columns outside its key, so its leaf may rightly be older than the row's last change. | `ed86c7b` |
| F7 duplicate UPDATE columns, INIT without columns or with base 0, unused null bits, changes before a refusal | Fixed: all refused, and every record is checked whole before the page changes (the plans). | `ed86c7b` |
| F8 `problem` misses overlaps and capacity 0; `System::read` misses header and reserved bytes; no schema version at opening; `Limits` text | Fixed: `problem` finds overlapping live values, nulls that refer to bytes, and pages without slots; `System::read` checks owner, flags, bytes 40..64, the bytes after the list and roots above page 1; the version is part of the schema check, at opening too. The `Limits` message names `memory_limit`, the setting a user changes; its hint now does too instead of `max_frames`. | `ed86c7b` |

The reviewer's ten tests are kept (`92109a6`). Changes: the test of `base` near `u64::MAX` expects the damage when the table is
opened, since its last page is read then; the test of `Database::tables` returns its count directly, for clippy; the checker's
test sets the fields that the checker has on `phase1-close` (`opened`, and the new `kept`). On `64f466d`, before the fixes, six
of the reviewer's tests failed as in the report, and the checker's test did not compile for the missing field; on `92109a6` all
pass. `747a2d4` adds a test of pages of another schema version, older and last.
