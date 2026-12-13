# Phase 1 review, step 7 (page mapping), lens A, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-07-page-mapping.md](../phase-1/step-07-page-mapping.md), lens A
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  S4 Review Report — Phase 1 Step 7: Page Mapping (Lens A: Durability and Correctness)
  1. Verdict
  reject
  Three findings fall in the brief's blocking class: mapping::apply and Pool::redo accept multiple records that Permit::allocate can never produce (including wiping an already-initialised mapping page in redo so an entry's slot changes, and smuggling unlogged
  duplicate-slot entries via INIT with a page image); P1-A20's Linux fallocate + fsync durability assumption fails after a failed fsync on accepted no-journal ext4 mounts because fallocate over already-allocated blocks can leave the in-core inode clean; and public
  Permit::try_pin + Writer::change allow callers outside Permit::allocate to mutate mapping pages with RM_MAPPING out of turn. Two non-blocking SQLSTATE defects (54000 instead of 53100 on ID/slot exhaustion; 58030 instead of XX001 when slot 1 or 2 is missing) and a
  checker gap in pages.rs were also confirmed.
  ──────
  2. Findings
  F1. mapping::apply and Pool::redo accept records allocate cannot produce, and can overwrite existing entries in redo (Blocking)
  • Location: crates/buffer/src/mapping.rs:161-196, crates/buffer/src/pool.rs:1028-1068
  • Severity: Blocking (Brief Q4, Q5)
  • Scenario:
      1. INIT on a non-empty page (Base::Image): mapping::apply tests emptiness solely via page.as_page().page_type().is_none() (crates/buffer/src/mapping.rs:176). In Pool::redo, an (RM_MAPPING, INIT) record with PAGE_IMAGES set (Base::Image) whose byte 4 is 0 (or
      6/255) but whose body 32..16320 contains pre-populated entries (e.g., mapping PageId(1018) to slot 3 already holding PageId(1)) restores the image (crates/buffer/src/pool.rs:1048), passes mapping::apply, and becomes a valid dirty mapping page with forged
      duplicate-slot entries.
      2. INIT (Base::Empty) wiping an already-populated mapping page in redo: When permit.try_pin(id) hits an already-Ready mapping page in memory (crates/buffer/src/pool.rs:1028-1029), Pool::redo unconditionally runs Base::Empty => page.clear(id)
      (crates/buffer/src/pool.rs:1047) before calling mapping::apply. That zeroes page_type and all entries, so INIT succeeds on a non-empty page and a subsequent SET overwrites previously allocated entries with different slots.
      3. INIT on root node(3, 0): parse_node(node(3, 0)) returns Some((3, 0)) (crates/buffer/src/mapping.rs:76-80), so mapping::apply accepts INIT on the root, whereas Permit::find always loads ROOT_LEVEL from root_slot() (crates/buffer/src/pool/mapping.rs:161-163)
      and allocate never emits INIT for level 3.
      4. SET mapping PageId(0) or non-mapping PageIds: SET and entry (crates/buffer/src/mapping.rs:110-121, crates/buffer/src/mapping.rs:180-194) neither reject (node(1, 0), index == 0) (PageId(0) is never allocated, docs/format/mapping.md:38) nor verify
      parse_node(page.page_id()).is_some().
      5. COUNTERS invariants and pre-validation mutation: COUNTERS (crates/buffer/src/mapping.rs:167-174) accepts new_id == id, new_slot == slot, new_slot - slot < new_id - id (advancing next_id without advancing next_slot for each new page), and page_id != SPACE
      (via Base::Image). All three arms of mapping::apply also mutate page before returning false, leaving half-applied bytes in frame.buf if a second record on a dirty frame fails in redo.
  • Evidence: Tests mapping::tests::apply_refuses_records_allocate_cannot_produce and pool::tests::mapping_redo_refuses_reinit_and_forged_image_and_overwrite_entry both fail on unchanged code (Section 4).
  • Suggested fix: Validate all preconditions in mapping::apply before mutating page:
      • COUNTERS: require page.page_id() == SPACE, intact counters, new_id > id, and new_slot - slot >= new_id - id.
      • INIT: require matches!(parse_node(id), Some((1 | 2, _))), byte 4 == 0, format == 1, zero flags/page_lsn/owner/count/free, and all-zero 32..16320.
      • SET: require parse_node(page.page_id()).is_some(), forbid index == 0 when page_id == node(1, 0), and validate all i in 0..count before writing any entry.
      • In Pool::redo, reject Base::Empty when the page already exists (try_pin hit, or on disk) and reject SPACE outside space_slot(), node(3, 0) outside root_slot(), or other pages claiming slots 1 or 2.

  F2. Linux fallocate over already-allocated blocks can leave the inode clean after a failed fsync (Blocking)

  • Location: crates/buffer/src/pool.rs:867-873, crates/sys/src/uring/disk.rs:351-361, crates/sys/src/uring/mod.rs:142-146
  • Severity: Blocking unless code or design is amended (Brief Q2)
  • Scenario: Process 1 grows pages/main.db with fallocate(fd1, 0, 0, to), setting in-core i_size = to and mapping [0, to) in memory, then fsync(fd1) fails with EIO and Process 1 stops. On an accepted ext4 filesystem without a journal (tune2fs -O ^has_journal,
  default errors=continue, accepted by local_file_system("ext4") at crates/sys/src/uring/mod.rs:143), sync_inode_metadata clears I_DIRTY_* and records s_wb_err. Process 2 opens main.db (fd2 samples f_sb_err past the prior errseq_t error) within the same coarse
  kernel timestamp tick (1–4 ms) and runs Work::Grow(0, to): fallocate(fd2, 0, 0, to) sees offset + len <= i_size, all blocks already mapped in ext4_es_tree, and unchanged mtime/ctime (inode_needs_update_time), leaving the inode clean; fsync(fd2) then returns 0
  without rewriting the inode block. After power loss, main.db reverts to its pre-growth length while durable WAL records reference slots up to to. (By contrast, after a SIGKILL without a failed fsync, the uncommitted transaction/dirty state from Process 1 remains
  on the in-core inode and Process 2's fsync commits it.)
  • Evidence: Trace of Work::Grow (crates/buffer/src/pool.rs:867-873), UringDisk::allocate (opcode::Fallocate, mode 0, crates/sys/src/uring/disk.rs:358-360), local_file_system (crates/sys/src/uring/mod.rs:142-146), and Linux VFS/ext4/xfs/btrfs fallocate + errseq_t
  paths.
  • Suggested fix: In Work::Grow (at least on the first growth after open when from == 0, or when disk.len(file) >= to), perform an actual 4 KiB O_DIRECT zero write at to - 4096 (or refuse ext4 mounts lacking a journal, and amend P1-A20 to document reliance on
  journal abort on metadata EIO).

  F3. Public Permit::try_pin and Writer::change allow mutating mapping pages with RM_MAPPING outside allocate (Blocking)
  • Location: crates/buffer/src/pool.rs:1073-1079, crates/buffer/src/pool.rs:1186-1198, crates/buffer/src/pool.rs:1362-1384, crates/buffer/src/mapping.rs:18-35
  • Severity: Blocking (Brief Q4, Q11)
  • Scenario: Unlike Permit::page (crates/buffer/src/pool/mapping.rs:138-140), pub fn Permit::try_pin accepts SPACE and node(l, n), and pub fn Writer::{init, change} accept rm == RM_MAPPING (unlike WalGroup::append, which rejects RM_LOG). Any caller outside
  columnite-buffer can pin cached node(1, 0) without holding Turn and call pool.with_write with (RM_MAPPING, SET) to map an unallocated page ID to a slot that already holds another page (note how tests.rs itself mutates SPACE via with_write using RM_MAPPING).
  • Evidence: Code trace of crates/buffer/src/pool.rs:1073-1079, crates/buffer/src/pool.rs:1186, crates/buffer/src/pool.rs:1381.
  • Suggested fix: Make Permit::try_pin pub(crate) (or refuse !(1..END).contains(&id.get()) in pub callers), and assert rm != RM_MAPPING in pub fn Writer::{init, change}, routing Writer::map through private record/init_mapping helpers.
  F4. Missing space page or root is neither rejected at Store::open nor reported as XX001 (Major)
  • Location: crates/storage/src/manifests.rs:576-598, crates/storage/src/store.rs:148-203, crates/buffer/src/pool.rs:897-911
  • Severity: Major (Brief Q9)
  • Scenario: Manifests::open -> check_page_file verifies only Slot 0 (0..PAGE_SIZE). If pages/main.db is truncated to 16 KiB or 32 KiB (Slot 1 space page and/or Slot 2 root missing) or Slots 1–2 are damaged after a checkpoint, Store::open succeeds (Ok). Worse, when
  Permit::allocate or Permit::page subsequently loads a missing Slot 1 or Slot 2 (or any mapped slot past EOF), read_at returns 0 bytes, read_all (crates/sys/src/io.rs:17-18, crates/sys/src/io.rs:96) returns Err(SysError::Io), and Pool::read reports PoolError::Io
  with SQLSTATE 58030 (IO_ERROR) instead of XX001 (DATA_CORRUPTED).
  • Evidence: Test pool::tests::mapping_exhaustion_and_missing_root_sqlstates fails on unchanged code (58030 returned for both missing space page and missing root).
  • Suggested fix: Check slots 1 (SPACE, counters) and 2 (node(3, 0)) during opening (after redo in Store::open, or length/header in check_page_file), and in Pool::read, when read_all encounters EOF (disk.len(file) < slot_offset(slot) + PAGE_SIZE), return
  PoolError::Page { id, slot, error: PageError::WrongSize(n) } (XX001) rather than PoolError::Io (58030).
  F5. ID and slot exhaustion fail with 54000 (PoolError::NoMorePages) instead of 53100 (Major)
  • Location: crates/buffer/src/pool/mapping.rs:216-218, crates/buffer/src/pool/mapping.rs:230-232, crates/buffer/src/pool/mapping.rs:249, crates/buffer/src/pool/error.rs:53-56, crates/buffer/src/pool/error.rs:128-129
  • Severity: Major (Brief Q8; contradicts P1-D3, P1-A14, P1-A16)
  • Scenario: Exhausting 1,018³ page IDs or 2^32 - 1 slots returns PoolError::NoMorePages, which reports SQLSTATE 54000 (PROGRAM_LIMIT_EXCEEDED) instead of 53100 (DISK_FULL) mandated by P1-D3 (docs/design/05-phase-1-decisions.md:124), P1-A14 (line 439), and P1-A16
  (line 538). Meanwhile PoolError::Full's doc comment (crates/buffer/src/pool/error.rs:53) still claims "or the page file has reached its largest size", whose hint "free space on the device" would be wrong for format-limit exhaustion.
  • Evidence: Test pool::tests::mapping_exhaustion_and_missing_root_sqlstates fails on unchanged code (54000 instead of 53100).
  • Suggested fix: Keep PoolError::NoMorePages as a distinct variant (retaining its accurate message and hint "move tables to another database", and fixing PoolError::Full's doc comment), but map Self::NoMorePages => SqlState::DISK_FULL (53100) — or formally amend
  P1-D3, P1-A14, and P1-A16 to specify 54000.

  F6. pages simulator checker undercounts mapping-page slots and excuses EOF reads in fault rounds (Major, cross-lens Q10)
  • Location: testing/sim/src/pages.rs:181-184, testing/sim/src/pages.rs:216-222, testing/sim/src/pages.rs:382-389
  • Severity: Major (Brief Q10)
  • Scenario: World::compare checks only len >= (3 + found.len() as u64) * PAGE_SIZE as u64, omitting the 2..=4+ slots allocated for level-1 and level-2 mapping pages; redone pages remain cached in memory so permit.page hits try_pin without disk reads; and if an
  evicted page past EOF is read during a fault round (may_fail == true), Pool::read returns 58030 (Trouble::Io), which World::open ignores (Ok(None)), even in rounds with io_error_ppm == 0.
  • Evidence: Code trace of testing/sim/src/pages.rs:181-222.
  • Suggested fix: Read (next_id, next_slot) from SPACE in World::compare, verify next_id == self.first + found.len() as u64 (catching trailing ID gaps even without a later allocation), and check len >= next_slot * PAGE_SIZE as u64.
  F7. Space/mapping page decoders omit header/zero-padding checks, and cancelled growth can leak a stale failed flag (Minor)
  • Location: crates/buffer/src/mapping.rs:91-97, crates/buffer/src/mapping.rs:110-121, crates/buffer/src/pool/mapping.rs:102-123
  • Severity: Minor (Brief Q2, Q6)
  • Scenario:
      1. counters does not verify that bytes 48..16320 of the space page are zero (docs/format/mapping.md:21), and neither counters nor entry checks owner == 0, flags == 0, count == 0, free == 0 (docs/format/mapping.md:5).
      2. In Pool::reserve, if Task A drops its allocate future while a large Work::Grow is in flight and Task B immediately enters reserve for a smaller size that fits on disk, Task A's completing NoSpace sets state.growth.failed = true
      (crates/buffer/src/pool.rs:875), causing Task B to fail with PoolError::Full without trying its smaller growth.
  • Evidence: Code trace of crates/buffer/src/mapping.rs:91-121 and crates/buffer/src/pool/mapping.rs:102-123.
  • Suggested fix: Check header zero fields and space[48..16320] == 0 in counters/entry; store the failed target length failed_at: Option<u64> instead of failed: bool so smaller reserve requests still run Work::Grow.
  ──────
  3. Answers
  • Q1: no — Permit::allocate creates only unlogged Contents::Fresh frames that writers never flush and State::unpin discards on drop (crates/buffer/src/pool.rs:270-274, 418), and Pool::write_group either logs nothing when !changed or asserts every new page was
  initialised in Writer::map and places all page init, COUNTERS, INIT and SET records in one atomic group via group.finish() (crates/buffer/src/pool.rs:648-671, 1388-1400).
  • Q2: no — in SimDisk every logged slot lies within durable length because Growth::durable starts at 0 (crates/buffer/src/pool.rs:995) and reserve awaits Work::Grow (allocate then fsync) before allocate returns Allocation to credit_new/with_new
  (crates/buffer/src/pool/mapping.rs:102-123, 233; crates/buffer/src/pool.rs:867-873), but on Linux fallocate over already-allocated blocks with i_size >= to can leave the inode clean within a timestamp tick, breaking P1-A20's failed-fsync assumption on accepted no-
  journal ext4 mounts (crates/sys/src/uring/disk.rs:351-361; crates/sys/src/uring/mod.rs:143).
  • Q3: no — through Permit::allocate and Pool::with_new, Waiter on State::turns serialises State::allocating (crates/buffer/src/pool/mapping.rs:200-207), Allocation declares _turn last so pages and nodes unpin and purge Contents::Fresh frames before Turn::drop
  wakes the next waiter (crates/buffer/src/pool/mapping.rs:29-36, 49-57), and both Ok-without-change and Err-before-closure leave counters untouched and drop Allocation cleanly (crates/buffer/src/pool.rs:603-605, 625-626, 648-676).
  • Q4: yes — lock-free descent in Permit::find is safe against normal allocations (crates/buffer/src/pool/mapping.rs:150-178), but two paths break entry/slot immutability: in redo, Base::Empty wipes an already-Ready mapping page in memory so SET can change an
  entry's slot and INIT+Base::Image can smuggle duplicate-slot entries (crates/buffer/src/pool.rs:1028-1064; crates/buffer/src/mapping.rs:175-179), and live callers can pin mapping pages via pub Permit::try_pin and mutate them via pub Writer::change with RM_MAPPING
  (crates/buffer/src/pool.rs:1073-1075, 1186, 1381).
  • Q5: no — exact body-length matching (16, 0, 8) is safe against WAL 8-byte alignment because HEADER(24)+PREFIX(16)+[IMAGE(16320)]+{16,0,8} are already multiples of 8 (crates/wal/src/record.rs:120-127, 351-359; crates/buffer/src/change.rs:81-119), and live
  failures panic at crates/buffer/src/pool.rs:1418 while redo returns XX001 at crates/buffer/src/pool.rs:1063-1065, but mapping::apply accepts INIT on non-empty pages and root node(3,0), SET on PageId(0) and non-mapping IDs, and non-advancing or non-SPACE COUNTERS
  (crates/buffer/src/mapping.rs:167-194).
  • Q6: no — entry strictly rejects reserved bits, flags other than bit 0, non-zero expected LSN and slots 0..=2, counters rejects next_id 0 and mapping.md agrees on all field offsets and example body f8 03 02 00 fe ff ff ff (crates/buffer/src/mapping.rs:91-97, 110-
  121, 156-158, 249-256), but counters ignores non-zero bytes in space[48..16320], entry allows allocated PageId(0) at node(1,0) index 0, and neither checks page_id or zero header fields owner/flags/count/free (docs/format/mapping.md:5, 15, 21, 38).
  • Q7: yes — MAX_NEW (64) < FANOUT (1,018) spans at most 2 leaves, 2 level-2 nodes, 1 root and 1 space page (6 pins = ALLOCATION_PINS, with find holding at most 1 transient pin while <= 4 mapping pins are held, crates/buffer/src/pool/mapping.rs:21-24, 157-177, 222-
  300), Slot::MAX (2^32 - 1) works with exclusive end END_SLOT (crates/buffer/src/mapping.rs:31, 183), and Allocation::cost charges every COUNTERS, INIT and SET record plus one IMAGE for space and each non-fresh mapping node (crates/buffer/src/pool/mapping.rs:75-82,
  90-98).
  • Q8: no — disk full, ID exhaustion and slot exhaustion all leave state unchanged and readable (crates/buffer/src/pool/mapping.rs:216-234; crates/buffer/src/pool.rs:873-877), and PoolError::Full's "free space on the device" hint would indeed be wrong for ID/slot
  limits, but ID and slot exhaustion return PoolError::NoMorePages with SQLSTATE 54000 instead of 53100 (crates/buffer/src/pool/error.rs:53-56, 128-129, 147-148).
  • Q9: no — create writes and fsyncs slots 0..=2 and syncs pages/ before renaming MANIFEST.new to MANIFEST.a (crates/storage/src/create.rs:171-186, 279-299), and damaged checksums/headers fail with XX001 on read (crates/buffer/src/pool.rs:912-915), but Store::open
  only checks slot 0 (crates/storage/src/manifests.rs:576-598; crates/storage/src/store.rs:148-203) and a missing slot 1 or 2 past EOF fails in Pool::read with 58030 IO_ERROR instead of XX001 (crates/buffer/src/pool.rs:897-911; crates/sys/src/io.rs:17-18, 96).
  • Q10: yes — World::operate catches ID reuse and gaps on the next allocation (testing/sim/src/pages.rs:277-284), but World::compare checks only len >= (3 + found.len()) * 16 KiB (omitting mapping-page slots), hits cached redone frames without reading disk, and
  World::open excuses 58030 EOF errors whenever may_fail is true (testing/sim/src/pages.rs:181-184, 204-222, 382-389).
  • Q11: yes — Permit::create and Permit::load are pub(crate) (crates/buffer/src/pool.rs:1249, 1275) and Permit::page refuses IDs 0, >= 1,018^3 and mapping IDs with Unmapped/XX001 (appropriate for internal corrupt pointers, caught as bootstrap in Database::prepare,
  crates/buffer/src/pool/mapping.rs:138-143; crates/storage/src/database.rs:85-92), but a caller can still call Permit::allocate(&self) twice (self-deadlocking on State::turns) or call allocate while holding WalCredit, and can mutate cached mapping pages via pub
  Permit::try_pin + pub Writer::change (crates/buffer/src/pool/mapping.rs:197-206; crates/buffer/src/pool.rs:1186, 1381).
  ──────
  4. Tests
  1. mapping::tests::apply_refuses_records_allocate_cannot_produce (crates/buffer/src/mapping.rs)
      • What it tries: Exhaustively sweeps kind 0..=255 × body lengths 0..=24, then feeds mapping::apply five records allocate cannot produce: INIT on a non-empty page, INIT on root node(3, 0), SET on PageId(0) (node(1, 0) index 0), COUNTERS advancing next_id
      without advancing next_slot, and COUNTERS on a non-SPACE PageId.
      • Mutation: None — fails on unchanged code (also fails on Linux docker/test.sh, exit code 100).
      • Output (unchanged code, exit code 101):
        thread 'mapping::tests::apply_refuses_records_allocate_cannot_produce' (3477964) panicked at crates/buffer/src/mapping.rs:334:9:
        mapping::apply accepted records allocate cannot produce: ["INIT on non-empty page carrying pre-populated entry", "INIT on root mapping page node(3, 0)", "SET mapping PageId(0) at node(1, 0) index 0", "COUNTERS advancing next_id (1 -> 5) without advancing
        next_slot (3 -> 3)", "COUNTERS on non-SPACE page_id"]
        test result: FAILED. 11 passed; 3 failed; 0 ignored; 0 measured; 67 filtered out; finished in 1.70s
  2. pool::tests::mapping_redo_refuses_reinit_and_forged_image_and_overwrite_entry (crates/buffer/src/pool/tests.rs)
      • What it tries: Replays stamped RM_MAPPING records through Pool::redo: (1) INIT with Base::Image carrying a forged duplicate-slot entry, and (2) INIT (Base::Empty) on an already-Ready mapping page in memory followed by SET changing entry 0 from slot 3 to slot
      11.
      • Mutation: None — fails on unchanged code.
      • Output (unchanged code, exit code 101):
        thread 'pool::tests::mapping_redo_refuses_reinit_and_forged_image_and_overwrite_entry' (3477973) panicked at crates/buffer/src/pool/tests.rs:837:9:
        redo accepted invalid mapping records: ["INIT with Base::Image carrying forged duplicate-slot entry", "INIT (Base::Empty) wiped existing mapping page and SET overwrote entry slot 3 -> 11"]

  3. pool::tests::mapping_exhaustion_and_missing_root_sqlstates (crates/buffer/src/pool/tests.rs)
      • What it tries: Exhausts page IDs at END and slots at END_SLOT (verifying 53100 and readability of prior pages), then truncates main.db to 1 slot so slot 1 (SPACE) and slot 2 (root) are missing and checks for XX001.
      • Mutation: None — fails on unchanged code.
      • Output (unchanged code, exit code 101):
        thread 'pool::tests::mapping_exhaustion_and_missing_root_sqlstates' (3477971) panicked at crates/buffer/src/pool/tests.rs:889:5:
        assertion `left == right` failed
          left: [SqlState(54000), SqlState(54000), SqlState(58030), SqlState(58030)]
         right: [SqlState(53100), SqlState(53100), SqlState(XX001), SqlState(XX001)]

  4. pool::tests::mapping_boundaries_max_new_pins_and_credit (crates/buffer/src/pool/tests.rs)
      • What it tries: Allocates MAX_NEW (64) pages across 1,018 - 1, 1,018² - 1, 1,018³ - 64, and Slot::MAX (2^32 - 1) with exact max_frames = MAX_NEW + ALLOCATION_PINS (70), asserting 6 mapping pins at the level-2 boundary and exact credit after begin_checkpoint()
      forces full images.
      • Mutation: In crates/buffer/src/pool/mapping.rs:81, change 1 + old to old (omitting the space-page image from Allocation::cost), then revert.
      • Output (unchanged: exit code 0; mutated: exit code 101):
    test pool::tests::mapping_boundaries_max_new_pins_and_credit ... ok
    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 80 filtered out; finished in 0.02s
    ---
    thread 'pool::tests::mapping_boundaries_max_new_pins_and_credit' (3435075) panicked at crates/wal/src/buffer.rs:115:9:
    a WAL group of 38376 bytes exceeds its credit of 22368
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 80 filtered out; finished in 0.00s
  5. pool::tests::mapping_turn_drop_order_and_aborted_with_new (crates/buffer/src/pool/tests.rs)
      • What it tries: Uses a synchronous Wake callback to poll a queued second allocate(2) inside Turn::drop when Allocation drops (verifying fresh frames vanished before _turn released), plus with_new returning Ok without change, Err without change, and Err before
      running the closure when the WAL has stopped.
      • Mutation: In crates/buffer/src/pool/mapping.rs:50-56, move _turn: Turn<E> to the first field of Allocation, then revert.
      • Output (unchanged: exit code 0; mutated: exit code 101):
        test pool::tests::mapping_turn_drop_order_and_aborted_with_new ... ok
    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 80 filtered out; finished in 0.00s
    ---
    thread 'pool::tests::mapping_turn_drop_order_and_aborted_with_new' (3442588) panicked at crates/buffer/src/pool/tests.rs:1003:9:
    assertion `left == right` failed
      left: Some(Err(Mapping(PageId(9367487224930631680))))
     right: Some(Ok(1))
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 80 filtered out; finished in 0.00s
  6. pool::tests::mapping_kill_during_growth_and_crash_keeps_slots_in_file (crates/buffer/src/pool/tests.rs)
      • What it tries: Kills the process between Disk::allocate and Disk::fsync during growth, reopens, allocates and makes the WAL durable, crashes (SimEnv::crash), and checks every slot decoded from the surviving WAL against main.db's durable length.
      • Mutation: In crates/buffer/src/pool.rs:871, replace Ok(()) if !self.fsync().await => return, with Ok(()) if { self.with(|s| s.syncing = false); false } => return,, then revert.
      • Output (unchanged: exit code 0; mutated: exit code 101):
        test pool::tests::mapping_kill_during_growth_and_crash_keeps_slots_in_file ... ok
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 80 filtered out; finished in 3.42s
    ---
    thread 'pool::tests::mapping_kill_during_growth_and_crash_keeps_slots_in_file' (3452772) panicked at crates/buffer/src/pool/tests.rs:1177:17:
    max_slot_end=114688 > durable_len=94208 (crash_io=1, seed=0)
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 80 filtered out; finished in 0.01s


  (Simulator check: cargo run -q -p columnite-sim --profile sim -- pages --from 0 --seeds 10000 exited 0 with pages: 10000 seeds from 0, 0 failed.)
  Test git diff

    diff --git a/crates/buffer/src/mapping.rs b/crates/buffer/src/mapping.rs
    index cf37550..b5c1a8e 100644
    --- a/crates/buffer/src/mapping.rs
    +++ b/crates/buffer/src/mapping.rs
    @@ -273,4 +273,67 @@ mod tests {
                 assert_eq!(entry(Page::new(&bad), 0), Err(()));
             }
         }
    +
    +    #[test]
    +    fn apply_refuses_records_allocate_cannot_produce() {
    +        let codec = PageCodec::new([7; 16]);
    +        let init_pages = initial(&codec, 1);
    +        let (base_space, base_root) = init_pages.split_at(PAGE_SIZE);
    +        let mut base_leaf = vec![0; PAGE_SIZE];
    +        PageMut::new(&mut base_leaf).clear(node(1, 0));
    +
    +        // Exhaustively sweep all kinds 0..=255 and body lengths 0..=24 for
    +        // wrong-length or unknown-kind acceptance.
    +        for kind in 0..=u8::MAX {
    +            for len in 0..=24 {
    +                if matches!((kind, len), (COUNTERS, 16) | (INIT, 0) | (SET, 8)) {
    +                    continue;
    +                }
    +                let body = vec![0; len];
    +                assert!(!change(kind, &body, &mut base_space.to_vec()));
    +                assert!(!change(kind, &body, &mut base_root.to_vec()));
    +                assert!(!change(kind, &body, &mut base_leaf.clone()));
    +            }
    +        }
    +
    +        let mut accepted = Vec::new();
    +
    +        // 1. INIT on a page that is not empty (non-zero body bytes with byte 4 == 0).
    +        let mut non_empty = base_leaf.clone();
    +        non_empty[32..40].copy_from_slice(&(0x63_u64 | u64::from(ALLOCATED) << 48).to_le_bytes());
    +        if change(INIT, &[], &mut non_empty) {
    +            accepted.push("INIT on non-empty page carrying pre-populated entry");
    +        }
    +
    +        // 2. INIT on the root mapping page node(3, 0), which creation writes and allocate never INITs.
    +        let mut empty_root = vec![0; PAGE_SIZE];
    +        PageMut::new(&mut empty_root).clear(node(ROOT_LEVEL, 0));
    +        if change(INIT, &[], &mut empty_root) {
    +            accepted.push("INIT on root mapping page node(3, 0)");
    +        }
    +
    +        // 3. SET mapping PageId(0) (entry 0 of leaf node(1, 0)), which is never allocated.
    +        let mut leaf0 = base_leaf.clone();
    +        assert!(change(INIT, &[], &mut leaf0));
    +        if change(SET, &set_body(0, 1, FIRST_SLOT), &mut leaf0) {
    +            accepted.push("SET mapping PageId(0) at node(1, 0) index 0");
    +        }
    +
    +        // 4. COUNTERS advancing next_id without advancing next_slot (or leaving both unchanged).
    +        if change(COUNTERS, &counters_body(5, FIRST_SLOT), &mut base_space.to_vec()) {
    +            accepted.push("COUNTERS advancing next_id (1 -> 5) without advancing next_slot (3 -> 3)");
    +        }
    +
    +        // 5. COUNTERS on a page with PageType::Space whose page_id != SPACE.
    +        let mut impostor_space = base_space.to_vec();
    +        impostor_space[16..24].copy_from_slice(&PageId::new(42).get().to_le_bytes());
    +        if change(COUNTERS, &counters_body(2, 4), &mut impostor_space) {
    +            accepted.push("COUNTERS on non-SPACE page_id");
    +        }
    +
    +        assert!(
    +            accepted.is_empty(),
    +            "mapping::apply accepted records allocate cannot produce: {accepted:?}"
    +        );
    +    }
     }
    diff --git a/crates/buffer/src/pool/tests.rs b/crates/buffer/src/pool/tests.rs
    index 4cdfa16..7ac1072 100644
    --- a/crates/buffer/src/pool/tests.rs
    +++ b/crates/buffer/src/pool/tests.rs
    @@ -755,3 +755,401 @@ fn redo_refuses_a_page_without_an_image() {
             }
         });
     }
    +
    +/// Redo must refuse mapping records that `allocate` cannot produce: `INIT`
    +/// carrying a non-empty `Base::Image`, and `INIT` (`Base::Empty`) wiping an
    +/// already-populated mapping page in memory so a subsequent `SET` changes an
    +/// entry's slot.
    +#[test]
    +fn mapping_redo_refuses_reinit_and_forged_image_and_overwrite_entry() {
    +    use crate::mapping::{INIT, RM_MAPPING, SET, node, set_body};
    +    use columnite_wal::record::{Record, Seed, stamp};
    +    run(1, |e| async move {
    +        let (pool, wal) = start(&e, 16, unlimited()).await;
    +        assert_eq!(grow(&pool, 1).await, Ok(1));
    +        let redo = pool.begin_checkpoint();
    +        pool.flush_before(redo).await.unwrap();
    +        close(pool, wal).await;
    +
    +        let log = LogId {
    +            cluster_id: [3; 16],
    +            timeline: 1,
    +            geometry: Geometry::new(128 << 10).unwrap(),
    +        };
    +        let seed = Seed::new(&log);
    +        let file = e.disk().open(FILE).await.unwrap();
    +        let config = Config {
    +            file,
    +            codec: PageCodec::new([3; 16]),
    +            budget: unlimited(),
    +            max_frames: 16,
    +            grow_by: 4 * PAGE_SIZE as u64,
    +            apply,
    +        };
    +        let pool = Pool::start(&e, config, redo, Lsn::new(redo.get() + (1 << 20)));
    +        let permit = pool.permit(2).await.unwrap();
    +
    +        let make_rec = |id, slot, base: Base<'_>, kind, change_body: &[u8], at: Lsn| {
    +            let images = matches!(base, Base::Image(_));
    +            let body = encode(id, slot, base, change_body);
    +            let mut bytes = Vec::new();
    +            header(RM_MAPPING, kind, images)
    +                .append_to(&body, &mut bytes)
    +                .unwrap();
    +            stamp(seed, &mut bytes, at, 0, at);
    +            Record::decode(seed, &bytes, at).unwrap().bytes().to_vec()
    +        };
    +
    +        let mut accepted = Vec::new();
    +        let leaf1 = node(1, 1);
    +        let slot10 = Slot::new(10).unwrap();
    +        let mut at = redo;
    +
    +        // 1. INIT with Base::Image whose byte 4 is 0 (page_type None) but body
    +        // holds a forged entry mapping PageId(1018) to slot 3 (already used by PageId(1)).
    +        let mut forged = vec![0_u8; IMAGE];
    +        forged[6..8].copy_from_slice(&1_u16.to_le_bytes());
    +        forged[16..24].copy_from_slice(&leaf1.get().to_le_bytes());
    +        forged[32..40].copy_from_slice(&(0x03_u64 | 0x01_u64 << 48).to_le_bytes());
    +        let raw1 = make_rec(leaf1, slot10, Base::Image(&forged), INIT, &[], at);
    +        let rec1 = Record::decode(seed, &raw1, at).unwrap();
    +        if pool.redo(&permit, &rec1).await.is_ok() {
    +            accepted.push("INIT with Base::Image carrying forged duplicate-slot entry");
    +            at = rec1.end();
    +        }
    +
    +        // 2. INIT with Base::Empty on leaf1, which is ALREADY Ready in memory
    +        // with entry 0 -> slot 3, followed by SET changing entry 0 -> slot 11.
    +        let raw2 = make_rec(leaf1, slot10, Base::Empty, INIT, &[], at);
    +        let rec2 = Record::decode(seed, &raw2, at).unwrap();
    +        if pool.redo(&permit, &rec2).await.is_ok() {
    +            at = rec2.end();
    +            let raw3 = make_rec(leaf1, slot10, Base::Page, SET, &set_body(0, 1, 11), at);
    +            let rec3 = Record::decode(seed, &raw3, at).unwrap();
    +            if pool.redo(&permit, &rec3).await.is_ok() {
    +                accepted.push("INIT (Base::Empty) wiped existing mapping page and SET overwrote entry slot 3 -> 11");
    +            }
    +        }
    +
    +        drop(permit);
    +        let _ = pool.close().await;
    +        e.disk().close(file).await.unwrap();
    +        assert!(accepted.is_empty(), "redo accepted invalid mapping records: {accepted:?}");
    +    });
    +}
    +
    +/// Exhaustion of IDs or slots must fail with `53100` (P1-D3, P1-A14, P1-A16),
    +/// and a missing space page or root at open/read must fail with `XX001` (Q8, Q9).
    +#[test]
    +fn mapping_exhaustion_and_missing_root_sqlstates() {
    +    use crate::mapping::{COUNTERS, END, END_SLOT, RM_MAPPING, SPACE, counters_body};
    +    let actual: Rc<RefCell<Vec<SqlState>>> = Rc::default();
    +
    +    let out = Rc::clone(&actual);
    +    run(1, move |e| async move {
    +        let (pool, wal) = start_at(&e, 20, unlimited(), END - 1).await;
    +        assert_eq!(grow(&pool, 1).await, Ok(END - 1));
    +        let id_err = grow(&pool, 1).await.unwrap_err();
    +        assert_eq!(mapped(&pool, END - 1).await, Ok(END - 1));
    +        out.borrow_mut().push(id_err.sqlstate());
    +        close(pool, wal).await;
    +    });
    +
    +    let out = Rc::clone(&actual);
    +    run(2, move |e| async move {
    +        let (pool, wal) = start_at(&e, 20, unlimited(), 1).await;
    +        {
    +            let permit = pool.permit(1).await.unwrap();
    +            let space = permit.load(SPACE, crate::mapping::space_slot()).await.unwrap();
    +            let credit = pool.credit(change_len(16).unwrap(), 1).await.unwrap();
    +            pool.with_write(&[&space], credit, |w| {
    +                w.change(0, RM_MAPPING, COUNTERS, &counters_body(1, END_SLOT));
    +                Ok::<_, ()>(())
    +            })
    +            .unwrap()
    +            .unwrap();
    +        }
    +        let slot_err = grow(&pool, 1).await.unwrap_err();
    +        out.borrow_mut().push(slot_err.sqlstate());
    +        close(pool, wal).await;
    +    });
    +
    +    let out = Rc::clone(&actual);
    +    run(3, move |e| async move {
    +        let (pool, wal) = start_at(&e, 20, unlimited(), 1).await;
    +        // Truncate main.db to 1 slot (slot 0 only: space page in slot 1 and root in slot 2 missing).
    +        e.disk().set_len(pool.0.config.file, PAGE_SIZE as u64).await.unwrap();
    +        let missing_space = grow(&pool, 1).await.unwrap_err();
    +        let missing_root = mapped(&pool, 1).await.unwrap_err();
    +        out.borrow_mut().push(missing_space.sqlstate());
    +        out.borrow_mut().push(missing_root.sqlstate());
    +        close(pool, wal).await;
    +    });
    +
    +    assert_eq!(
    +        *actual.borrow(),
    +        vec![
    +            SqlState::DISK_FULL,
    +            SqlState::DISK_FULL,
    +            SqlState::DATA_CORRUPTED,
    +            SqlState::DATA_CORRUPTED,
    +        ]
    +    );
    +}
    +
    +/// Allocates `MAX_NEW` pages across leaf, level-2, last-ID and last-slot
    +/// boundaries under an exact pin budget (`MAX_NEW + ALLOCATION_PINS`) and
    +/// checks credit with forced full-page images on all existing mapping pages.
    +#[test]
    +fn mapping_boundaries_max_new_pins_and_credit() {
    +    use crate::mapping::{COUNTERS, END, END_SLOT, FANOUT, RM_MAPPING, SPACE, counters_body};
    +    let max = MAX_NEW as u64;
    +    let exact_pins = MAX_NEW + ALLOCATION_PINS;
    +    for first in [FANOUT - 1, FANOUT * FANOUT - 1, END - max] {
    +        run(first, move |e| async move {
    +            let (pool, wal) = start_at(&e, exact_pins, unlimited(), first).await;
    +            let permit = pool.permit(exact_pins).await.unwrap();
    +            let new = permit.allocate(MAX_NEW).await.unwrap();
    +            if first == FANOUT * FANOUT - 1 {
    +                // Worst case: space + root + 2 level-2 nodes + 2 leaves = 6 mapping pins.
    +                assert_eq!(1 + new.nodes.len(), ALLOCATION_PINS);
    +            }
    +            // Force images on every existing page (space + root).
    +            let _ = pool.begin_checkpoint();
    +            let user_bytes = MAX_NEW * (change_len(0).unwrap() + change_len(8).unwrap());
    +            let credit = pool.credit_new(user_bytes, 0, &new).await.unwrap();
    +            pool.with_new(&[], new, credit, |w| {
    +                for i in 0..MAX_NEW {
    +                    w.init(i, 9, 1, &[]);
    +                    w.change(i, 9, 2, &(first + i as u64).to_le_bytes());
    +                }
    +                Ok::<_, ()>(())
    +            })
    +            .unwrap()
    +            .unwrap();
    +            drop(permit);
    +            for i in 0..max {
    +                assert_eq!(mapped(&pool, first + i).await, Ok(first + i));
    +            }
    +            close(pool, wal).await;
    +        });
    +    }
    +    // Last slot 2^32 - 1 (`Slot::MAX`): allocate MAX_NEW pages ending right at END_SLOT.
    +    run(99, move |e| async move {
    +        let (pool, wal) = start_at(&e, exact_pins, unlimited(), 1).await;
    +        // Start next_slot so MAX_NEW data pages + 2 fresh mapping nodes (L2_0, L1_0) reach END_SLOT.
    +        let first_slot = END_SLOT - max - 2;
    +        {
    +            let permit = pool.permit(1).await.unwrap();
    +            let space = permit.load(SPACE, crate::mapping::space_slot()).await.unwrap();
    +            let credit = pool.credit(change_len(16).unwrap(), 1).await.unwrap();
    +            pool.with_write(&[&space], credit, |w| {
    +                w.change(0, RM_MAPPING, COUNTERS, &counters_body(1, first_slot));
    +                Ok::<_, ()>(())
    +            })
    +            .unwrap()
    +            .unwrap();
    +        }
    +        assert_eq!(grow(&pool, MAX_NEW).await, Ok(1));
    +        assert_eq!(grow(&pool, 1).await, Err(PoolError::NoMorePages));
    +        assert_eq!(mapped(&pool, max).await, Ok(max));
    +        close(pool, wal).await;
    +    });
    +}
    +
    +/// Checks `Allocation` field drop order (a synchronous waiter woken by `_turn`
    +/// must find fresh frames already vanished), `with_new` returning `Ok` or `Err`
    +/// without a change, and `with_new` failing before the closure runs.
    +#[test]
    +fn mapping_turn_drop_order_and_aborted_with_new() {
    +    use std::sync::Arc;
    +    use std::task::{Wake, Waker};
    +
    +    thread_local! {
    +        static ON_WAKE: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
    +    }
    +    struct InlineWaker;
    +    impl Wake for InlineWaker {
    +        fn wake(self: Arc<Self>) {
    +            let cb = ON_WAKE.with(|cell| cell.borrow_mut().take());
    +            if let Some(mut f) = cb {
    +                f();
    +            }
    +        }
    +    }
    +
    +    run(1, |e| async move {
    +        let (pool, wal) = start(&e, 30, unlimited()).await;
    +        let permit1 = pool.permit(2 + ALLOCATION_PINS).await.unwrap();
    +        let permit2 = pool.permit(2 + ALLOCATION_PINS).await.unwrap();
    +
    +        // 1. Prime durable file growth and cached SPACE + root, then drop Allocation
    +        // while a second `allocate(2)` polls synchronously inside `_turn`'s wake.
    +        let alloc1 = permit1.allocate(2).await.unwrap();
    +        let mut fut2 = Box::pin(async move { permit2.allocate(2).await.map(|a| a.first().get()) });
    +        let waker = Waker::from(Arc::new(InlineWaker));
    +        assert!(fut2.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
    +        let woke_result: Rc<RefCell<Option<Result<u64, PoolError>>>> = Rc::default();
    +        let woke_slot = Rc::clone(&woke_result);
    +        ON_WAKE.with(|cell| {
    +            *cell.borrow_mut() = Some(Box::new(move || {
    +                let noop = Waker::noop();
    +                if let Poll::Ready(r) = fut2.as_mut().poll(&mut Context::from_waker(noop)) {
    +                    *woke_slot.borrow_mut() = Some(r);
    +                }
    +            }));
    +        });
    +        drop(alloc1);
    +        assert_eq!(*woke_result.borrow(), Some(Ok(1)));
    +
    +        // 2. Closure returns Ok without a change, and Err without a change.
    +        let before = wal.insert_position();
    +        let alloc_ok = permit1.allocate(2).await.unwrap();
    +        let credit = pool.credit_new(100, 0, &alloc_ok).await.unwrap();
    +        assert_eq!(pool.with_new(&[], alloc_ok, credit, |_| Ok::<_, ()>(7)), Ok(Ok((7, None))));
    +        let alloc_err = permit1.allocate(2).await.unwrap();
    +        let credit = pool.credit_new(100, 0, &alloc_err).await.unwrap();
    +        assert_eq!(pool.with_new(&[], alloc_err, credit, |_| Err::<(), _>("no")), Ok(Err("no")));
    +        assert_eq!(wal.insert_position(), before);
    +        assert_eq!(grow(&pool, 1).await, Ok(1));
    +
    +        // 3. `with_new` fails before the closure runs because the log stopped.
    +        let alloc_stop = permit1.allocate(2).await.unwrap();
    +        let credit = pool.credit_new(100, 0, &alloc_stop).await.unwrap();
    +        wal.stop("write", "wal", SysError::Io);
    +        let mut ran = false;
    +        let res = pool.with_new(&[], alloc_stop, credit, |_| {
    +            ran = true;
    +            Ok::<_, ()>(())
    +        });
    +        assert!(res.is_err() && !ran);
    +        assert!(pool.with(|s| !s.allocating && !s.table.contains_key(&PageId::new(2))));
    +        drop(permit1);
    +        let _ = pool.close().await;
    +        let _ = wal.close().await;
    +    });
    +}
    +
    +async fn reopen_with_redo(e: &SimEnv, log: LogId) -> (Pool<SimEnv>, Wal<SimEnv>, u64) {
    +    let file = e.disk().open(FILE).await.unwrap();
    +    let pre_len = e.disk().len(file).await.unwrap();
    +    let anchor = Anchor::new_log(log.geometry.segment_start(1).unwrap());
    +    let cfg = open::Config {
    +        log,
    +        buffer_limit: 256 << 10,
    +        budget: unlimited(),
    +    };
    +    let opening = Opening::start(e.clone(), cfg, anchor, anchor.redo, &mut |_| {})
    +        .await
    +        .unwrap();
    +    let pool = Pool::start(
    +        e,
    +        Config {
    +            file,
    +            codec: PageCodec::new([3; 16]),
    +            budget: unlimited(),
    +            max_frames: 20,
    +            grow_by: 8 * PAGE_SIZE as u64,
    +            apply,
    +        },
    +        anchor.redo,
    +        opening.end(),
    +    );
    +    let permit = pool.permit(1).await.unwrap();
    +    let mut replay = opening.replay().unwrap();
    +    while let Some(groups) = replay.next().await.unwrap() {
    +        for rec in groups.records() {
    +            if rec.header().rm != 0 {
    +                pool.redo(&permit, &rec).await.unwrap();
    +            }
    +        }
    +    }
    +    drop(permit);
    +    let wal = opening.into_wal();
    +    pool.attach(wal.clone());
    +    (pool, wal, pre_len)
    +}
    +
    +/// Kill the process between `allocate` and `fsync` of a growth, allocate in
    +/// the next opening, and crash: every slot mentioned in the WAL must lie
    +/// inside the durable length of the page file.
    +#[test]
    +fn mapping_kill_during_growth_and_crash_keeps_slots_in_file() {
    +    let mut caught_unfsynced_growth = 0;
    +    for crash_io in 1..=16 {
    +        for seed in 0..10 {
    +            let env = SimEnv::new(seed * 100 + crash_io, SimConfig::default());
    +            let geometry = Geometry::new(128 << 10).unwrap();
    +            let log = LogId {
    +                cluster_id: [3; 16],
    +                timeline: 1,
    +                geometry,
    +            };
    +            let e = env.clone();
    +            env.block_on(async move {
    +                e.disk().create_dir("wal").await.unwrap();
    +                open::create(&e, &log, &unlimited()).await.unwrap();
    +                let file = e.disk().create(FILE).await.unwrap();
    +                let mut bytes = vec![0_u8; PAGE_SIZE];
    +                bytes.extend(crate::mapping::initial(&PageCodec::new([3; 16]), 1));
    +                let buf = AlignedBuf::from_slice(&bytes);
    +                write_all(e.disk(), &|| Ok(file), &|e| e, 0, buf).await.0.unwrap();
    +                e.disk().fsync(file).await.unwrap();
    +                e.disk().close(file).await.unwrap();
    +                e.disk().sync_dir("").await.unwrap();
    +                let (pool, wal, _) = reopen_with_redo(&e, log).await;
    +                e.sim_disk().set_faults(DiskFaults {
    +                    crash_after_io: Some(e.sim_disk().io_count() + crash_io),
    +                    ..DiskFaults::default()
    +                });
    +                let _ = grow(&pool, 2).await;
    +                let _ = pool.close().await;
    +                let _ = wal.close().await;
    +            })
    +            .unwrap();
    +            env.kill();
    +            env.sim_disk().set_faults(DiskFaults::default());
    +
    +            let e = env.clone();
    +            let pre_len = env
    +                .block_on(async move {
    +                    let (pool, wal, pre_len) = reopen_with_redo(&e, log).await;
    +                    grow(&pool, 2).await.unwrap();
    +                    wal.wait_durable(wal.insert_position()).await.unwrap();
    +                    pre_len
    +                })
    +                .unwrap();
    +            caught_unfsynced_growth += u32::from(pre_len > 3 * PAGE_SIZE as u64);
    +
    +            env.crash();
    +            let e = env.clone();
    +            env.block_on(async move {
    +                let file = e.disk().open(FILE).await.unwrap();
    +                let durable_len = e.disk().len(file).await.unwrap();
    +                e.disk().close(file).await.unwrap();
    +                let anchor = Anchor::new_log(geometry.segment_start(1).unwrap());
    +                let cfg = open::Config {
    +                    log,
    +                    buffer_limit: 256 << 10,
    +                    budget: unlimited(),
    +                };
    +                let mut max_slot_end = 0_u64;
    +                let opening = Opening::start(e.clone(), cfg, anchor, anchor.redo, &mut |rec| {
    +                    if rec.header().rm != 0 {
    +                        let (_, slot, _, _) = decode(rec.header().page_images, rec.body()).unwrap();
    +                        max_slot_end = max_slot_end.max((slot.get() + 1) * PAGE_SIZE as u64);
    +                    }
    +                })
    +                .await
    +                .unwrap();
    +                opening.close().await;
    +                assert!(
    +                    max_slot_end > 3 * PAGE_SIZE as u64 && max_slot_end <= durable_len,
    +                    "max_slot_end={max_slot_end} > durable_len={durable_len} (crash_io={crash_io}, seed={seed})"
    +                );
    +            })
    +            .unwrap();
    +        }
    +    }
    +    assert!(caught_unfsynced_growth > 10, "{caught_unfsynced_growth}");
    +}
  ──────
  5. Limits

  • Linux power-loss fault injection (dm-flakey): Finding F2 is established by static analysis of UringDisk::allocate, local_file_system, and the Linux kernel's fallocate/fsync/errseq_t paths rather than a live dm-flakey block-device fault-injection run, because the
  unprivileged review container (docker/test.sh) cannot create dmsetup block targets or loop mounts. On journaled ext4, xfs, and btrfs, I could not empirically rule out whether a transient failure exclusively on a trailing REQ_OP_FLUSH barrier (after journal write
  completion) could clear per-inode sync state without aborting the journal across all Linux 6.1+ kernels.
  • Full 64 TiB physical allocation: Allocating up to Slot::MAX (2^32 - 1, 64 TiB) was tested on SimDisk by advancing SPACE's next_slot counter near END_SLOT, not by allocating 64 TiB on a physical Linux filesystem.
  • Rule 1 confirmation: Confirmed. Before writing these findings, I read only the codebase, the brief (docs/review/phase-1/step-07-page-mapping.md), and the documents it names (docs/review/s4-review-prompt.md, docs/design/05-phase-1-decisions.md,
  docs/format/mapping.md, docs/format/wal.md), plus public Linux kernel documentation for Q2; I did not read docs/review/reports/, docs/review/audits/, commit messages, or git history (git log, git show), and all production code remains unmodified and uncommitted.
````

## Disposition

On `f77a10a`, the latest code, the reviewer's three failing tests still failed, except the forged image
of F1, which review 6A's header check already refused. The fixes are on `phase1-close`; P1-A20 states
the rules.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 records an allocation cannot produce | Fixed: `mapping::apply` validates a whole record before it changes anything (all five cases); redo refuses a second start from empty of a page in memory, and any redo error stops the pool, since a frame may hold half a change. Fixed slots for the space page and the root in redo were not added: a wrong slot reads a page whose ID does not match. | `0d9e24b` |
| F2 growth after a failed fsync on ext4 without a journal | Documented after an EGM review: P1-A20 assumes journaled file systems, and ext4 without a journal is not supported. The finding is from reading kernel code; `egm-design` doubts it, and no code changes until it is reproduced on dm-flakey, an item of the gate report. A slot past the end is now refused (F4), not read as zeros. | `0d9e24b` |
| F3 mapping pages through public calls | Fixed: `try_pin` never returns a mapping page; `Writer::init` and `change` refuse the mapping's resource manager. | `0d9e24b` |
| F4 a missing space page or root | Fixed in `Pool::read`: a slot past the end of the file is damage (XX001). No extra check at opening: the first use refuses it. | `0d9e24b` |
| F5 exhaustion is 54000 | Fixed: 53100, as P1-D3 has it; the doc of `Full` no longer claims the file's limit. | `0d9e24b` |
| F6 the scenario's length check | Fixed as suggested, through the new `Permit::counters`. A cached page is not reread from disk, as the reviewer noted; that part was not changed. | `503cee0` |
| F7.1 header and padding checks | Partly: the space page's unused bytes must be zero. Header fields of every entry lookup are not checked, since the checksum covers them and lookups are hot. | `0d9e24b` |
| F7.2 a failed larger growth | Fixed: the failure records its length, and a smaller growth is tried. | `0d9e24b` |

The reviewer's tests are kept (`89ba96c`). Two needed changes: counters are set in memory, since only an
allocation may log them now, and the redo test gives each case a pool of its own, since a refused
record stops the pool.
