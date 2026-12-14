# Phase 1 broad review, lens B, part 1 (security and errors), commit 55edbfc

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [milestone.md](../phase-1/milestone.md), lens B, part 1
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  Phase 1 Review — Lens B, Part 1: Security and Errors (Q8, Q9, Q10)
    1. Verdict
    reject
    Multiple blocking defects exist under /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/docs/review/phase-1/milestone.md:130-131:

    1. A checksum-valid damaged B+tree index leaf causes an unconditional panic (panic = "abort" in [profile.release], /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/Cargo.toml:94) inside Table::update after partial page/WAL mutation.
    2. Checksum-valid SPACE counter damage causes Permit::allocate to assign an already-mapped slot to a second PageId, issuing overlapping concurrent O_DIRECT writes to the same file sectors (panicking in SimDisk / tearing pages on Linux) and overwriting SYSTEM_ROOT
    on disk.
    3. A high mapped PageId or Slot triggers 125–512 MiB of unbudgeted Bits vector allocation per handle outside MemoryBudget.
    4. Pool::redo trusts the 32-bit slot in WAL page records without checking the mapping, allowing a crafted WAL record to overwrite SYSTEM_ROOT on checkpoint or pass columnitectl check (status: ok, exit 0) at Slot::MAX (~64 TiB, where ext4 servers fail with EFBIG).
    ──────
    2. Findings

    F1. Panic (abort) and half-applied change on checksum-valid unsorted or partially damaged B+tree index leaf during Table::update
    • Severity: Blocking (Q8, Q9; violates P1-A21/P1-A22)
    • Location: /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/table.rs:985-1017, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/btree/src/tree.rs:286-290, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/btree/src/tree.rs:324-329,
    /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/btree/src/node.rs:99-129.
    • Scenario: Node::open checks only the 64-byte header, not slot bounds or key order (Node::problem runs only on splits and columnitectl check, unlike Table::whole for hot-row pages). Suppose an index leaf of 4 entries [10, 50, 80, 90] has its slot directory
    permuted to [50, 80, 10, 90] with a valid CRC32C, and a client runs table.update(row_10, &[(0, Int4(5))]) where old and new keys share that leaf:
        1. Table::commit pre-checks tree.place(L, 10, 0) at count = 4: binary search probes mid = 2 (10 == 10) and returns found: true.
        2. Table::commit pre-checks tree.place(L, 5, space) at count = 4: probes mid = 2 -> 1 -> 0 and returns found: false, index: 0.
        3. Inside Pool::with_write, Table::commit mutates the hot-row page and calls tree.write to insert 5 at index 0, shifting the leaf to [5, 50, 80, 10, 90] (count = 5).
        4. Table::commit calls tree.erase_key(w, L, 10) (/Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/table.rs:1016). At count = 5, binary search probes mid = 2 (80 > 10) -> mid = 1 (50 > 10) -> mid = 0 (5 < 10), returns found: false, and
        Tree::erase panics at /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/btree/src/tree.rs:287 ("there is nothing to erase"). Similarly, an out-of-bounds slot offset at index 3 of [10, 20, 50, BAD, 80] is unprobed at count = 5 (mid = 2 -> 4) and probed at
        count = 6 (mid = 3) after inserting 90, panicking at /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/btree/src/tree.rs:326 ("a leaf that was checked has changed"). Additionally, Table::insert on [50, 80, 90, 10] misses 10 in Table::conflict and logs a
        duplicate unique key, adding damage.
    • Evidence: Test review_update_on_unsorted_checksum_valid_index_leaf_must_not_panic fails on unchanged code with panicked at crates/btree/src/tree.rs:287:9: there is nothing to erase.
    • Suggested fix: Validate each B+tree node with Node::problem() once when first loaded/used for lookups or mutations (tracking a bounded per-frame flag on Frame inside Pool, rather than an unbounded PageId bitmap), so any unsorted or out-of-bounds slot directory
    returns TreeError::Damaged (XX001) before Pool::with_write logs or mutates anything.
    F2. Checksum-valid damaged SPACE.next_slot causes Permit::allocate to alias an active slot, trigger concurrent overlapping writes, and overwrite SYSTEM_ROOT
    • Severity: Blocking (Q8, Q9; violates P1-A22 "no record adds damage" and non-overlapping O_DIRECT write invariant)
    • Location: /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/buffer/src/mapping.rs:91-103, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/buffer/src/pool/mapping.rs:248-289,
    /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/buffer/src/pool.rs:889-931.
    • Scenario: mapping::counters checks only id in 1..=END and slot in 3..=END_SLOT (not even id < slot). If SPACE (Slot(1)) has checksum-valid damage setting next_slot = 3 (where SYSTEM_ROOT, PageId(1), is already mapped) while next_id = 6 is free in node(1, 0), db.
    create_table calls Permit::allocate:
        1. map checks only that PageId(6) is unmapped in node(1, 0); neither allocate nor Permit::create checks whether Slot(3) is already bound to another frame or mapped page.
        2. Pool::with_new logs RM_MAPPING::SET mapping PageId(6) to Slot(3) (adding a two-ID-to-one-slot corruption record), and create_table dirties both PageId(6) and PageId(1) (SYSTEM_ROOT), both having frame.slot == Slot(3).
        3. Two of Pool's 4 background writers concurrently flush PageId(1) and PageId(6) to sectors 12..16 (Slot(3)), panicking in SimDisk::check_overlap and racing/overwriting SYSTEM_ROOT on Linux UringDisk.
    • Evidence: Test review_damaged_space_slot_counter_must_not_overwrite_system_root fails on unchanged code with panicked at crates/sys/src/sim/disk.rs:227:13: overlapping in-flight disk operations on sectors 12..16 and 12..16.
    • Suggested fix: Track slots: HashMap<Slot, usize> in Pool's State alongside table: HashMap<PageId, usize> so Permit::create and Permit::load reject any duplicate Slot binding with PoolError::Mapping, enforce id < slot in mapping::counters, and guard against
    already-mapped slots < next_slot.
    F3. Unbudgeted 125.8 MiB–512 MiB Bits allocations from sparse PageId / Slot values bypass MemoryBudget

    • Severity: Blocking (Q8; violates rule M6 and memory.limit)
    • Location: /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/check.rs:30-56, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/table.rs:349, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/table.rs:466-471,
    /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/verify.rs:138-140.
    • Scenario: Bits::insert(n) calls self.words.resize((n / 64) + 1, 0) outside MemoryBudget. A 176 KiB pages/main.db (11 slots total: 1 page at each of the 3 mapping levels) can validly map a hot-row page to PageId(END - 1) (1_054_957_871). Touching that row in
    Table::update or Table::delete calls Table::whole -> checked.insert(1_054_957_871), allocating 125.8 MiB (131,869,736 bytes) per Table handle (Database::table creates a fresh Bits on every call, and one 16 KiB SYSTEM_ROOT holds up to 1,016 tables = up to 127.8 GiB
    unbudgeted). Likewise, Reader::take in verify.rs:139 indexes Bits by 32-bit Slot, allocating up to 512 MiB on a sparse file.
    • Evidence: Test review_high_mapped_page_id_must_respect_memory_budget fails on unchanged code: on a 176 KiB page file under an 8 MiB MemoryBudget (budget.used() = 4 MiB), RSS grows by 125 MiB.
    • Suggested fix: Move the "whole format verified" bit onto each resident Frame in Pool (O(1) per cached frame, 0 extra allocation, automatically cleared on eviction and resealed only after passing), and in verify reject next_slot > file_slots before sizing bitmaps
    (or reserve Bits / hash-set capacity from MemoryBudget bounded by next_id / next_slot).
    F4. Pool::redo trusts unverified slot in WAL records, overwriting mapped pages on disk and letting columnitectl check report ok on corrupt logs
    • Severity: Blocking (Q8, Q9, cross-cutting Q6; also differs between debug and release builds)
    • Location: /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/buffer/src/pool.rs:1106-1197, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/buffer/src/change.rs:101-119,
    /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/verify.rs:187-210.
    • Scenario: Every WAL page record carries (page_id, slot, base) in its 16-byte prefix. When base is Base::Empty or Base::Image, Pool::redo (/Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/buffer/src/pool.rs:1119) calls permit.create(id, slot) verbatim
    without checking id == SPACE => slot == Slot(1), id == node(3, 0) => slot == Slot(2), or that (id, slot) agrees with the mapping:
        • Overwriting intact pages: A single valid-CRC WAL record for unmapped PageId(99) with slot = Slot(3) (SYSTEM_ROOT's mapped slot) passes Database::open; on checkpoint, Pool flushes PageId(99) into Slot(3), destroying SYSTEM_ROOT on disk (PageError::WrongPage {
        expected: 1, found: 99 }).
        • check says ok, ext4 server fails: If the WAL record specifies slot = Slot::MAX (4_294_967_295, ~64 TiB offset), Overlay stores 4 blocks in its BTreeMap, verify checks only next_slot <= file_slots and walks 1..next_id, and columnitectl check exits 0 (status:
        ok), whereas a real server on ext4 (16 TiB max file size) fails writeback at ~64 TiB with EFBIG.
        • Debug vs. release divergence: Lines 1151-1159 gate state.redone (rejecting first-record Base::Page and slot changes for a PageId) behind #[cfg(debug_assertions)], compiling this corruption check out of --release binaries.
    • Evidence: Tests review_wal_record_aliasing_existing_slot_must_fail_redo and review_unmapped_high_slot_wal_record_must_not_pass_check both fail on unchanged code.
    • Suggested fix: Remove #[cfg(debug_assertions)] on redone (bounding its memory or checking via the mapping), verify fixed slots for SPACE and node(3, 0), and at the end of recovery verify that every redone PageId is mapped to its frame.slot and id < counters.
    next_id before attaching the WAL or writing back dirty frames.
    F5. Unbounded CPU/I/O stalls and FIFO open hang on crafted data directories
    • Severity: High (Q8)
    • Location: /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/verify.rs:113-118, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/create.rs:306-338,
    /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/tools/columnitectl/src/check.rs:74.
    • Scenario:
        1. In Reader::read (/Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/verify.rs:114-118), a single bad checksum triggers (1..slots).filter(...).filter_map(Slot::new) into PageCodec::sealed_for, where slots = disk.len(file) / 16384. On a 0-
        block sparse pages/main.db truncated to i64::MAX (or grown to 64 TiB in Overlay via F4), this computes 2^32 - 1 full 16 KiB CRC32C hashes (64 TiB hashed) and iterates 5.6 * 10^14 times past Slot::MAX (days of CPU stall).
        2. In create::is_unused (/Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/create.rs:320-330), unlike page_file_unused (line 348), size is not capped at MAX_SEGMENT_SIZE (1 GiB); an 8 EiB sparse wal/0000000000000001.tmp beside MANIFEST.new
        loops in 1 MiB reads across 8 EiB.
        3. In columnitectl::check_with (/Volumes/WD-Blue/Projects/columnite-p1-broad-b1/tools/columnitectl/src/check.rs:74), File::open(root) omits O_DIRECTORY | O_NOFOLLOW (unlike UringRuntime::new at
        /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/sys/src/uring/mod.rs:647), blocking indefinitely if root is a FIFO.
    • Evidence: Static code traces at the cited lines.
    • Suggested fix: Cap sealed_for search in verify.rs (e.g., slots.min(next_slot) and at most a small diagnostic scan threshold), return Ok(false) in create::is_unused when disk.len(file) > MAX_SEGMENT_SIZE, and open root in columnitectl check with O_DIRECTORY |
    O_NOFOLLOW on Unix.

    F6. VerifyError erases 0A000 (FEATURE_NOT_SUPPORTED) on newer page formats, causing columnitectl check to exit 3 (damaged) instead of 1
    • Severity: High (Q10)
    • Location: /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/verify.rs:66-73, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/verify.rs:128, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/verify.rs:194,
    /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/tools/columnitectl/src/check.rs:98-105.
    • Scenario: PageError::sqlstate() (/Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/buffer/src/page.rs:643-649) maps UnknownFormat { format: 2.., .. } and UnknownFileFormat(2..) to SqlState::FEATURE_NOT_SUPPORTED (0A000). On a cleanly closed database,
    Database::open does not read SYSTEM_ROOT, B+tree nodes, or hot-row pages; columnitectl check then runs verify(), which stringifies PageError into VerifyError::Fault (verify.rs:128, 194). VerifyError::sqlstate() unconditionally maps Fault to
    SqlState::DATA_CORRUPTED (XX001), so columnitectl check prints status: damaged and exits 3 instead of 1.
    • Evidence: Test review_newer_page_format_must_exit_unable_not_damaged fails on unchanged code: Database reports 0A000, while columnitectl check exits 3 (status: damaged).
    • Suggested fix: Add VerifyError::Unsupported { page: Option<PageId>, problem: String } (mapping to SqlState::FEATURE_NOT_SUPPORTED with the upgrade hint) when e.is_unsupported() is true in verify.rs:128 and verify.rs:194.
    F7. User-facing error hints name nonexistent settings (memory_limit, log_buffer), and lower-layer SQLSTATEs misclassify last-page schema damage (XX000) and write-time ENOSPC (58030)

    • Severity: Medium (Q9, Q10)
    • Location: /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/base/src/memory.rs:327, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/buffer/src/pool/error.rs:129, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/buffer/src/pool/error.rs:149,
    /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/table.rs:200, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/table.rs:232, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/table.rs:246,
    /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/table.rs:410-416, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/base/src/config.rs:187-242.
    • Scenario:
        1. Config accepts only server.listen, server.data_dir, memory.limit, and log.level (config.rs:187-242). Yet OutOfBudget::hint, PoolError::hint, and TableError::Limits tell users to raise memory_limit (rejected by Config::from_toml and columnitectl check-config
        --set), and TableError::Limits names log_buffer, which is not a Config key at all.
        2. In a multi-page table whose first hot-row page matches schema and whose last hot-row page has checksum-valid corruption in its schema_version or column directory, Database::table -> Table::find_end (table.rs:413-415) returns TableError::Schema
        (SqlState::INTERNAL_ERROR, XX000), whereas identical corruption on any earlier page returns TableError::Damaged (XX001, table.rs:447-449).
        3. On CoW/thin-provisioned storage (Btrfs/ZFS), SysError::NoSpace during write_at on pages/main.db is wrapped in PoolError::Io, which hardcodes SqlState::IO_ERROR (58030, pool/error.rs:129) instead of preserving SysError::NoSpace -> SqlState::DISK_FULL (53100)
        as ManifestError::Io does (manifests.rs:214-217).
    • Evidence: Test review_error_hints_must_name_configurable_settings fails on unchanged code; Table::find_end behavior is also visible in existing test assertion database/tests.rs:1216.
    • Suggested fix: Rename memory_limit to memory.limit in hints and drop log_buffer (or expose wal.log_buffer in Config); in Table::find_end, cross-check the first hot-row page on mismatch (returning TableError::Damaged when pages of one table disagree); in
    PoolError::Io / StoreError::PageFile, map cause: SysError::NoSpace to SqlState::DISK_FULL.
    ──────
    3. Answers
    • Q8: yes — crafted or checksum-valid damaged bytes can trigger a panic/abort in Table::update (crates/btree/src/tree.rs:287, crates/storage/src/table.rs:1016) and overlapping-write panic via damaged SPACE counters (crates/buffer/src/pool/mapping.rs:269,
    crates/sys/src/sim/disk.rs:227), 125–512 MiB unbudgeted Bits allocations per handle (crates/storage/src/check.rs:48-50, crates/storage/src/table.rs:468, crates/storage/src/verify.rs:139), and multi-day sparse-file loops or FIFO open hangs
    (crates/storage/src/verify.rs:114-118, crates/storage/src/create.rs:323, tools/columnitectl/src/check.rs:74); no out-of-buffer read or write outside data_dir was found due to #![forbid(unsafe_code)], AlignedBuf bounds (crates/sys/src/buf.rs:78-115), openat2
    RESOLVE_BENEATH|RESOLVE_NO_SYMLINKS|RESOLVE_NO_XDEV (crates/sys/src/uring/disk.rs:37-40), and read-only Overlay (tools/columnitectl/src/check/overlay.rs:135-157).
    • Q9: no — although the four named read paths return XX001 (slot aliasing via PageCodec::verify at crates/buffer/src/page.rs:448-452, foreign-tree child via Tree::node at crates/btree/src/tree.rs:210, hot-row root via Node::open at crates/btree/src/node.rs:100-104,
    and foreign-table hot page via Table::read_any at crates/storage/src/table.rs:496), whole write/recovery paths violate all three promises: Table::update panics after mutating pages (crates/btree/src/tree.rs:287), Permit::allocate on damaged SPACE.next_slot logs
    slot-aliasing records and overwrites SYSTEM_ROOT (crates/buffer/src/pool/mapping.rs:248-270), Pool::redo trusts unverified WAL record slots and overwrites mapped pages (crates/buffer/src/pool.rs:1119), and Table::find_end returns XX000 on a damaged last hot page
    (crates/storage/src/table.rs:413-415).
    • Q10: no — VerifyError collapses PageError::UnknownFormat(2..) (0A000) into XX001 so columnitectl check exits 3 ("damaged") instead of 1 ("could not check") (crates/storage/src/verify.rs:68-71, tools/columnitectl/src/check.rs:100-102), hints instruct users to
    change unconfigurable settings memory_limit and log_buffer (crates/base/src/memory.rs:327, crates/buffer/src/pool/error.rs:149, crates/storage/src/table.rs:200,246 vs crates/base/src/config.rs:187-242), Table::find_end maps last-page schema corruption to XX000
    (crates/storage/src/table.rs:232,414), and PoolError::Io maps write-time NoSpace to 58030 rather than 53100 (crates/buffer/src/pool/error.rs:129), though disk-full is never confused with XX001 damage.
    ──────
    4. Tests
    All tests reside in /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/database/tests.rs and /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/tools/columnitectl/src/check/tests.rs and were run with cargo test -p columnite-storage --lib <name> and
    cargo test -p columnitectl --lib <name>. Seven tests fail directly on the unchanged code (exposing F1–F4, F6, F7); the eighth passes on unchanged code and fails under a reverted 1-line mutation.

    1. database::tests::review_update_on_unsorted_checksum_valid_index_leaf_must_not_panic
        • Tries: Permutes 3 slot offsets in a 4-entry B+tree index leaf ([10, 50, 80, 90] -> [50, 80, 10, 90]), reseals CRC32C, reopens Database, and calls table.update(FIRST_ROW, &[(0, Datum::Int4(5))]), expecting XX001 without panic.
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'database::tests::review_update_on_unsorted_checksum_valid_index_leaf_must_not_panic' (45197) panicked at crates/btree/src/tree.rs:287:9:
          there is nothing to erase
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 117 filtered out; finished in 0.06s

    2. database::tests::review_high_mapped_page_id_must_respect_memory_budget
        • Tries: Maps row 2 of a 176 KiB pages/main.db (11 slots) to PageId(END - 1) (1_054_957_871), opens Database under an 8 MiB MemoryBudget, updates rows via two Table handles, and asserts RSS growth stays <= 32 MiB.
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'database::tests::review_high_mapped_page_id_must_respect_memory_budget' (45339) panicked at crates/storage/src/database/tests.rs:1778:9:
          unbudgeted allocation: RSS grew by 125 MiB under an 8 MiB MemoryBudget (budget.used() = 4 MiB) from two Table handles on a 176 KiB page file
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 117 filtered out; finished in 0.09s
    3. database::tests::review_damaged_space_slot_counter_must_not_overwrite_system_root
        • Tries: Corrupts SPACE.next_slot to 3 (SYSTEM_ROOT's slot) with valid CRC32C, reopens Database, and calls db.create_table(schema()), asserting either XX001 refusal or an intact SYSTEM_ROOT.
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'database::tests::review_damaged_space_slot_counter_must_not_overwrite_system_root' (45386) panicked at crates/sys/src/sim/disk.rs:227:13:
          overlapping in-flight disk operations on sectors 12..16 and 12..16: the engine must order them
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 117 filtered out; finished in 0.03s
    4. database::tests::review_wal_record_aliasing_existing_slot_must_fail_redo
        • Tries: Appends one valid-CRC WAL group at manifest.anchor.end initializing unmapped PageId(99) with slot = 3 (SYSTEM_ROOT's slot), opens Database, checkpoints, and reopens to verify SYSTEM_ROOT was either protected by XX001 redo refusal or left intact.
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'database::tests::review_wal_record_aliasing_existing_slot_must_fail_redo' (45406) panicked at crates/storage/src/database/tests.rs:1924:74:
          called `Result::unwrap()` on an `Err` value: Store(Pages(Page { id: PageId(1), slot: Slot(3), error: WrongPage { expected: PageId(1), found: PageId(99) } }))
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 117 filtered out; finished in 0.05s
    5. database::tests::review_error_hints_must_name_configurable_settings
        • Tries: Feeds the setting names referenced in OutOfBudget, PoolError::TooManyPins, and TableError::Limits hints (memory_limit, log_buffer) into columnite_base::config::Config::set.
        • Mutation: None needed — fails on unchanged code (exit code 101):
          thread 'database::tests::review_error_hints_must_name_configurable_settings' (45427) panicked at crates/storage/src/database/tests.rs:1961:17:
          OutOfBudget hint `reduce the query's working set or raise memory_limit` tells user to change `memory_limit`, which Config::set rejects with: configuration: expected `section.key=value`
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 117 filtered out; finished in 0.00s
    6. database::tests::review_cross_layer_checksum_valid_damage_returns_xx001
        • Tries: Exercises all four named Q9 cross-layer checksum-valid damage cases (two PageIds mapped to one Slot, B+tree inner child owned by another tree, SYSTEM_ROOT naming a HotRow page as tree root, and row-ID tree entry naming another table's HotRow page),
        asserting XX001.
        • Unchanged run (exit code 0):
          test database::tests::review_cross_layer_checksum_valid_damage_returns_xx001 ... ok
          test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 117 filtered out; finished in 0.08s
        • 1-line mutation (reverted): In /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/storage/src/table.rs:496, change page.owner() == owner to owner == owner (exit code 101):
          thread 'database::tests::review_cross_layer_checksum_valid_damage_returns_xx001' (46813) panicked at crates/storage/src/database/tests.rs:2100:37:
          called `Result::unwrap_err()` on an `Ok` value: Unconfirmed { value: Some([Int4(100), Text("other_table"), Null]), lsn: Lsn(1687608) }
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 117 filtered out; finished in 0.11s
    7. check::tests::review_newer_page_format_must_exit_unable_not_damaged
        • Tries: Seals a hot-row page with format = 2, confirms Database classifies it as 0A000 (FEATURE_NOT_SUPPORTED), and asserts columnitectl check exits 1 rather than 3.
        • Mutation: None needed — fails on unchanged code (exit code 101):
          assertion `left == right` failed: engine reported 0A000 FEATURE_NOT_SUPPORTED (page 4 in slot 8 of pages/main.db: unknown hot-row page format 2), yet check exited ExitCode(unix_exit_status(3)):
          pages/main.db: page 4: slot 8: unknown hot-row page format 2
          status: damaged
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 49 filtered out; finished in 2.87s

    8. check::tests::review_unmapped_high_slot_wal_record_must_not_pass_check
        • Tries: Appends one valid-CRC WAL group initializing unmapped PageId(99_999) at Slot::MAX (4_294_967_295) and asserts columnitectl check exits 3 (damaged).
        • Mutation: None needed — fails on unchanged code (exit code 101):
          assertion `left == right` failed: check returned ExitCode(unix_exit_status(0)) on a corrupt WAL record writing unmapped PageId(99999) to Slot::MAX:
          status: ok
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 49 filtered out; finished in 2.79s
    Full Test git diff

      diff --git a/crates/storage/src/database/tests.rs b/crates/storage/src/database/tests.rs
      index ce23c2a..76bc1fa 100644
      --- a/crates/storage/src/database/tests.rs
      +++ b/crates/storage/src/database/tests.rs
      @@ -1549,3 +1549,558 @@ fn worst_case_move_concurrent_unique_and_crash_after_add_page() {
           })
           .unwrap();
       }
      +
      +#[test]
      +fn review_update_on_unsorted_checksum_valid_index_leaf_must_not_panic() {
      +    run(|e| async move {
      +        let db = start(&e).await;
      +        let table = db.create_table(schema()).await.unwrap();
      +        for (k, s) in [(10, "a"), (50, "b"), (80, "c"), (90, "d")] {
      +            insert(&table, &row(k, s, None)).await.unwrap();
      +        }
      +        db.checkpoint().await.unwrap();
      +        let cluster_id = db.store().log().cluster_id;
      +        let idx0_root = db.tables().await.unwrap().remove(0).indexes[0].1;
      +        drop(table);
      +        db.close().await.unwrap();
      +
      +        // Permute the first 3 slot offsets in index 0's leaf from sorted
      +        // `[10, 50, 80, 90]` to `[50, 80, 10, 90]` and reseal with a valid CRC32C.
      +        tamper_page_where(
      +            &e,
      +            cluster_id,
      +            |h, _| h.page_id == idx0_root,
      +            |bytes| {
      +                assert_eq!(u16::from_le_bytes([bytes[28], bytes[29]]), 4);
      +                let s0 = [bytes[64], bytes[65]];
      +                let s1 = [bytes[66], bytes[67]];
      +                let s2 = [bytes[68], bytes[69]];
      +                bytes[64..66].copy_from_slice(&s1);
      +                bytes[66..68].copy_from_slice(&s2);
      +                bytes[68..70].copy_from_slice(&s0);
      +            },
      +        )
      +        .await;
      +
      +        let db = Database::open(e.clone(), config()).await.unwrap();
      +        let table = db.table(TableId::new(1), &schema()).await.unwrap();
      +        let res = table.update(FIRST_ROW, &[(0, Datum::Int4(5))]).await;
      +        assert_eq!(
      +            res.expect_err("unsorted index leaf must be rejected as XX001")
      +                .sqlstate(),
      +            SqlState::DATA_CORRUPTED
      +        );
      +        drop(table);
      +        db.close().await.unwrap();
      +    });
      +}
      +
      +fn current_rss_kib() -> u64 {
      +    let pid = std::process::id().to_string();
      +    let out = std::process::Command::new("ps")
      +        .args(["-o", "rss=", "-p", &pid])
      +        .output()
      +        .unwrap();
      +    String::from_utf8(out.stdout)
      +        .unwrap()
      +        .trim()
      +        .parse()
      +        .unwrap()
      +}
      +
      +async fn read_slot(e: &SimEnv, slot: u64) -> Vec<u8> {
      +    use columnite_base::id::Slot;
      +    use columnite_buffer::page::slot_offset;
      +    use columnite_sys::buf::AlignedBuf;
      +    use columnite_sys::{Disk, Env};
      +
      +    let disk = e.disk();
      +    let f = disk.open("pages/main.db").await.unwrap();
      +    let (r, buf) = disk
      +        .read_at(
      +            f,
      +            slot_offset(Slot::new(slot).unwrap()),
      +            AlignedBuf::zeroed(PAGE_SIZE),
      +        )
      +        .await;
      +    assert_eq!(r.unwrap(), PAGE_SIZE);
      +    disk.close(f).await.unwrap();
      +    buf.to_vec()
      +}
      +
      +async fn write_sealed(
      +    e: &SimEnv,
      +    codec: &columnite_buffer::page::PageCodec,
      +    slot: u64,
      +    mut page: Vec<u8>,
      +) {
      +    use columnite_base::id::Slot;
      +    use columnite_buffer::page::slot_offset;
      +    use columnite_sys::buf::AlignedBuf;
      +    use columnite_sys::{Disk, Env};
      +
      +    let disk = e.disk();
      +    let f = disk.open("pages/main.db").await.unwrap();
      +    let s = Slot::new(slot).unwrap();
      +    codec.seal(s, &mut page);
      +    let (w, _) = disk
      +        .write_at(f, slot_offset(s), AlignedBuf::from_slice(&page))
      +        .await;
      +    assert_eq!(w.unwrap(), PAGE_SIZE);
      +    disk.fsync(f).await.unwrap();
      +    disk.close(f).await.unwrap();
      +}
      +
      +async fn craft_high_hot_page(e: &SimEnv, cluster_id: [u8; 16], lsn: Lsn, high_id: PageId) {
      +    use columnite_buffer::access::PageMut;
      +    use columnite_buffer::change::Change;
      +    use columnite_buffer::mapping::{END, FANOUT, node};
      +    use columnite_buffer::page::{PageCodec, PageHeader, PageType};
      +
      +    let codec = PageCodec::new(cluster_id);
      +    let stamp_lsn = |mut bytes: Vec<u8>| {
      +        bytes[8..16].copy_from_slice(&lsn.get().to_le_bytes());
      +        bytes
      +    };
      +    let put_entry = |page: &mut [u8], idx: u64, slot: u64| {
      +        let at = 32 + 16 * usize::try_from(idx).unwrap();
      +        page[at..at + 8].copy_from_slice(&(slot | (1_u64 << 48)).to_le_bytes());
      +    };
      +    let make_map_page = |id: PageId, idx: u64, slot: u64| {
      +        let mut page = vec![0u8; PAGE_SIZE];
      +        PageHeader::new(PageType::Mapping, id, Owner::SYSTEM).write_to(&mut page);
      +        put_entry(&mut page, idx, slot);
      +        stamp_lsn(page)
      +    };
      +
      +    let l2_idx = high_id.get() / (FANOUT * FANOUT);
      +    let l1_num = high_id.get() / FANOUT;
      +    let mut root_bytes = read_slot(e, 2).await;
      +    put_entry(&mut root_bytes, l2_idx, 8);
      +    write_sealed(e, &codec, 2, stamp_lsn(root_bytes)).await;
      +    write_sealed(
      +        e,
      +        &codec,
      +        8,
      +        make_map_page(node(2, l2_idx), l1_num % FANOUT, 9),
      +    )
      +    .await;
      +    write_sealed(
      +        e,
      +        &codec,
      +        9,
      +        make_map_page(node(1, l1_num), high_id.get() % FANOUT, 10),
      +    )
      +    .await;
      +
      +    let mut hot_bytes = vec![0u8; PAGE_SIZE];
      +    let owner = Owner::table(TableId::new(1)).unwrap();
      +    let cols = [column(DataType::Int4, false)];
      +    let mut pm = PageMut::empty(&mut hot_bytes, high_id).unwrap();
      +    assert!(crate::database::hot::apply(
      +        Change {
      +            rm: crate::database::hot::RM_HOT,
      +            kind: crate::database::hot::INIT,
      +            body: &crate::database::hot::init_body(owner, 1, RowId::new(2), 4, &cols),
      +        },
      +        &mut pm,
      +    ));
      +    assert!(crate::database::hot::apply(
      +        Change {
      +            rm: crate::database::hot::RM_HOT,
      +            kind: crate::database::hot::INSERT,
      +            body: &crate::database::hot::insert_body(0, &[Datum::Int4(20)]),
      +        },
      +        &mut pm,
      +    ));
      +    write_sealed(e, &codec, 10, stamp_lsn(hot_bytes)).await;
      +
      +    let mut space_bytes = read_slot(e, 1).await;
      +    space_bytes[32..40].copy_from_slice(&END.to_le_bytes());
      +    space_bytes[40..48].copy_from_slice(&11_u64.to_le_bytes());
      +    write_sealed(e, &codec, 1, stamp_lsn(space_bytes)).await;
      +}
      +
      +#[test]
      +fn review_high_mapped_page_id_must_respect_memory_budget() {
      +    use columnite_buffer::mapping::END;
      +
      +    run(|e| async move {
      +        let s = Schema {
      +            version: 1,
      +            columns: vec![column(DataType::Int4, false)],
      +            indexes: vec![],
      +        };
      +        let db = start(&e).await;
      +        let table = db.create_table(s.clone()).await.unwrap();
      +        insert(&table, &[Datum::Int4(10)]).await.unwrap();
      +        db.checkpoint().await.unwrap();
      +
      +        let roots = db.tables().await.unwrap().remove(0);
      +        let high_id = PageId::new(END - 1);
      +        let pool = db.store().pool().clone();
      +        let row_tree = Tree::new(pool.clone(), roots.rows, Owner::table(roots.table).unwrap());
      +        let permit = pool.permit(SPLIT_PINS).await.unwrap();
      +        let mut target_val = 1_u64.to_le_bytes().to_vec();
      +        target_val.extend_from_slice(&high_id.get().to_le_bytes());
      +        row_tree
      +            .put(&permit, &2_u64.to_be_bytes(), &target_val)
      +            .await
      +            .unwrap();
      +        drop(permit);
      +        db.checkpoint().await.unwrap();
      +        let cluster_id = db.store().log().cluster_id;
      +        let lsn = db.store().wal().insert_position();
      +        drop(table);
      +        db.close().await.unwrap();
      +
      +        craft_high_hot_page(&e, cluster_id, lsn, high_id).await;
      +
      +        let budget = MemoryBudget::root("strict_8mib", Limit::Bytes(8 << 20));
      +        let bounded_cfg = Config {
      +            budget: budget.clone(),
      +            ..config()
      +        };
      +        let db = Database::open(e.clone(), bounded_cfg).await.unwrap();
      +        let rss_before = current_rss_kib();
      +
      +        let mut handles = Vec::new();
      +        for _ in 0..2 {
      +            let t = db.table(TableId::new(1), &s).await.unwrap();
      +            let _ = t.update(FIRST_ROW, &[(0, Datum::Int4(11))]).await;
      +            let _ = t.update(RowId::new(2), &[(0, Datum::Int4(21))]).await;
      +            handles.push(t);
      +        }
      +
      +        let rss_after = current_rss_kib();
      +        let rss_growth_mib = rss_after.saturating_sub(rss_before) / 1024;
      +        let budgeted_mib = budget.used() / (1 << 20);
      +        assert!(
      +            rss_growth_mib <= 32,
      +            "unbudgeted allocation: RSS grew by {rss_growth_mib} MiB under an 8 MiB MemoryBudget \
      +             (budget.used() = {budgeted_mib} MiB) from two Table handles on a 176 KiB page file"
      +        );
      +        drop(handles);
      +        db.close().await.unwrap();
      +    });
      +}
      +
      +#[test]
      +fn review_damaged_space_slot_counter_must_not_overwrite_system_root() {
      +    run(|e| async move {
      +        let db = start(&e).await;
      +        let table = db.create_table(schema()).await.unwrap();
      +        insert(&table, &row(1, "one", None)).await.unwrap();
      +        db.checkpoint().await.unwrap();
      +        let cluster_id = db.store().log().cluster_id;
      +        drop(table);
      +        db.close().await.unwrap();
      +
      +        // Corrupt `SPACE`'s `next_slot` (bytes 40..48 of slot 1) back to 3,
      +        // which is `SYSTEM_ROOT`'s mapped slot, and reseal slot 1.
      +        tamper_page_where(
      +            &e,
      +            cluster_id,
      +            |h, _| h.page_id == columnite_buffer::mapping::SPACE,
      +            |bytes| {
      +                bytes[40..48].copy_from_slice(&3_u64.to_le_bytes());
      +            },
      +        )
      +        .await;
      +
      +        let db = Database::open(e.clone(), config()).await.unwrap();
      +        match db.create_table(schema()).await {
      +            Err(err) => {
      +                assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "{err}");
      +                db.close().await.unwrap();
      +            }
      +            Ok(second) => {
      +                drop(second);
      +                db.checkpoint().await.unwrap();
      +                db.close().await.unwrap();
      +                let reopened = Database::open(e.clone(), config()).await.unwrap();
      +                let tables = reopened
      +                    .tables()
      +                    .await
      +                    .expect("allocation overwrote SYSTEM_ROOT's slot on disk, adding damage");
      +                assert_eq!(tables.len(), 2);
      +                reopened.close().await.unwrap();
      +            }
      +        }
      +    });
      +}
      +
      +#[test]
      +fn review_wal_record_aliasing_existing_slot_must_fail_redo() {
      +    use columnite_sys::buf::AlignedBuf;
      +    use columnite_sys::io::{read_all, write_all};
      +    use columnite_sys::{Disk, Env};
      +    use columnite_wal::record::{RecordHeader, Seed, stamp};
      +    use columnite_wal::segment::file_name;
      +
      +    run(|e| async move {
      +        let db = start(&e).await;
      +        let table = db.create_table(schema()).await.unwrap();
      +        insert(&table, &row(1, "intact", None)).await.unwrap();
      +        db.checkpoint().await.unwrap();
      +        drop(table);
      +        db.close().await.unwrap();
      +
      +        let disk = e.disk();
      +        let mut manifest = None::<crate::manifest::Manifest>;
      +        for name in crate::manifests::FILES {
      +            let mf = disk.open(name).await.unwrap();
      +            let mlen = usize::try_from(disk.len(mf).await.unwrap()).unwrap();
      +            let (mut io, mut mbytes) = (AlignedBuf::zeroed(4096), Vec::new());
      +            read_all(disk, mf, 0, mlen, &mut io, &mut mbytes)
      +                .await
      +                .unwrap();
      +            disk.close(mf).await.unwrap();
      +            let decoded = crate::manifest::Manifest::decode(&mbytes).unwrap();
      +            if manifest
      +                .as_ref()
      +                .is_none_or(|m| decoded.sequence > m.sequence)
      +            {
      +                manifest = Some(decoded);
      +            }
      +        }
      +        let manifest = manifest.unwrap();
      +
      +        let owner = Owner::table(TableId::new(1)).unwrap();
      +        let cols = [column(DataType::Int4, false)];
      +        let init = crate::database::hot::init_body(owner, 1, RowId::new(100), 4, &cols);
      +        let mut rec_body = Vec::new();
      +        rec_body.extend_from_slice(&99_u64.to_le_bytes());
      +        rec_body.extend_from_slice(&3_u32.to_le_bytes());
      +        rec_body.extend_from_slice(&1_u32.to_le_bytes());
      +        rec_body.extend_from_slice(&init);
      +
      +        let hdr = RecordHeader {
      +            rm: crate::database::hot::RM_HOT,
      +            kind: crate::database::hot::INIT,
      +            group_end: true,
      +            page_images: false,
      +            space: 0,
      +            txn: None,
      +        };
      +        let mut rec = Vec::new();
      +        hdr.append_to(&rec_body, &mut rec).unwrap();
      +        let start_lsn = manifest.anchor.end;
      +        stamp(
      +            Seed::new(&manifest.log),
      +            &mut rec,
      +            start_lsn,
      +            manifest.anchor.crc,
      +            start_lsn,
      +        );
      +
      +        let (seg_no, seg_off) = manifest.log.geometry.locate(start_lsn);
      +        let seg_path = format!("wal/{}", file_name(seg_no));
      +        let sf = disk.open(&seg_path).await.unwrap();
      +        let slen = usize::try_from(disk.len(sf).await.unwrap()).unwrap();
      +        let (mut sio, mut sbytes) = (AlignedBuf::zeroed(1 << 16), Vec::new());
      +        read_all(disk, sf, 0, slen, &mut sio, &mut sbytes)
      +            .await
      +            .unwrap();
      +        sbytes[seg_off..seg_off + rec.len()].copy_from_slice(&rec);
      +        write_all(
      +            disk,
      +            &|| Ok(sf),
      +            &|err| err,
      +            0,
      +            AlignedBuf::from_slice(&sbytes),
      +        )
      +        .await
      +        .0
      +        .unwrap();
      +        disk.fsync(sf).await.unwrap();
      +        disk.close(sf).await.unwrap();
      +
      +        match Database::open(e.clone(), config()).await {
      +            Err(err) => assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "{err}"),
      +            Ok(db) => {
      +                db.checkpoint().await.unwrap();
      +                db.close().await.unwrap();
      +                let reopened = Database::open(e.clone(), config()).await.unwrap();
      +                let tables = reopened
      +                    .tables()
      +                    .await
      +                    .expect("Pool::redo trusted WAL record slot=3 and overwrote SYSTEM_ROOT");
      +                assert_eq!(tables.len(), 1);
      +                reopened.close().await.unwrap();
      +            }
      +        }
      +    });
      +}
      +
      +#[test]
      +fn review_error_hints_must_name_configurable_settings() {
      +    use columnite_base::config::Config as UserConfig;
      +    use columnite_base::memory::OutOfBudget;
      +
      +    let oom = OutOfBudget {
      +        budget: "pool",
      +        requested: 16384,
      +        limit: 16384,
      +        used: 16384,
      +    };
      +    let hints = [
      +        ("OutOfBudget", oom.hint().unwrap()),
      +        (
      +            "PoolError::TooManyPins",
      +            PoolError::TooManyPins(44).hint().unwrap(),
      +        ),
      +        ("TableError::Limits", TableError::Limits.hint().unwrap()),
      +    ];
      +
      +    for (source, hint) in hints {
      +        for (mentioned, sample_value) in [("memory_limit", "512MiB"), ("log_buffer", "2MiB")] {
      +            if hint.contains(mentioned) {
      +                let mut cfg = UserConfig::default();
      +                let res = cfg.set(&format!("{mentioned}={sample_value}"));
      +                assert!(
      +                    res.is_ok(),
      +                    "{source} hint `{hint}` tells user to change `{mentioned}`, \
      +                     which Config::set rejects with: {}",
      +                    res.unwrap_err()
      +                );
      +            }
      +        }
      +    }
      +}
      +
      +async fn find_table_hot_page(e: &SimEnv, orig_leaf: &[u8], table: TableId) -> PageId {
      +    use columnite_buffer::mapping::entry;
      +    use columnite_buffer::page::{PageHeader, PageType};
      +
      +    for pid in 2..64_u64 {
      +        if let Ok(Some(s)) = entry(
      +            columnite_buffer::access::Page::from_bytes(orig_leaf).unwrap(),
      +            pid,
      +        ) {
      +            let p = read_slot(e, s.get()).await;
      +            if let Ok(h) = PageHeader::read_from(&p)
      +                && h.page_type == PageType::HotRow
      +                && h.owner == Owner::table(table).unwrap()
      +            {
      +                return h.page_id;
      +            }
      +        }
      +    }
      +    panic!("expected hot-row page for {table:?}");
      +}
      +
      +fn map_slot(bytes: &[u8], idx: u64) -> u64 {
      +    let page = columnite_buffer::access::Page::from_bytes(bytes).unwrap();
      +    columnite_buffer::mapping::entry(page, idx)
      +        .unwrap()
      +        .unwrap()
      +        .get()
      +}
      +
      +#[test]
      +fn review_cross_layer_checksum_valid_damage_returns_xx001() {
      +    use columnite_buffer::mapping::node;
      +    use columnite_buffer::page::{PageCodec, PageHeader, PageType};
      +
      +    run(|e| async move {
      +        let db = start(&e).await;
      +        let t1 = db.create_table(schema()).await.unwrap();
      +        let pad = "p".repeat(1500);
      +        for n in 0..40 {
      +            insert(&t1, &row(n, &format!("{n}{pad}"), Some(f64::from(n))))
      +                .await
      +                .unwrap();
      +        }
      +        let t2 = db.create_table(schema()).await.unwrap();
      +        insert(&t2, &row(100, "other_table", None)).await.unwrap();
      +        db.checkpoint().await.unwrap();
      +        let codec = PageCodec::new(db.store().log().cluster_id);
      +        let all_roots = db.tables().await.unwrap();
      +        let (r1, r2) = (&all_roots[0], &all_roots[1]);
      +        drop((t1, t2));
      +        db.close().await.unwrap();
      +
      +        let l2_slot = map_slot(&read_slot(&e, 2).await, 0);
      +        let leaf_slot = map_slot(&read_slot(&e, l2_slot).await, 0);
      +        let orig_leaf = read_slot(&e, leaf_slot).await;
      +        let slot_of = |pid: PageId| map_slot(&orig_leaf, pid.get());
      +
      +        // 1. Mapping page points two PageIds (`r2.rows` and `r1.rows`) at the same slot.
      +        let mut leaf = orig_leaf.clone();
      +        let off_src = 32 + 16 * usize::try_from(r1.rows.get()).unwrap();
      +        let off_dst = 32 + 16 * usize::try_from(r2.rows.get()).unwrap();
      +        leaf.copy_within(off_src..off_src + 16, off_dst);
      +        assert_eq!(PageHeader::read_from(&leaf).unwrap().page_id, node(1, 0));
      +        write_sealed(&e, &codec, leaf_slot, leaf).await;
      +        let db = Database::open(e.clone(), config()).await.unwrap();
      +        let err = db.table(r2.table, &schema()).await.err().unwrap();
      +        assert_eq!(err.sqlstate(), SqlState::DATA_CORRUPTED, "case 1: {err}");
      +        db.close().await.unwrap();
      +        write_sealed(&e, &codec, leaf_slot, orig_leaf.clone()).await;
      +
      +        // 2. B+tree inner node whose child points to `r2.rows` (owned by another tree).
      +        let inner_slot = slot_of(r1.indexes[1].1);
      +        let orig_inner = read_slot(&e, inner_slot).await;
      +        assert_eq!(orig_inner[4], PageType::BtreeInner as u8);
      +        let mut damaged_inner = orig_inner.clone();
      +        let e0 = usize::from(u16::from_le_bytes([damaged_inner[64], damaged_inner[65]]));
      +        let klen = usize::from(u16::from_le_bytes([
      +            damaged_inner[e0],
      +            damaged_inner[e0 + 1],
      +        ]));
      +        damaged_inner[e0 + 4 + klen..e0 + 12 + klen].copy_from_slice(&r2.rows.get().to_le_bytes());
      +        write_sealed(&e, &codec, inner_slot, damaged_inner).await;
      +        let db = Database::open(e.clone(), config()).await.unwrap();
      +        let t1 = db.table(r1.table, &schema()).await.unwrap();
      +        assert_eq!(
      +            t1.scan_index(1, &[]).await.unwrap_err().sqlstate(),
      +            SqlState::DATA_CORRUPTED
      +        );
      +        drop(t1);
      +        db.close().await.unwrap();
      +        write_sealed(&e, &codec, inner_slot, orig_inner).await;
      +
      +        // 3. SYSTEM_ROOT names a HotRow page (`t2_hot_id`) as table 2's row-ID tree root.
      +        let t2_hot_id = find_table_hot_page(&e, &orig_leaf, r2.table).await;
      +        let sys_slot = slot_of(crate::system::SYSTEM_ROOT);
      +        let orig_sys = read_slot(&e, sys_slot).await;
      +        let mut damaged_sys = orig_sys.clone();
      +        let needle = r2.rows.get().to_le_bytes();
      +        let pos = damaged_sys[64..]
      +            .windows(8)
      +            .position(|w| w == needle)
      +            .unwrap()
      +            + 64;
      +        damaged_sys[pos..pos + 8].copy_from_slice(&t2_hot_id.get().to_le_bytes());
      +        write_sealed(&e, &codec, sys_slot, damaged_sys).await;
      +        let db = Database::open(e.clone(), config()).await.unwrap();
      +        assert_eq!(
      +            db.table(r2.table, &schema())
      +                .await
      +                .err()
      +                .unwrap()
      +                .sqlstate(),
      +            SqlState::DATA_CORRUPTED
      +        );
      +        db.close().await.unwrap();
      +        write_sealed(&e, &codec, sys_slot, orig_sys).await;
      +
      +        // 4. Table 1's row-ID tree entry for `FIRST_ROW` points to `t2_hot_id` (owned by table 2).
      +        let db = Database::open(e.clone(), config()).await.unwrap();
      +        let pool = db.store().pool().clone();
      +        let tree = Tree::new(pool.clone(), r1.rows, Owner::table(r1.table).unwrap());
      +        let permit = pool.permit(SPLIT_PINS).await.unwrap();
      +        let mut val = 1_u64.to_le_bytes().to_vec();
      +        val.extend_from_slice(&t2_hot_id.get().to_le_bytes());
      +        tree.put(&permit, &1_u64.to_be_bytes(), &val).await.unwrap();
      +        drop(permit);
      +        let t1 = db.table(r1.table, &schema()).await.unwrap();
      +        assert_eq!(
      +            t1.get(FIRST_ROW).await.unwrap_err().sqlstate(),
      +            SqlState::DATA_CORRUPTED
      +        );
      +        drop(t1);
      +        db.close().await.unwrap();
      +    });
      +}
      diff --git a/tools/columnitectl/src/check/tests.rs b/tools/columnitectl/src/check/tests.rs
      index 704452d..7a0122f 100644
      --- a/tools/columnitectl/src/check/tests.rs
      +++ b/tools/columnitectl/src/check/tests.rs
      @@ -898,3 +898,139 @@ fn overlay_refuses_rename_over_existing_directory() {
               })
               .unwrap();
       }
      +
      +#[test]
      +fn review_newer_page_format_must_exit_unable_not_damaged() {
      +    use columnite_base::id::Slot;
      +    use columnite_storage::table::FIRST_ROW;
      +
      +    let directory = database(false);
      +    let manifest = super::manifest(&directory.0).unwrap().0.unwrap();
      +    let codec = PageCodec::new(manifest.log.cluster_id);
      +
      +    // Stamp a hot-row page (`type == 5`) with newer page format `2` (bytes 6..8)
      +    // and reseal with a valid CRC32C.
      +    let mut patched = false;
      +    directory.edit(PAGE_FILE, |bytes| {
      +        for (slot, page) in (0u64..).zip(bytes.chunks_mut(PAGE_SIZE)).skip(3) {
      +            if page[4] == 5 && !patched {
      +                page[6..8].copy_from_slice(&2_u16.to_le_bytes());
      +                codec.seal(Slot::new(slot).unwrap(), page);
      +                patched = true;
      +            }
      +        }
      +    });
      +    assert!(patched, "expected at least one hot-row page");
      +
      +    // 1. Confirm `Database` / `Pool` classifies reading this page as `0A000`
      +    //    (`FEATURE_NOT_SUPPORTED`), distinguishing a newer format from `XX001` damage.
      +    let srv_env = OverlayEnv::new(&directory.0, MAX_OVERLAY).unwrap();
      +    let srv_cfg = Config {
      +        geometry: manifest.log.geometry,
      +        log_buffer: MIN_LOG_BUFFER,
      +        budget: MemoryBudget::root("srv", Limit::Unlimited),
      +        max_frames: FRAMES,
      +        grow_by: 1 << 20,
      +        apply: |_, _| false,
      +        checkpoints: Checkpoints::OFF,
      +    };
      +    let schema = Schema {
      +        version: 1,
      +        columns: vec![Column {
      +            data_type: DataType::Int8,
      +            nullable: false,
      +        }],
      +        indexes: vec![IndexSchema {
      +            columns: vec![(0, false)],
      +            unique: true,
      +        }],
      +    };
      +    let srv_err = srv_env
      +        .run({
      +            let e = srv_env.clone();
      +            async move {
      +                let db = Database::open(e, srv_cfg).await.unwrap();
      +                let roots = db.tables().await.unwrap().remove(0);
      +                let table = db.table(roots.table, &schema).await?;
      +                let mut from = Some(FIRST_ROW);
      +                while let Some(next) = from {
      +                    let batch = table.scan(next).await?;
      +                    from = batch.peek().next;
      +                }
      +                Ok::<_, columnite_storage::table::TableError>(())
      +            }
      +        })
      +        .unwrap()
      +        .unwrap_err();
      +    assert_eq!(
      +        srv_err.sqlstate(),
      +        SqlState::FEATURE_NOT_SUPPORTED,
      +        "{srv_err}"
      +    );
      +
      +    // 2. `columnitectl check` must exit 1 ("could not check"), not 3 ("damaged").
      +    let (out, code) = directory.check();
      +    assert_eq!(
      +        code,
      +        ExitCode::from(1),
      +        "engine reported 0A000 FEATURE_NOT_SUPPORTED ({srv_err}), yet check exited {code:?}:\n{out}"
      +    );
      +}
      +
      +#[test]
      +fn review_unmapped_high_slot_wal_record_must_not_pass_check() {
      +    use columnite_base::id::{RowId, Slot, TableId};
      +    use columnite_buffer::page::Owner;
      +    use columnite_hot::page::{INIT as HOT_INIT, RM_HOT, init_body};
      +    use columnite_wal::record::{RecordHeader, Seed, stamp};
      +    use columnite_wal::segment::file_name;
      +
      +    let directory = database(false);
      +    let manifest = super::manifest(&directory.0).unwrap().0.unwrap();
      +
      +    // Append one valid-CRC WAL group at `manifest.anchor.end` for unmapped
      +    // `PageId(99_999)` claiming `Slot::MAX` (`4_294_967_295`, ~64 TiB offset).
      +    let owner = Owner::table(TableId::new(1)).unwrap();
      +    let cols = [Column {
      +        data_type: DataType::Int8,
      +        nullable: false,
      +    }];
      +    let init = init_body(owner, 1, RowId::new(999_999), 4, &cols);
      +    let mut body = Vec::new();
      +    body.extend_from_slice(&99_999_u64.to_le_bytes());
      +    body.extend_from_slice(&u32::try_from(Slot::MAX.get()).unwrap().to_le_bytes());
      +    body.extend_from_slice(&1_u32.to_le_bytes()); // Base::Empty
      +    body.extend_from_slice(&init);
      +
      +    let hdr = RecordHeader {
      +        rm: RM_HOT,
      +        kind: HOT_INIT,
      +        group_end: true,
      +        page_images: false,
      +        space: 0,
      +        txn: None,
      +    };
      +    let mut rec = Vec::new();
      +    hdr.append_to(&body, &mut rec).unwrap();
      +    let start_lsn = manifest.anchor.end;
      +    stamp(
      +        Seed::new(&manifest.log),
      +        &mut rec,
      +        start_lsn,
      +        manifest.anchor.crc,
      +        start_lsn,
      +    );
      +
      +    let (seg_no, seg_off) = manifest.log.geometry.locate(start_lsn);
      +    let seg_rel = format!("wal/{}", file_name(seg_no));
      +    directory.edit(&seg_rel, |bytes| {
      +        bytes[seg_off..seg_off + rec.len()].copy_from_slice(&rec);
      +    });
      +
      +    let (out, code) = directory.check();
      +    assert_eq!(
      +        code,
      +        ExitCode::from(3),
      +        "check returned {code:?} on a corrupt WAL record writing unmapped PageId(99999) to Slot::MAX:\n{out}"
      +    );
      +}
    ──────
    5. Limits

    • Linux io_uring / openat2 dynamic execution: Running COLUMNITE_TARGET_VOLUME=columnite-target-review-broad-b1 sh docker/test.sh ... on this macOS host failed because the Docker daemon was not running at unix:///Users/alpha/.docker/run/docker.sock. Consequently,
    UringRuntime and UringDisk (/Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/sys/src/uring/mod.rs, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/sys/src/uring/disk.rs, /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/sys/src/uring/ring.rs)
    were audited by static code trace only rather than live Linux kernel execution.
    • LibFuzzer targets: cargo +nightly fuzz campaigns under testing/fuzz were not executed; targeted deterministic adversarial tests on SimEnv and real filesystem directories via columnitectl were used instead.
    • L4 server binary: /Volumes/WD-Blue/Projects/columnite-p1-broad-b1/crates/server/src/lib.rs implements only --help/--version in Phase 1, so server-side engine behavior was verified at the columnite_storage::database::Database boundary as scoped by the brief.
    • Rule 1 confirmation: I confirm that I followed Rule 1 strictly — I read only the code, the brief, and the design/format documents named in the brief, and did not read docs/review/reports/, docs/review/audits/, commit messages, or commit diffs (git log, git show).
    Production code remains completely unmodified and uncommitted.

  ─────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
````

## Disposition

All seven failing tests of the reviewer failed on `phase1-close` (`27ebac6`) as reported. The fixes are in
`3039673`; P1-A22 states the rules under "Broad review B1", after two rounds of EGM review (design, inventive
catalyst, zoom-out, codebase details). The second round followed a flaw that the scenario `pages` found in the
first outcome: redo read mapping pages that a crash may have torn.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 a leaf that passes its checksum with slots out of order makes an update panic | Fixed: the pool checks the format of every page that comes into memory, from the file or from an image in redo, through a hook the database sets (B+tree nodes, pages of rows, system root); a broken page fails the read as XX001. Redo also refuses an inner entry whose child is 0. | `3039673` |
| F2 a damaged next slot gives a slot in use to a new page | Fixed, by the exact check that the design reviewer proposed instead of the suggested map of slots: the highest slot in use is that of the last page, its leaf or the page above it, and `allocate` refuses counters below it. A path that is not mapped counts nothing (test databases begin at high IDs); P1-A22 names the limit. | `3039673` |
| F3 the bitmap per table grows outside the budget | Fixed with F1: the check before an update in place and its bitmap are gone. `verify`'s bitmap of slots stays and is documented: an offline tool, one bit per 16 KiB the file claims. | `3039673` |
| F4 redo trusts the slot of a page record | Fixed: a group logs the mapping's records first; redo creates a new page only at the slot that an entry of its group gave it, gives no slot to two pages, and restores an image only at a slot in the file that holds no intact page of another ID. The debug-only map stays. | `3039673` |
| F5 unbounded loops and a FIFO | Fixed: `verify` looks for a misplaced page only below the next slot, a WAL file larger than a segment is not one a creation left, `columnitectl check` opens the directory with `O_NOFOLLOW` and `O_DIRECTORY`. | `3039673` |
| F6 a newer page format makes the check exit 3 | Fixed as suggested: `VerifyError::Unsupported`, `0A000`, exit 1. | `3039673` |
| F7 hints, a damaged last page, `ENOSPC` | Fixed: hints name `memory.limit` and no longer `log_buffer`; a last page that disagrees with the schema while the first agrees is damage; `ENOSPC` on a page write is `53100`. | `3039673` |

Several existing tests changed with the fixes: damage that a table found when it used a page is now refused when
the pool reads it, often when the table is opened; and pool tests whose redo created pages that no allocation had
mapped now replay real allocations.

The reviewer's tests are kept (`8ef2202`); the configuration in the check's test names the new hook.
