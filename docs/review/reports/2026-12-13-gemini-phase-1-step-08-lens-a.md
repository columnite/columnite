# Phase 1 review, step 8 (B+tree with splits), lens A, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-08-btree.md](../phase-1/step-08-btree.md), lens A
- **Verdict:** reject. All findings were checked; what was done with each is under
  [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

````text
  S4 Review Report: Phase 1 Step 8 — B+tree with splits (Lens A)
    1. Verdict
    reject — Four blocking defects were found and reproduced with adversarial tests that fail on the unchanged code:

    1. node::apply (INSERT) panics on openable damaged pages with inflated GARBAGE (blocking under Q7 / Q6).
    2. node::apply (CUT, REMOVE, and INSERT) accepts records tree.rs cannot produce and leaves pages that fail Node::open — also causing a live Tree::put overwrite panic on damaged pages (blocking under Q6 / Q7).
    3. Tree::split_below returns Blocked::Restart instead of Blocked::Damaged when a damaged parent's fences contradict its full child's split separator, causing leaf_with_room / put to spin forever in a non-yielding loop allocating and dropping a page in every round
    instead of reporting XX001 (blocking under Q5).
    4. Node::open, Node::problem, and node::apply(REBUILD) accept nodes with low >= high (such as an empty leaf with low == high and sibling == self), breaking descend_from's rising-fence invariant and causing descents (put, get, ceiling, etc.) to spin forever without
    yielding (blocking under Q1 / Q5).
    ──────
    2. Findings
    F1 (Blocking, Q6 & Q7) — node::apply(INSERT) panics or overwrites the slot array when GARBAGE is inflated up to END - heap
    • Location: crates/btree/src/node.rs:105, crates/btree/src/node.rs:480-496.
    • Scenario: During WAL redo (crates/buffer/src/pool.rs:1048-1064) or on a damaged page, a full-page image restores a leaf with 8 entries of 2,000 bytes (heap = 280, gap = 200) whose GARBAGE field at offset 42 is 1,000. Node::open accepts it (1000 <= END - heap =
    16040), and node.room() reports 1,200. Applying INSERT of a 500-byte entry passes node.room() < 2 + entry.len(), sees node.gap() < 2 + entry.len(), and calls compact(page). compact re-lays out the 8 entries (heap stays 280, GARBAGE resets to 0), after which line
    489 computes node.heap - entry.len() (280 - 505), panicking with arithmetic underflow in debug and panicking in PageMut::body in release (panic = abort), crashing recovery instead of returning false (XX001). With a 210-byte value (entry.len() = 215), at = 65 does
    not panic, overwrites the slot array (SLOTS + 2 * 9 = 82 > free = 65), returns true, and leaves a page for which Node::open returns None.
    • Evidence: Tests insert_with_inflated_garbage_panics_instead_of_refusing and apply_leaves_pages_that_do_not_open (case 3) in crates/btree/src/node/tests.rs:308-384.
    • Suggested fix: After compact(page)? in insert (crates/btree/src/node.rs:488), re-check if node.gap() < 2 + entry.len() { return None; } (and validate Node::open(page.as_page())?.problem().is_none() at the end of apply).
    F2 (Blocking, Q6 & Q4) — CUT and REMOVE accept impossible records / damaged pages and leave unopenable pages (and panic live Tree::put overwrites)
    • Location: crates/btree/src/node.rs:503-533, crates/btree/src/tree.rs:240-246, crates/buffer/src/pool.rs:1418.
    • Scenario:
        1. cut (crates/btree/src/node.rs:529-532) checks count != 0, sibling != 0, and compare(first, high) == Equal, but checks neither !high.is_empty(), nor high > low, nor that the result opens. On an openable page whose entry at count has key length 0, CUT(count =
        1, sibling = 5, high = b"") returns true and writes SIBLING = 5 with HIGH = (0, 0), which Node::open (crates/btree/src/node.rs:117) refuses.
        2. remove (crates/btree/src/node.rs:505-517) sets GARBAGE = old_garbage + entry.len() without checking garbage <= END - node.heap. On a leaf whose GARBAGE was damaged to END - heap: in redo, REMOVE returns true and leaves a page that Node::open refuses; in
        live Tree::put overwriting an existing key, place succeeds (found: true), write logs and applies REMOVE (corrupting GARBAGE > END - heap), and the immediately following INSERT fails Node::open and panics at crates/buffer/src/pool.rs:1418 instead of returning
        Err(TreeError::Damaged).
    • Evidence: Tests apply_leaves_pages_that_do_not_open (cases 1 & 2) in crates/btree/src/node/tests.rs:337-367 and live_put_overwrite_on_inflated_garbage_panics in crates/btree/src/tree/tests.rs:730-748.
    • Suggested fix: In cut, require !high.is_empty(), high.len() <= MAX_KEY, and node.side(high) == Side::Here && node.page.compare(node.low.clone(), high) == Ordering::Less. In remove, require garbage <= END - node.heap. End apply by verifying Node::open(page.
    as_page()).is_some() (or problem().is_none()), and in Tree::place when found is true (or in Node::open), verify GARBAGE + entry.all().len() <= END - node.heap.

    F3 (Blocking, Q5) — split_below returns Blocked::Restart on parent/child fence contradiction, causing put to spin forever allocating and dropping pages

    • Location: crates/btree/src/tree.rs:478-480, crates/btree/src/tree.rs:432, crates/btree/src/tree.rs:363-376.
    • Scenario: In split (crates/btree/src/tree.rs:401-403), permit.allocate(1).await acquires the pool's exclusive allocation Turn before self.descend(permit, key, level + 1).await finds parent. Since every split requires an allocation Turn, parent cannot split
    afterwards; and because with_new already checked left.level() == level && left.side(key) == Side::Here (crates/btree/src/tree.rs:414), on any undamaged tree [left.low(), left.high()) lies inside [parent.low(), parent.high()), so parent.level() == level + 1 and
    parent.side(separator) == Side::Here always hold. When inter-page damage leaves a full leaf L whose high fence and entries extend past its parent P's high fence H_P (while both P and L pass Node::problem() individually), put(probe) with probe < H_P descends P -> L,
    sees L full, allocates a page, computes separator >= H_P, hits parent.side(separator) != Side::Here at line 478, returns Blocked::Restart -> Ok(None), drops the allocated page, and repeats in a non-yielding tight loop forever instead of returning
    TreeError::Damaged.
    • Evidence: Test put_on_contradicting_parent_fence_spins_forever in crates/btree/src/tree/tests.rs:596-677.
    • Suggested fix: At crates/btree/src/tree.rs:478-480, return Err(Blocked::Damaged(w.page(1).page_id())) instead of Err(Blocked::Restart).
    F4 (Blocking, Q1 & Q5) — Node::open, Node::problem, and REBUILD allow low >= high, causing descend_from and ceiling to loop forever on damaged sibling cycles
    • Location: crates/btree/src/node.rs:115-118, crates/btree/src/node.rs:277-306, crates/btree/src/tree.rs:307-338.
    • Scenario: descend_from claims "The fences rise, so a circle is impossible" (crates/btree/src/tree.rs:308) and checks only *low == node.low() after Step::Right. However, Node::open never checks low < high when !high.is_empty(), and Node::problem skips entry
    checks when count == 0. Thus node::apply(REBUILD) itself accepts an empty leaf with low = b"b", high = b"b", and sibling = Some(self) (problem() == None). Any put or get for b"z" steps Right to self with expected low = b"b", matches node.low() == b"b", and loops
    forever without yielding.
    • Evidence: Test descent_on_equal_fence_self_sibling_spins_forever in crates/btree/src/tree/tests.rs:683-723.
    • Suggested fix: In Node::open (crates/btree/src/node.rs:117), require (high.is_empty() || page.compare(low.clone(), &page_slice_of_high) == Ordering::Less) (i.e. compare low against high and also reject page.u64_at(SIBLING) == page.page_id().get()).
    F5 (Major, Q6) — node::apply accepts REBUILD over non-root nodes, entries/fences exceeding MAX_KEY/MAX_ENTRY, and child PageId(0)
    • Location: crates/btree/src/node.rs:28-30, crates/btree/src/node.rs:229-232, crates/btree/src/node.rs:451-456, crates/btree/src/node.rs:470-484.
    • Scenario:
        1. rebuild claims // A new page, or the root when it is split (crates/btree/src/node.rs:452), but when found.page_type().is_some() it checks only Node::open(found).is_some() && found.owner() == owner.raw(), allowing REBUILD over any existing non-root node (or
        shrinking/adding fences to an existing root).
        2. MAX_KEY (2,040) and MAX_ENTRY (2,048) are never referenced anywhere in node.rs. If redo replays a corrupt/forged INSERT or REBUILD with a 5,000-byte key (apply returns true and check::check passes), a subsequent live Tree::split on that leaf picks the 5,
        000-byte separator, exceeding the MAX_KEY-based WAL credit reserved at crates/btree/src/tree.rs:398-406 and panicking the server at crates/wal/src/buffer.rs:115.
        3. Node::child (crates/btree/src/node.rs:231) accepts child ID 0 (PageId::new(0)), which tree.rs never produces.
    • Evidence: Test apply_accepts_non_root_rebuild_inverted_cut_and_oversized_entry in crates/btree/src/node/tests.rs:390-424.
    • Suggested fix: When found.page_type().is_some() in rebuild, require old_node.low.is_empty() && old_node.high.is_empty() && level == old_node.level() + 1 && low.is_empty() && high.is_empty() && sibling == 0 && count == 2. Enforce key.len() <= MAX_KEY and entry.
    len() <= ENTRY + MAX_ENTRY (and fence lengths <= MAX_KEY) in Node::problem, insert, cut, and rebuild. Reject id == 0 in Node::child.
    F6 (Moderate, Q7) — Node::problem misses overlapping heap slices, non-zero heap garbage bytes, and non-zero page.flags()
    • Location: crates/btree/src/node.rs:94-124, crates/btree/src/node.rs:277-306, crates/btree/src/node.rs:462.
    • Scenario: Node::problem verifies used + GARBAGE == END - self.heap and zero bytes in SLOTS + 2 * count .. heap, but neither checks that low, high, and entry(0..count).all() are disjoint nor checks that unreferenced bytes inside heap..END are zero
    (docs/format/btree.md:37). Pointing LOW at entry(0)'s key while leaving the original 5-byte fence unreferenced in heap..END passes Node::open, Node::problem() == None, and check::check, after which REMOVE(0) zeroes entry(0) (crates/btree/src/node.rs:509) and
    silently wipes node.low() to [0; 5]. Also, page.flags() == 0 (docs/format/btree.md:17) is never checked in Node::open or Node::problem, nor cleared in rebuild.
    • Evidence: Test problem_misses_overlapping_fence_corrupted_by_remove in crates/btree/src/node/tests.rs:430-449.
    • Suggested fix: Sort all non-empty heap ranges (low, high, entries) in Node::problem, verify adjacent prev.end <= next.start and that every byte in the gaps between them in heap..END is 0, check self.page.flags() == 0 in Node::open, and call page.set_flags(0) in
    rebuild.
    F7 (Minor, Q10 & Q11) — Simulation/test gaps on descend_from low-fence check and read LSNs; inaccurate TooLong message and Damaged hint

    • Location: testing/sim/src/tree.rs:193-210, crates/btree/src/tree.rs:48, crates/btree/src/tree.rs:74, crates/btree/src/tree.rs:316, crates/btree/src/tree.rs:359.
    • Scenario: (1) Dropping || low.as_ref().is_some_and(|low| *low != node.low()) at crates/btree/src/tree.rs:316 passed all 17 existing unit tests and all 150 seeds of columnite-sim tree::; and World::operate discards get/scan LSNs and updates self.now before
    wait_durable, so a reader returning Lsn::ZERO would pass undetected. (2) TreeError::TooLong prints "an index entry is longer than 2048 bytes" even for a 2,041–2,048-byte key with an empty value (rejected by key.len() > MAX_KEY, not MAX_ENTRY), and
    TreeError::Damaged always hints "restore from a backup" even when triggered by a wrong Owner argument or software defect that passed CRC32C verification.
    • Evidence: Deliberate-bug run of columnite-btree + columnite-sim tree:: (exit 0) and new test descent_detects_mismatched_sibling_low_fence (crates/btree/src/tree/tests.rs:466-491).
    • Suggested fix: Record confirmed read answers at their returned Lsn in testing/sim/src/tree.rs and verify they survive crashes after wait_durable(lsn); distinguish key-length (> 2040) vs entry-length (> 2048) in TreeError::TooLong (or state "a key is longer than
    2040 bytes or an entry is longer than 2048 bytes"); align Damaged::hint with columnitectl check.
    ──────
    3. Answers

    • Q1: yes — on undamaged trees concurrent splits cannot reach a wrong node, loop, or falsely report Damaged because child low fences never change after creation and Tree::node checks owner (crates/btree/src/tree.rs:198-201, 299-338), but on damaged pages
    Node::open allows low >= high so descend_from loops forever on a self/cyclic sibling (crates/btree/src/node.rs:115-118).
    • Q2: yes — each grow and split_below executes with its mapping updates in one atomic Pool::with_new group leaving a valid tree after every group and crash (crates/btree/src/tree.rs:411-496, crates/buffer/src/pool.rs:608-678), and because one split per level
    always makes >= 3,014 bytes of room, a crash leaves at most one extra split on each level of the cascade (up to m splits across m levels, crates/btree/src/tree.rs:372-375).
    • Q3: yes — only the immutable is_root page-ID test precedes allocate, while level, fences, room, Half::new, and parent position are all decided inside with_new after holding the exclusive allocation Turn across the parent descent, so a stale parent cannot falsely
    trigger split_below's Damaged check on an undamaged tree (crates/btree/src/tree.rs:393-430, 478-485).
    • Q4: no — put, delete, split, and multi-tree callers (Table::commit) check every place and room requirement before the first init/change, and on valid pages place requires full entry_space even before write's REMOVE frees the old entry (crates/btree/src/tree.
    rs:216-246, 636-640, 661-668, crates/storage/src/table.rs:876-912), though on a damaged page with GARBAGE == END - heap write panics after REMOVE (crates/buffer/src/pool.rs:1418).
    • Q5: no — although leaf_with_room propagates Refused::Damaged from place (crates/btree/src/tree.rs:368), put still spins forever without yielding instead of reporting XX001 when split_below returns Blocked::Restart on a damaged parent high fence
    (crates/btree/src/tree.rs:478-480) or when descend_from meets a low == high self-sibling (crates/btree/src/tree.rs:310-338).
    • Q6: no — 0..=7 zero padding bytes are accepted and an 8th refused (crates/btree/src/node.rs:416-419) and CUT rejects sibling == 0 (crates/btree/src/node.rs:529), but CUT neither checks high > low nor checks that the result opens (leaving an unopenable page on
    empty high), REMOVE/INSERT on inflated GARBAGE leave unopenable pages or panic, REBUILD overwrites non-root nodes of the same owner, and MAX_KEY/MAX_ENTRY are unchecked (crates/btree/src/node.rs:451-533).
    • Q7: no — while heap < SLOTS + 2*count and offsets near u16::MAX are rejected and btree.md's example matches byte-for-byte (crates/btree/src/node.rs:103-114, 183-194, crates/btree/src/node/tests.rs:282-302), GARBAGE near END - heap passes Node::open and panics
    node::apply(INSERT) at node.heap - entry.len() (crates/btree/src/node.rs:105, 489), and Node::problem misses overlapping fences/entries and non-zero heap garbage (crates/btree/src/node.rs:277-306).
    • Q8: yes — 16,256 payload bytes hold >= 5 max 2,054-byte entries plus two 2,040-byte fences, split_point always leaves >= 6 free bytes in a cut full last node (>= 12,162 on the right) and >= 5,068 left / >= 3,014 right in general splits, and split's WAL credit
    (32,672 <= MAX_RECORD) bounds every record whenever keys obey <= MAX_KEY (crates/btree/src/node.rs:28-50, 252-270, crates/btree/src/tree.rs:398-406).
    • Q9: yes — every leaf change stamps page_lsn synchronously (crates/buffer/src/pool.rs:665-670), WAL durability advances only at complete batch/group ends (crates/wal/src/buffer.rs:244-312), get/scan/ceiling/floor and no-op delete return the max page_lsn of leaves
    read with no .await after leaf (crates/btree/src/tree.rs:506-614, 657-675), and floor's no-removal requirement is documented on Tree::floor (crates/btree/src/tree.rs:587-588).
    • Q10: yes — check.rs catches CUT without INSERT, skipped siblings, doubly-reachable nodes, reachable sibling cycles, and a last node with a sibling (crates/btree/src/check.rs:94-118), but testing/sim/src/tree.rs discards read LSNs and mutates World::now before
    wait_durable so it misses non-durable get/scan answers (testing/sim/src/tree.rs:193-210, 228), and existing tests missed dropping descend_from's low-fence check (crates/btree/src/tree.rs:316).
    • Q11: no — TreeError::Damaged hints "restore from a backup" even for wrong-owner caller bugs or writer bugs that passed checksum verification (crates/btree/src/tree.rs:74, 199), and TreeError::TooLong falsely says "an index entry is longer than 2048 bytes" for a
    2,041..=2,048-byte key with an empty value (crates/btree/src/tree.rs:48, 359).
    ──────
    4. Tests
    Passing adversarial tests (with 1-line mutation proofs, reverted)
    1. tree::tests::descent_detects_mismatched_sibling_low_fence (crates/btree/src/tree/tests.rs:466-491)
        • What it tries: Pins left leaf L_0, corrupts right sibling L_1's low fence so L_1.low() != L_0.high(), and steps right via descend_from.
        • Unchanged code (exit 0): test tree::tests::descent_detects_mismatched_sibling_low_fence ... ok
        • Mutation: Removed || low.as_ref().is_some_and(|low| *low != node.low()) at crates/btree/src/tree.rs:316 (reverted).
        • Mutated run (exit 101):
          thread 'tree::tests::descent_detects_mismatched_sibling_low_fence' (3411119) panicked at crates/btree/src/tree/tests.rs:489:9:
          assertion failed: matches!(found, Err(TreeError::Damaged(_)))
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 19 filtered out; finished in 0.01s
    2. tree::tests::concurrent_split_while_other_task_splits_node_and_parent (crates/btree/src/tree/tests.rs:497-535)
        • What it tries: Holds the allocation turn while two tasks pin the same full leaf under a full parent; on release, task 1 splits both parent and leaf while task 2 waits between descend and with_new, verifying task 2 restarts cleanly without reporting Damaged.
        • Unchanged code (exit 0): test tree::tests::concurrent_split_while_other_task_splits_node_and_parent ... ok
        • Mutation: Changed return Err(Blocked::Restart); to return Err(Blocked::Damaged(w.page(0).page_id())); at crates/btree/src/tree.rs:415 (reverted).
        • Mutated run (exit 101):
          thread 'tree::tests::concurrent_split_while_other_task_splits_node_and_parent' (3426262) panicked at crates/btree/src/tree/tests.rs:526:53:
          called `Result::unwrap()` on an `Err` value: Damaged(PageId(1))
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 19 filtered out; finished in 0.01s
    3. tree::tests::max_keys_and_entries_to_four_levels_in_all_orders (crates/btree/src/tree/tests.rs:541-573)
        • What it tries: Inserts 320 (2040B key, 8B value) entries in ascending, descending, and pseudo-random order to >= 4 levels while triggering begin_checkpoint() (forcing full-page images in split groups), plus mixes a 2,048B entry with 200 small entries, then
        runs check.
        • Unchanged code (exit 0): test tree::tests::max_keys_and_entries_to_four_levels_in_all_orders ... ok
        • Mutation: Changed log_len(REBUILD_HEAD + BODY.len()) to log_len(REBUILD_HEAD) at crates/btree/src/tree.rs:404 (reverted).
        • Mutated run (exit 101):
          thread 'tree::tests::max_keys_and_entries_to_four_levels_in_all_orders' (3430618) panicked at crates/wal/src/buffer.rs:115:9:
          a WAL group of 79880 bytes exceeds its credit of 69648
          test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 19 filtered out; finished in 0.05s
    Failing adversarial tests (fail on unchanged code)
    4. node::tests::insert_with_inflated_garbage_panics_instead_of_refusing — INSERT on an openable leaf with GARBAGE = 1000 panics after compact (F1).
    5. node::tests::apply_leaves_pages_that_do_not_open — CUT, REMOVE, and INSERT each return true while leaving a page that fails Node::open (F1, F2).
    6. node::tests::apply_accepts_non_root_rebuild_inverted_cut_and_oversized_entry — REBUILD over non-root leaf, CUT with high < low, and INSERT > MAX_KEY/MAX_ENTRY all return true (F2, F5).
    7. node::tests::problem_misses_overlapping_fence_corrupted_by_remove — Node::problem() returns None on overlapping LOW fence + entry, and REMOVE zeroes LOW (F6).
    8. tree::tests::put_on_contradicting_parent_fence_spins_forever — put hangs in a non-yielding endless loop (bounded by 2s thread timeout; SimConfig::max_steps alone cannot preempt it because cached pages never yield) instead of reporting XX001 (F3).
    9. tree::tests::descent_on_equal_fence_self_sibling_spins_forever — put hangs in a non-yielding endless loop on a REBUILD-created low == high self-sibling leaf that passed Node::problem() (F4).
    10. tree::tests::live_put_overwrite_on_inflated_garbage_panics — live Tree::put overwrite panics in Writer::record after REMOVE pushes GARBAGE past END - heap (F2).
    • Full cargo test -p columnite-btree run on unchanged production code (exit 101):
      ---- node::tests::apply_leaves_pages_that_do_not_open stdout ----
      thread 'node::tests::apply_leaves_pages_that_do_not_open' (3508217) panicked at crates/btree/src/node/tests.rs:372:5:
      ["CUT left sibling != 0 with empty high fence", "REMOVE pushed GARBAGE above END - heap", "INSERT overwrote slot array so free < SLOTS + 2*count"]
      ---- node::tests::apply_accepts_non_root_rebuild_inverted_cut_and_oversized_entry stdout ----
      thread 'node::tests::apply_accepts_non_root_rebuild_inverted_cut_and_oversized_entry' (3508216) panicked at crates/btree/src/node/tests.rs:412:5:
      ["REBUILD over non-root leaf", "CUT with high fence below low fence", "INSERT exceeding MAX_KEY and MAX_ENTRY"]
      ---- node::tests::insert_with_inflated_garbage_panics_instead_of_refusing stdout ----
      thread 'node::tests::insert_with_inflated_garbage_panics_instead_of_refusing' (3508222) panicked at crates/btree/src/node.rs:489:36:
      attempt to subtract with overflow
      ---- node::tests::problem_misses_overlapping_fence_corrupted_by_remove stdout ----
      thread 'node::tests::problem_misses_overlapping_fence_corrupted_by_remove' (3508223) panicked at crates/btree/src/node/tests.rs:433:5:
      problem=None, low after REMOVE=[0, 0, 0, 0, 0]
      ---- tree::tests::live_put_overwrite_on_inflated_garbage_panics stdout ----
      thread 'tree::tests::live_put_overwrite_on_inflated_garbage_panics' (3508239) panicked at crates/buffer/src/pool.rs:1418:9:
      change 2/2 does not fit to PageId(1)
      ---- tree::tests::descent_on_equal_fence_self_sibling_spins_forever stdout ----
      thread 'tree::tests::descent_on_equal_fence_self_sibling_spins_forever' (3508235) panicked at crates/btree/src/tree/tests.rs:722:28:
      descent hung in a non-yielding endless loop (2s timeout)
      ---- tree::tests::put_on_contradicting_parent_fence_spins_forever stdout ----
      thread 'tree::tests::put_on_contradicting_parent_fence_spins_forever' (3508242) panicked at crates/btree/src/tree/tests.rs:676:28:
      put hung in a non-yielding endless loop (2s timeout)

      test result: FAILED. 20 passed; 7 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.41s
    Test diff (git diff)
      diff --git a/crates/btree/src/node/tests.rs b/crates/btree/src/node/tests.rs
      index 13d5eee..d2f2b9b 100644
      --- a/crates/btree/src/node/tests.rs
      +++ b/crates/btree/src/node/tests.rs
      @@ -300,3 +300,139 @@ fn bytes_of_the_format() {
               b"\x05\0\0\x80\x01\0\x01\0\x4d\0\0\0\0\0\0\0\x01\0\x01\0\0\0\0\0ac\x01\0\x08\0a12345678"
           );
       }
      +
      +/// Adversarial (Q6/Q7): inflating `GARBAGE` up to `END - heap` passes
      +/// `Node::open`, makes `node.room()` overstate free space, and makes `INSERT`
      +/// panic after `compact` instead of returning `false`.
      +#[test]
      +fn insert_with_inflated_garbage_panics_instead_of_refusing() {
      +    let mut twin = Twin::new(&contents(0, &[], &[]));
      +    for n in 0..8u8 {
      +        assert!(twin.put(&[n * 10], &[n; 2000]));
      +    }
      +    let mut bytes = twin.0;
      +    // `heap` is 280 (`END - heap` = 16,040), so `GARBAGE = 1000` passes `Node::open`.
      +    bytes[GARBAGE..GARBAGE + 2].copy_from_slice(&1000_u16.to_le_bytes());
      +    assert!(Node::open(Page::from_bytes(&bytes).unwrap()).is_some());
      +    let applied = with(&mut bytes, |page| {
      +        apply(change(INSERT, &insert_body(8, &[99], &[7; 500])), page)
      +    });
      +    assert!(!applied);
      +}
      +
      +/// Adversarial (Q6): `CUT`, `REMOVE` and `INSERT` can all return `true` while
      +/// leaving a page for which `Node::open` returns `None`.
      +#[test]
      +fn apply_leaves_pages_that_do_not_open() {
      +    let mut broken = Vec::new();
      +
      +    // 1. `CUT` with non-zero sibling and empty high fence.
      +    let mut cut_page = Twin::new(&contents(0, &[], &[]));
      +    assert!(cut_page.put(b"a", b"1") && cut_page.put(b"b", b"2"));
      +    let mut bytes = cut_page.0;
      +    let second_slot = usize::from(u16::from_le_bytes([bytes[66], bytes[67]]));
      +    bytes[second_slot..second_slot + 2].copy_from_slice(&0_u16.to_le_bytes());
      +    assert!(Node::open(Page::from_bytes(&bytes).unwrap()).is_some());
      +    if with(&mut bytes, |p| {
      +        apply(change(CUT, &cut_body(1, PageId::new(5), b"")), p)
      +    }) && Node::open(Page::from_bytes(&bytes).unwrap()).is_none()
      +    {
      +        broken.push("CUT left sibling != 0 with empty high fence");
      +    }
      +
      +    // 2. `REMOVE` pushing `GARBAGE` past `END - heap`.
      +    let mut rem_page = Twin::new(&contents(0, &[], &[]));
      +    assert!(rem_page.put(b"a", b"12"));
      +    let mut bytes = rem_page.0;
      +    let heap = usize::from(Page::from_bytes(&bytes).unwrap().free());
      +    let max_garbage = u16::try_from(END - heap).unwrap();
      +    bytes[GARBAGE..GARBAGE + 2].copy_from_slice(&max_garbage.to_le_bytes());
      +    assert!(Node::open(Page::from_bytes(&bytes).unwrap()).is_some());
      +    if with(&mut bytes, |p| apply(change(REMOVE, &remove_body(0)), p))
      +        && Node::open(Page::from_bytes(&bytes).unwrap()).is_none()
      +    {
      +        broken.push("REMOVE pushed GARBAGE above END - heap");
      +    }
      +
      +    // 3. `INSERT` after `compact` overwriting the slot array (`free < SLOTS + 2*count`).
      +    let mut ins_page = Twin::new(&contents(0, &[], &[]));
      +    for n in 0..8u8 {
      +        assert!(ins_page.put(&[n * 10], &[n; 2000]));
      +    }
      +    let mut bytes = ins_page.0;
      +    bytes[GARBAGE..GARBAGE + 2].copy_from_slice(&1000_u16.to_le_bytes());
      +    assert!(Node::open(Page::from_bytes(&bytes).unwrap()).is_some());
      +    if with(&mut bytes, |p| {
      +        apply(change(INSERT, &insert_body(8, &[99], &[7; 210])), p)
      +    }) && Node::open(Page::from_bytes(&bytes).unwrap()).is_none()
      +    {
      +        broken.push("INSERT overwrote slot array so free < SLOTS + 2*count");
      +    }
      +
      +    assert!(broken.is_empty(), "{broken:?}");
      +}
      +
      +/// Adversarial (Q6): `node::apply` accepts records `tree.rs` can never produce:
      +/// `REBUILD` over an existing non-root leaf, `CUT` with a high fence below the
      +/// low fence, and `INSERT` exceeding `MAX_KEY` / `MAX_ENTRY`.
      +#[test]
      +fn apply_accepts_non_root_rebuild_inverted_cut_and_oversized_entry() {
      +    let mut accepted = Vec::new();
      +
      +    // 1. `REBUILD` over an existing non-root leaf of the same owner.
      +    let mut non_root = Twin::new(&contents(0, b"a", b"c"));
      +    assert!(non_root.put(b"b", b"1"));
      +    let mut replacement = contents(0, b"x", b"z");
      +    replacement.entries.push(encode_entry(b"y", b"2"));
      +    if non_root.apply(REBUILD, &replacement.body()) {
      +        accepted.push("REBUILD over non-root leaf");
      +    }
      +
      +    // 2. `CUT` with new high fence (`"a"`) below low fence (`"m"`).
      +    let mut inverted = Twin::new(&contents(0, b"m", &[]));
      +    assert!(inverted.put(b"m", b"1") && inverted.put(b"n", b"2"));
      +    let mut bytes = inverted.0;
      +    let second_slot = usize::from(u16::from_le_bytes([bytes[66], bytes[67]]));
      +    bytes[second_slot + 4] = b'a';
      +    if with(&mut bytes, |p| {
      +        apply(change(CUT, &cut_body(1, PageId::new(9), b"a")), p)
      +    }) {
      +        let problem = Node::open(Page::from_bytes(&bytes).unwrap())
      +            .and_then(|n| n.problem());
      +        assert_eq!(problem, Some("a key is outside of the fences"));
      +        accepted.push("CUT with high fence below low fence");
      +    }
      +
      +    // 3. `INSERT` with key longer than `MAX_KEY` and entry longer than `MAX_ENTRY`.
      +    let mut oversized = Twin::new(&contents(0, &[], &[]));
      +    if oversized.put(&vec![b'k'; MAX_KEY + 100], b"value") {
      +        accepted.push("INSERT exceeding MAX_KEY and MAX_ENTRY");
      +    }
      +
      +    assert!(accepted.is_empty(), "{accepted:?}");
      +}
      +
      +/// Adversarial (Q7): `Node::problem` accepts a low fence overlapping an entry
      +/// when `GARBAGE` compensates for the overlap, allowing `REMOVE` to zero the
      +/// low fence in place.
      +#[test]
      +fn problem_misses_overlapping_fence_corrupted_by_remove() {
      +    let mut twin = Twin::new(&contents(0, b"bbbbb", &[]));
      +    assert!(twin.put(b"bbbbb", b"x"));
      +    let mut bytes = twin.0;
      +    let slot0 = u16::from_le_bytes([bytes[SLOTS], bytes[SLOTS + 1]]);
      +    // Point `LOW` at `entry(0)`'s key (`slot0 + 4..slot0 + 9`), leaving the
      +    // original 5-byte fence at `END - 5..END` as non-zero unreferenced bytes
      +    // while `used (5 + 10) + GARBAGE (0) == END - heap (15)` still holds!
      +    bytes[LOW..LOW + 2].copy_from_slice(&(slot0 + 4).to_le_bytes());
      +    bytes[LOW + 2..LOW + 4].copy_from_slice(&5_u16.to_le_bytes());
      +    let node = Node::open(Page::from_bytes(&bytes).unwrap()).unwrap();
      +    let problem = node.problem();
      +    assert!(with(&mut bytes, |p| apply(change(REMOVE, &remove_body(0)), p)));
      +    let after = Node::open(Page::from_bytes(&bytes).unwrap()).unwrap();
      +    assert!(
      +        problem.is_some() && after.low() == b"bbbbb",
      +        "problem={problem:?}, low after REMOVE={:?}",
      +        after.low()
      +    );
      +}
      diff --git a/crates/btree/src/tree/tests.rs b/crates/btree/src/tree/tests.rs
      index 45c95b9..e1f0b66 100644
      --- a/crates/btree/src/tree/tests.rs
      +++ b/crates/btree/src/tree/tests.rs
      @@ -461,3 +461,290 @@ fn errors_speak_for_their_source() {
               assert!(error.hint().is_some());
           }
       }
      +
      +/// Stepping right checks that the sibling's low fence equals the high fence
      +/// the descent came from.
      +#[test]
      +fn descent_detects_mismatched_sibling_low_fence() {
      +    run(|e| async move {
      +        let apply: columnite_buffer::change::Apply = |change, page| {
      +            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
      +            if change.body.windows(7).any(|w| w == b"bad_low") {
      +                let low_at = usize::from(page.as_page().u16_at(44));
      +                if low_at >= 64 {
      +                    page.put(low_at, b"a");
      +                }
      +            }
      +            done
      +        };
      +        let (tree, wal) = start_with(&e, 3 * SPLIT_PINS, apply).await;
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        for n in 0..10u8 {
      +            tree.put(&permit, &[b'm' + n], &[n; 2000]).await.unwrap();
      +        }
      +        let late = tree.pool.permit(2).await.unwrap();
      +        let first = tree.descend(&late, b"m", 0).await.unwrap();
      +        tree.put(&permit, b"z_bad_low", b"1").await.unwrap();
      +        let found = tree.descend_from(&late, first, b"z", 0).await;
      +        assert!(matches!(found, Err(TreeError::Damaged(_))));
      +        drop((late, permit));
      +        close(tree, wal).await;
      +    });
      +}
      +
      +/// Two tasks: one waits in `split` at `allocate` while the other splits both
      +/// the parent and the same leaf; the waiting task restarts inside `with_new`
      +/// and never reports `Damaged`.
      +#[test]
      +fn concurrent_split_while_other_task_splits_node_and_parent() {
      +    use columnite_sys::Env as _;
      +    use std::time::Duration;
      +    run(|e| async move {
      +        let (tree, wal) = start(&e, 8 * SPLIT_PINS).await;
      +        let setup = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        let big = |prefix: u8, sub: u8| {
      +            let mut k = vec![prefix; MAX_KEY];
      +            k[1] = sub;
      +            k
      +        };
      +        // Seven full leaves of max-sized keys fill the level-1 parent too.
      +        for p in (10..=70u8).step_by(10) {
      +            for s in (0..60u8).step_by(10) {
      +                tree.put(&setup, &big(p, s), &[1; 8]).await.unwrap();
      +            }
      +        }
      +        let hold = setup.allocate(1).await.unwrap();
      +        let t1 = tree.clone();
      +        let splitter = e.spawn(async move {
      +            let p = t1.pool.permit(SPLIT_PINS).await.unwrap();
      +            t1.put(&p, &big(10, 61), &[2; 8]).await.unwrap();
      +        });
      +        e.sleep(Duration::from_micros(20)).await;
      +        let t2 = tree.clone();
      +        let waiter = e.spawn(async move {
      +            let p = t2.pool.permit(SPLIT_PINS).await.unwrap();
      +            t2.put(&p, &big(10, 99), &[9; 8]).await.unwrap();
      +        });
      +        e.sleep(Duration::from_micros(20)).await;
      +        drop(hold);
      +        splitter.await;
      +        waiter.await;
      +        drop(setup);
      +        let summary = checked(&tree).await;
      +        assert!(summary.levels >= 3 && summary.entries == 44, "{summary:?}");
      +        close(tree, wal).await;
      +    });
      +}
      +
      +/// Maximum-length keys (2,040 bytes) and maximum-length entries (2,048 bytes)
      +/// reach four levels in ascending, descending and pseudo-random order, and mix
      +/// with tiny entries.
      +#[test]
      +fn max_keys_and_entries_to_four_levels_in_all_orders() {
      +    for order in 0..3u8 {
      +        run(move |e| async move {
      +            let (tree, wal) = start(&e, 2 * SPLIT_PINS).await;
      +            let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +            let total = 320u64;
      +            let key = |n: u64| [vec![b'x'; MAX_KEY - 8], n.to_be_bytes().to_vec()].concat();
      +            for i in 0..total {
      +                if i % 25 == 5 {
      +                    let _ = tree.pool.begin_checkpoint();
      +                }
      +                let n = match order {
      +                    0 => i,
      +                    1 => total - 1 - i,
      +                    _ => i * 197 % total,
      +                };
      +                tree.put(&permit, &key(n), &n.to_le_bytes()).await.unwrap();
      +            }
      +            // Also mix a huge 2,048-byte entry next to many small entries.
      +            tree.put(&permit, &[b'!'; MAX_KEY], &[9; 8]).await.unwrap();
      +            for s in 0..200u16 {
      +                tree.put(&permit, &s.to_be_bytes(), b"").await.unwrap();
      +            }
      +            drop(permit);
      +            let summary = checked(&tree).await;
      +            assert!(
      +                summary.levels >= 4 && summary.entries == total + 201,
      +                "order {order}: {summary:?}"
      +            );
      +            close(tree, wal).await;
      +        });
      +    }
      +}
      +
      +/// Runs `f` on a thread and returns `None` if it does not finish within
      +/// `timeout` (a cached tight loop never yields to `SimEnv`, so `max_steps`
      +/// alone cannot preempt it).
      +#[allow(clippy::disallowed_methods)]
      +fn run_bounded<T: Send + 'static>(
      +    timeout: std::time::Duration,
      +    f: impl FnOnce() -> T + Send + 'static,
      +) -> Option<T> {
      +    let (tx, rx) = std::sync::mpsc::channel();
      +    drop(std::thread::spawn(move || {
      +        let _ = tx.send(f());
      +    }));
      +    rx.recv_timeout(timeout).ok()
      +}
      +
      +/// Adversarial (Q5): when a parent's high fence is damaged below its full
      +/// child's split separator (while every page passes `Node::problem` alone),
      +/// `split_below` returns `Blocked::Restart` and `put` spins forever without
      +/// yielding, allocating and dropping a page in every round instead of
      +/// reporting `XX001`.
      +#[test]
      +fn put_on_contradicting_parent_fence_spins_forever() {
      +    let finished = run_bounded(std::time::Duration::from_secs(2), || {
      +        let env = SimEnv::new(
      +            1,
      +            SimConfig {
      +                max_steps: 50_000,
      +                ..SimConfig::default()
      +            },
      +        );
      +        let e = env.clone();
      +        env.block_on(async move {
      +            let (tree, _wal) = start(&e, 4 * SPLIT_PINS).await;
      +            let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +            let big = |p: u8, s: u8| {
      +                let mut k = vec![p; MAX_KEY];
      +                k[1] = s;
      +                k
      +            };
      +            for p in (10..=90u8).step_by(10) {
      +                for s in (0..50u8).step_by(10) {
      +                    tree.put(&permit, &big(p, s), &[1; 8]).await.unwrap();
      +                }
      +            }
      +            let p0 = tree.descend(&permit, &big(10, 0), 1).await.unwrap();
      +            let (h_p, leaf_id, leaf_low) = p0
      +                .read(|page| {
      +                    let n = Node::open(page).unwrap();
      +                    let last = n.count() - 1;
      +                    let low = n.bytes(n.entry(last).unwrap().key);
      +                    (n.high().unwrap(), n.child(last).unwrap(), low)
      +                })
      +                .unwrap();
      +            drop(p0);
      +            assert!(h_p[0] < 0xF0);
      +            let leaf_pin = permit.page(leaf_id).await.unwrap();
      +            let sib = leaf_pin
      +                .read(|p| Node::open(p).unwrap().sibling().unwrap())
      +                .unwrap();
      +            let mut poison_entries = Vec::new();
      +            for (i, b0) in [leaf_low[0] + 1, leaf_low[0] + 2, 0xD0, 0xD5, 0xDA]
      +                .into_iter()
      +                .enumerate()
      +            {
      +                let mut k = vec![b0; MAX_KEY];
      +                k[2..8].copy_from_slice(b"POISON");
      +                k[8] = u8::try_from(i).unwrap();
      +                poison_entries.push(encode_entry(&k, &[7; 8]));
      +            }
      +            let high = vec![0xFE; MAX_KEY];
      +            let bad_leaf = Contents {
      +                owner: OWNER,
      +                level: 0,
      +                sibling: Some(sib),
      +                low: &leaf_low,
      +                high: &high,
      +                entries: poison_entries,
      +            };
      +            let credit = tree
      +                .pool
      +                .credit(log_len(REBUILD_HEAD + BODY.len()), 1)
      +                .await
      +                .unwrap();
      +            tree.pool
      +                .with_write(&[&leaf_pin], credit, |w| {
      +                    w.change(0, RM_BTREE, REBUILD, &bad_leaf.body());
      +                    Ok::<_, ()>(())
      +                })
      +                .unwrap()
      +                .unwrap();
      +            leaf_pin
      +                .read(|p| assert_eq!(Node::open(p).unwrap().problem(), None))
      +                .unwrap();
      +            drop(leaf_pin);
      +
      +            let probe = big(leaf_low[0] + 3, 0);
      +            tree.put(&permit, &probe, &[1; 8]).await
      +        })
      +    });
      +    let outcome = finished.expect("put hung in a non-yielding endless loop (2s timeout)");
      +    let result = outcome.expect("put hit SimError::StepLimit");
      +    assert!(matches!(result, Err(TreeError::Damaged(_))), "{result:?}");
      +}
      +
      +/// Adversarial (Q1/Q5): an empty leaf with `low == high` and `sibling == self`
      +/// is accepted by `node::apply(REBUILD)`, `Node::open` and `Node::problem`, and
      +/// makes `descend_from` loop forever without yielding.
      +#[test]
      +fn descent_on_equal_fence_self_sibling_spins_forever() {
      +    let finished = run_bounded(std::time::Duration::from_secs(2), || {
      +        let env = SimEnv::new(
      +            1,
      +            SimConfig {
      +                max_steps: 50_000,
      +                ..SimConfig::default()
      +            },
      +        );
      +        let e = env.clone();
      +        env.block_on(async move {
      +            let (tree, _wal) = start(&e, 2 * SPLIT_PINS).await;
      +            let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +            let root_pin = permit.page(tree.root).await.unwrap();
      +            let cycle = Contents {
      +                owner: OWNER,
      +                level: 0,
      +                sibling: Some(tree.root),
      +                low: b"b",
      +                high: b"b",
      +                entries: Vec::new(),
      +            };
      +            let credit = tree.pool.credit(log_len(64), 1).await.unwrap();
      +            tree.pool
      +                .with_write(&[&root_pin], credit, |w| {
      +                    w.change(0, RM_BTREE, REBUILD, &cycle.body());
      +                    Ok::<_, ()>(())
      +                })
      +                .unwrap()
      +                .unwrap();
      +            root_pin
      +                .read(|p| assert_eq!(Node::open(p).unwrap().problem(), None))
      +                .unwrap();
      +            drop(root_pin);
      +            tree.put(&permit, b"z", b"1").await
      +        })
      +    });
      +    let outcome = finished.expect("descent hung in a non-yielding endless loop (2s timeout)");
      +    let result = outcome.expect("descent hit SimError::StepLimit");
      +    assert!(matches!(result, Err(TreeError::Damaged(_))), "{result:?}");
      +}
      +
      +/// Adversarial (Q4/Q6/Q7): overwriting an existing key on a leaf whose
      +/// `GARBAGE` was damaged to `END - heap` passes `place`, logs `REMOVE` (pushing
      +/// `GARBAGE` past `END - heap`), and then panics in `Writer::record` on
      +/// `INSERT` instead of returning `TreeError::Damaged`.
      +#[test]
      +fn live_put_overwrite_on_inflated_garbage_panics() {
      +    run(|e| async move {
      +        let apply: columnite_buffer::change::Apply = |change, page| {
      +            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
      +            if done && change.body.windows(7).any(|w| w == b"corrupt") {
      +                let end_minus_heap = 16320 - page.as_page().free();
      +                page.put_u16(42, end_minus_heap);
      +            }
      +            done
      +        };
      +        let (tree, wal) = start_with(&e, 2 * SPLIT_PINS, apply).await;
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        tree.put(&permit, b"corrupt", b"old").await.unwrap();
      +        let res = tree.put(&permit, b"corrupt", b"new").await;
      +        assert_eq!(res, Err(TreeError::Damaged(tree.root)));
      +        drop(permit);
      +        close(tree, wal).await;
      +    });
      +}
    ──────
    5. Limits

    • Multi-worker / Phase 3 latching: Phase 1 runs on a single-threaded pool (docs/design/05-phase-1-decisions.md:1203-1208); note that get, scan, ceiling, and floor (crates/btree/src/tree.rs:511-612) rely on zero .await points existing between self.leaf and pin.read
    rather than re-checking node.level() == 0 && node.side(key) == Side::Here under a separate latch, which will need re-checking when multi-threaded workers arrive in Phase 3.
    • Linux io_uring backend & 10,000-seed sim run: Tests were executed natively on macOS against columnite-btree and columnite-sim tree:: (150 seeds); columnite-btree is #![forbid(unsafe_code)] and OS-independent over Pool<E>, so docker/test.sh Linux runs and the 10,
    000-seed --profile sim run were not required to reproduce the deterministic failures above.
    • Out-of-scope components: As specified in the brief, columnitectl check (step 11) and 32-bit usize targets (where start + len in Node::open still fits in 32 bits, <= 131,070) were not audited beyond crates/btree and its immediate buffer/wal/table boundary.
    • Rule 1 confirmation: Confirmed. Before and during writing these findings, I did not read docs/review/reports/, docs/review/audits/, commit messages, or git history diffs (git log, git show); only the brief, the documents it names, and workspace source/test files
    were read, and no production files were left modified or committed.
````

## Disposition

All seven findings were confirmed by reading the code and by the reviewer's tests; the fixes are on `phase1-close`, and P1-A21
states the rules under "Damage that passes the checksum". The rules went through an EGM review
(`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`), whose outcome P1-A21 records.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 INSERT on inflated GARBAGE | Fixed: `Node::fits` adds up the heap when an insert would compact it and calls a sum that does not match the header damage; the insert checks the gap again after compaction and subtracts with a check. | `2334926` |
| F2 CUT and REMOVE leave pages that do not open; a live overwrite panics | Fixed: CUT checks its fence (a key of the node above the low fence, at most 2,040 bytes) and its sibling (neither 0 nor the page); REMOVE uses `Node::removable`. `place` asks `fits` and `removable` before anything is logged, so the live overwrite returns `XX001`. A check that the page opens at the end of every record was not added: each record now checks what it changes, and debug builds prove that an accepted record keeps a whole node whole. | `2334926` |
| F3 a split restarts for ever on a contradicting parent | Fixed as suggested: `Damaged`, not `Restart`. The argument that a correct tree never gets there (the allocation turn) is written at the check. `leaf_with_room` also gives up after 1,024 rounds as a backstop. | `2334926` |
| F4 `low >= high` and a sibling that is the node itself | Fixed: a descent steps right only from a node whose fences rise, so no page comes twice; `problem` refuses fences that do not rise and a node that is its own sibling, so REBUILD does too. `low < high` is not checked in `Node::open`, which every visit pays for. | `2334926` |
| F5 REBUILD over any node, lengths, child 0 | Fixed: REBUILD of an existing page only as a root split makes it (no fences before or after, one level more, two different children, neither the page itself); key and entry lengths in INSERT, CUT and `problem`; `Node::child` refuses page 0. A split checks the node and its parent with `problem` first, so a separator longer than a key cannot reach the WAL credit. | `2334926` |
| F6 overlaps, unused bytes, flags | Fixed in `problem`: heap ranges must not overlap, unused bytes must be zero, flags must be 0; REBUILD clears the flags. | `2334926` |
| F7.1 test gaps | Fixed: the tree scenario checks the position that each get, scan batch and empty delete returns against the changes it may have seen; a get that returns 0 fails 298 of 300 seeds. The reviewer's test of the low fence on a right step is kept. | `f5ca1f2` |
| F7.2 messages | Fixed: `TooLong` names both limits; the `Damaged` hint of trees and tables points to `columnitectl check` before a backup. | `2334926` |

The reviewer's tests are kept (`e908572`). Changes: the two tests of endless loops lay out their
damaged node with a REBUILD that skips the checks, since the real one now refuses it; the test of the
overlapping fence asserts that `problem` finds it, since REMOVE alone cannot see the overlap (that is
what `columnitectl check` and REBUILD run the whole check for); names say what the code does now.
On `631d7b0`, the code before the fixes, the reviewer's seven failing tests still failed, as on
`192deb5`; on `e908572` all pass.
