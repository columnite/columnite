# Phase 1 review, step 8 (B+tree with splits), lens B, commit 192deb5

- **Reviewer:** Gemini 4 Carbon, high effort, run by the maintainer (`agy`)
- **Author model:** Claude Opus 5.5
- **Brief:** [step-08-btree.md](../phase-1/step-08-btree.md), lens B
- **Verdict:** reject. Most findings repeat those of lens A, fixed before on `phase1-close`. All
  were checked; what was done with each is under [Disposition](#disposition).

The report follows as pasted from the terminal, which wrapped its lines, with the `git diff` of the
reviewer's tests that it printed. Spaces at line ends were removed.

```text
  Independent S4 Review — Phase 1 Step 8: B+tree with Splits (Lens B)
    1. Verdict
    reject — Seven blocking defects were confirmed with deterministic failing tests on the unchanged code across all four Lens B blocking classes: panics on damaged pages (including pages accepted as clean by Node::problem and check::check), an endless loop in
    leaf_with_room / descend_from on damaged non-rising fences, node::apply accepting impossible records that leave pages Node::open refuses, and structural/durability violations missed by check.rs and scenario tree.
    ──────
    2. Findings
    F1 (Blocking — Q7, Q10): Overlapping heap slices and dirty unused heap bytes pass Node::problem and check::check, then panic Tree::put
    • Locations: crates/btree/src/node.rs:277-306, crates/btree/src/check.rs:98-100, crates/btree/src/tree.rs:240-246.
    • Scenario: docs/format/btree.md:37-38 requires unused heap bytes to be zero and fences/entries to partition the used heap. Node::problem only checks used + GARBAGE == END - self.heap and zeros in 52..64 and SLOTS + 2 * count .. heap. If two entries overlap (e.g.
    entry(0) "aa" at END - 16..END - 4 and entry(1) "zz" at END - 10..END - 2, heap = END - 20, GARBAGE = 0) or an entry overlaps a fence, Node::open returns Some, Node::problem() returns None, and check::check returns Ok. When Tree::put overwrites "aa", Tree::write
    runs REMOVE(0) (zeroing END - 16..END - 4 and turning entry(1)'s key into "" — or zeroing high fence) and then runs INSERT(0, "aa", ...), which fails node.search / node.side and panics at crates/buffer/src/pool.rs:1418.
    • Evidence: Failing tests problem_rejects_overlapping_heap_oversized_keys_and_nonzero_flags and check_clean_overlapping_heap_leaf_panics_on_put.
    • Suggested fix: In Node::problem, verify that low, high, and entry(0..count) ranges in heap..END are pairwise disjoint and that all remaining bytes in heap..END are zero; before Tree::write / REMOVE, reject pages whose removed entry overlaps fences or corrupts
    remaining state (or validate heap layout before mutating).
    F2 (Blocking — Q6, Q7): Inflated GARBAGE near END - heap makes node::insert underflow/panic and makes node::insert / node::remove return true on pages that no longer open
    • Locations: crates/btree/src/node.rs:485-496, crates/btree/src/node.rs:505-517.
    • Scenario:
        1. insert: node.room() adds GARBAGE (<= END - heap) to gap(). On a damaged page with 8 × 2,000-byte entries (heap = 320) and GARBAGE = 16,000, room() claims 16,240 bytes. insert of a 500-byte entry runs compact(page) (resetting GARBAGE = 0 and heap = 320),
        never re-checks node.gap() >= 2 + entry.len(), and executes node.heap - entry.len() (320 - 504), panicking with integer underflow (or in release panicking in PageMut::body; if 32 <= at < SLOTS + 2 * (count + 1), it overwrites the node header/slots and returns
        true, leaving a page Node::open refuses).
        2. remove: On a page with GARBAGE = END - heap, remove sets GARBAGE = (END - heap) + entry.len() > END - heap without checking bounds and returns Some(()), leaving an unopenable page (and panicking Tree::write on the subsequent INSERT).
    • Evidence: Failing test insert_and_remove_with_inflated_garbage_panic_and_corrupt.
    • Suggested fix: After compact(page)? in insert, re-check node.gap() >= 2 + entry.len(); in remove, require garbage <= END - node.heap; end every apply arm with Node::open(page.as_page()).is_some().

    F3 (Blocking — Q1, Q5, Q7): Node::open omits low < high, causing leaf_with_room / descend_from to spin forever on damaged non-rising fences
    • Locations: crates/btree/src/node.rs:106-123, crates/btree/src/tree.rs:307-338, crates/btree/src/tree.rs:364.
    • Scenario: descend_from claims "The fences rise, so a circle is impossible" (crates/btree/src/tree.rs:308), but Node::open never checks low < high when !high.is_empty() (nor sibling != page.page_id()). If a damaged leaf has high <= low and sibling pointing to an
    earlier sibling (or itself with low == high), Node::open succeeds, node.side(key) returns Side::Right for key >= low, *low == node.low() matches at every hop, and Tree::put (leaf_with_room) spins forever (and when all cycle pages fit in Pool, hangs the single-
    threaded worker synchronously inside Permit::try_pin without yielding).
    • Evidence: Failing test leaf_with_room_loops_forever_on_non_rising_fence_cycle (Err(StepLimit(40000))).
    • Suggested fix: In Node::open, when !high.is_empty(), require page.u64_at(SIBLING) != page.page_id().get() and page.compare(low.clone(), ...high...) == Ordering::Less (low < high). Then Step::Right strictly raises the fence across finitely many pages, making
    cycles impossible.
    F4 (Blocking — Q6): node::cut accepts an empty high fence with non-zero sibling and leaves an unopenable page
    • Locations: crates/btree/src/node.rs:520-533.
    • Scenario: cut checks count != 0, sibling != 0, and compare(first, high) == Equal, but checks neither !high.is_empty(), high > low, high < old_high, nor Node::open on the result. On an openable page whose entry(1) has damaged key_len = 0, apply(CUT, cut_body(1,
    PageId::new(9), b"")) — a record tree.rs cannot produce — writes SIBLING = 9 and HIGH = (0, 0) and returns true; Node::open on the resulting page returns None.
    • Evidence: Failing test cut_with_empty_fence_leaves_unopenable_page.
    • Suggested fix: In cut, require !high.is_empty(), high.len() <= MAX_KEY, node.side(high) == Side::Here with node.page.compare(node.low.clone(), high) == Ordering::Less, sibling != page.as_page().page_id().get(), and verify Node::open(page.as_page()).is_some()
    after relay.
    F5 (Blocking — Q7): Tree::split_below panics after w.init when an early slot is damaged in a full rightmost non-root node
    • Locations: crates/btree/src/tree.rs:418-429, crates/btree/src/tree.rs:491-494, crates/btree/src/node.rs:254-258.
    • Scenario: During an ascending load into a >= 2-level tree, the rightmost leaf (sibling == None, is_root == false) fills up while slot[0] is damaged to 0. On the next Tree::put, place returns Err(Refused::Restart) (room() < space precedes search). In split,
    split_point takes the ascending fast path (search(key) == Err(count) visits only upper-half indices and never reads entry(0)), and Half::new reads only count..node.count(). Unlike is_root (line 421), the else branch never validates entries(&node, 0..half.count)
    before split_below calls w.init(2, ...). Then w.change(0, ..., CUT) fails in relay on entry(0) and panics at crates/buffer/src/pool.rs:1418.
    • Evidence: Failing test split_below_panics_when_early_slot_is_damaged_in_ascending_load.
    • Suggested fix: Check entries(&node, 0..half.count).is_some() (or validate all kept entries) in Half::new / split before choosing grow vs split_below, returning Err(Blocked::Damaged(...)) before any w.init.

    F6 (Blocking — Q6, Q7, Q8, Q10): MAX_KEY (2,040), MAX_ENTRY (2,048), and flags == 0 are unenforced in node.rs, check.rs, Tree::place, and Tree::write, causing later splits to panic
    • Locations: crates/btree/src/node.rs:28-30, crates/btree/src/node.rs:94-124, crates/btree/src/node.rs:183-194, crates/btree/src/node.rs:277-306, crates/btree/src/tree.rs:216-246.
    • Scenario: MAX_KEY and MAX_ENTRY (docs/format/btree.md:33-34) are never referenced in node.rs, nor is page.flags() == 0 (docs/format/btree.md:17). node::apply (REBUILD, INSERT), Tree::place + Tree::write, Node::open, Node::problem, and check::check all accept a
    9,000-byte key and non-zero header flags. When a subsequent valid Tree::put splits that leaf with the 9,000-byte key as separator, grow needs 9,000 (low) + 9,004 (entry) = 18,004 > 16,256 bytes in the right child (and split_below exceeds its MAX_KEY-sized
    WalCredit), panicking inside Pool::with_new.
    • Evidence: Failing tests problem_rejects_overlapping_heap_oversized_keys_and_nonzero_flags and oversized_key_accepted_by_write_and_check_panics_split.
    • Suggested fix: Enforce page.flags() == 0 and low.len() <= MAX_KEY && high.len() <= MAX_KEY in Node::open (and page.set_flags(0) / check in rebuild), key.len() <= MAX_KEY && key.len() + value.len() <= MAX_ENTRY in Node::entry (which covers problem, check, insert,
    rebuild, and splits), and check MAX_KEY/MAX_ENTRY in Tree::place and Tree::write.
    F7 (Blocking — Q10): Scenario tree misses non-durable read answers, skips checking the final round, and test suite misses three deliberate bugs
    • Locations: testing/sim/src/tree.rs:188-214, testing/sim/src/tree.rs:219-234, testing/sim/src/tree.rs:427-440, crates/btree/src/node/tests.rs:234-236.
    • Scenario:
        1. World::changed updates self.now before wait_durable(end).await (line 227), while World::operate discards the LSN from tree.get (let (value, _) = ..., line 193) and batch.lsn from tree.scan (line 203), and does not advance self.acked on !found delete (lines
        188–189). When get returns an uncommitted value and a crash loses the WAL tail, World::compare accepts the loss; mutating Tree::get to return Lsn::new(1) passes all 17 unit tests and all 150 tree seeds.
        2. run_counted calls compare only at the start of each round 0..=p.rounds, never after the final fault-free round p.rounds.
        3. Existing tests miss both deliberate mutations from the brief: removing self.sibling().is_none() && at crates/btree/src/node.rs:254 passes because split_points (line 235) uses only 2 entries (last == 1 == midpoint), and removing low != node.low() at
        crates/btree/src/tree.rs:316 passes because no test traverses a broken sibling link.
    • Evidence: Failing test scenario_world_accepts_get_whose_record_vanishes_on_crash and three passing-on-existing-suite mutation runs.
    • Suggested fix: Track each key's latest Change.end in World::now; in get, scan, ceiling, floor, and !found delete, assert the returned lsn covers the observed state's Change.end, wait_durable(lsn).await?, and advance self.acked to at least that Change.end; run a
    final recovery + compare after round p.rounds.

    F8 (Non-blocking — Q6): node::rebuild over an existing page accepts non-root pages and non-grow transitions

    • Location: crates/btree/src/node.rs:451-456.
    • Scenario: tree.rs applies REBUILD to an existing page only in Tree::grow (crates/btree/src/tree.rs:463), where the old page is a root (no fences, no sibling) and the new node has level == old.level() + 1, count == 2, no fences, and sibling == 0. rebuild checks
    only Node::open(found).is_some() && found.owner() == owner.raw(), accepting REBUILD over non-root leaves or resetting an inner root to level == 0.
    • Evidence: Failing test rebuild_over_non_root_leaf_is_refused.
    • Suggested fix: When found.page_type().is_some(), require found_node.low().is_empty() && found_node.sibling().is_none(), level == found_node.level() + 1, count == 2, low.is_empty(), high.is_empty(), and sibling == 0.
    F9 (Non-blocking — Q11): TreeError::TooLong and TreeError::Damaged give false or incomplete text/hints
    • Locations: crates/btree/src/tree.rs:47-49, crates/btree/src/tree.rs:73-76.
    • Scenario: A 2,041-byte key with an empty value is a 2,041-byte entry (<= 2048), rejected because key.len() > MAX_KEY (2040), yet TooLong prints "an index entry is longer than 2048 bytes" and assumes an index tree rather than a table row-ID tree. Damaged(id)
    omits which check failed (violating P1-D1) and hints "restore from a backup" even though Pool already verified CRC32C, so software/caller bugs (e.g. wrong Owner) are misattributed to disk damage without advising columnitectl check or preserving WAL/manifest files.
    • Evidence: Failing test too_long_key_with_empty_value_falsely_claims_entry_exceeds_2048.
    • Suggested fix: State both limits ("B+tree key exceeds 2040 bytes or entry exceeds 2048 bytes", or carry (key_len, value_len)), include a &'static str reason in TreeError::Damaged, and align its hint with PoolError ("run columnitectl check before restoring from a
    backup; do not delete WAL or manifest files").

    F10 (Non-blocking — Lens B Interface & Performance): Tree::write and Tree::erase do not verify Place, silently deleting wrong entries instead of panicking; leaf_with_room cannot reserve space for two writes

    • Locations: crates/btree/src/tree.rs:98-109, crates/btree/src/tree.rs:240-255, crates/btree/src/tree.rs:353-361.
    • Scenario: write and erase document # Panics: If the place is wrong, yet neither checks self.owner, page_id, page_lsn, or that entry(place.index).key == key before erasing. Passing another tree's Tree handle, a stale Place after an earlier edit to the same leaf,
    or key "d" with the Place of "c" succeeds without panicking and durably deletes the wrong key. Additionally, leaf_with_room rejects key.len() + value > MAX_ENTRY, so callers cannot pre-split a leaf for two writes (P1-A21), and updates (place.found) do not credit
    the old entry's space, splitting unnecessarily.
    • Evidence: Failing test misused_write_and_erase_silently_delete_wrong_entry_instead_of_panicking.
    • Suggested fix: Store (page_id: PageId, page_lsn: Lsn, owner: Owner) (and key length/check) in Place, assert them in write and erase (and assert entry(place.index).key == key when place.found), and add a space-reservation parameter or helper if multi-insert
    leaves are needed.
    ──────
    3. Answers
    • Q1: yes — on undamaged pages concurrent splits never reach a wrong node, loop, or report false Damaged because CUT preserves level and low fence (crates/btree/src/node.rs:549) and Step::Here checks target and fences (crates/btree/src/tree.rs:323), but on damaged
    pages with high <= low, descend_from loops forever because Node::open omits low < high (crates/btree/src/node.rs:106-123, crates/btree/src/tree.rs:308-338).
    • Q2: yes — Pool::with_new commits grow (crates/btree/src/tree.rs:440-464) and split_below (crates/btree/src/tree.rs:467-496) with mapping changes in one atomic WalGroup (crates/buffer/src/pool.rs:596-677), leaving a valid tree after every group; in a multi-level
    cascade (crates/btree/src/tree.rs:373-375), a crash can leave one extra split per split level (up to tree height), not one overall.
    • Q3: yes — Permit::allocate acquires the exclusive allocation Turn (crates/buffer/src/pool/mapping.rs:200-207) before the parent descend (crates/btree/src/tree.rs:401-403), freezing splits until with_new re-checks left's level, fences, and room
    (crates/btree/src/tree.rs:414), so split_below cannot see the wrong parent or falsely return Damaged (crates/btree/src/tree.rs:483-484).
    • Q4: no — closures in put, delete, split (crates/btree/src/tree.rs:411-430,636-640,661-668) and multi-tree Table::commit (crates/storage/src/table.rs:875-911) check all places and return Err only before the first write/erase (enforced at crates/buffer/src/pool.
    rs:649), and on undamaged leaves erase increases room() by the old entry's size before insert (crates/btree/src/node.rs:504-517), though damaged leaves panic inside w.change (see Q7).
    • Q5: no — although leaf_with_room now propagates Refused::Damaged instead of spinning when search fails on a leaf with room (crates/btree/src/tree.rs:368), it spins forever inside self.leaf / descend_from when damaged fences have high <= low
    (crates/btree/src/tree.rs:310-338,364).
    • Q6: no — Body::end enforces 0..=7 zero padding bytes in every record (crates/btree/src/node.rs:416-419), but CUT accepts empty high fences with non-zero sibling leaving unopenable pages (crates/btree/src/node.rs:520-533), INSERT/REMOVE with inflated GARBAGE
    leave unopenable pages (crates/btree/src/node.rs:485-517), REBUILD/INSERT ignore MAX_KEY and MAX_ENTRY (crates/btree/src/node.rs:436-497), and REBUILD accepts existing non-root pages (crates/btree/src/node.rs:453).
    • Q7: no — bounds checks prevent reads past the page and lay/insert match the btree.md byte example (crates/btree/src/node.rs:103-114,188-193,558-587), but overlapping heap ranges, inflated GARBAGE <= END - heap, and keys > MAX_KEY pass Node::open (and
    Node::problem) and trigger panics in node::insert (crates/btree/src/node.rs:489) and Writer::record (crates/buffer/src/pool.rs:1418).
    • Q8: yes — for valid entries (key <= 2040, entry <= 2048), inner entries (<= 2054 bytes) always fit, split_point leaves >= 3014 bytes of room in the target half and frees >= 6 bytes on a full last node (crates/btree/src/node.rs:252-270), and REBUILD_HEAD + BODY.
    len() (16312 >= max valid 16280) bounds split credit within MAX_RECORD (crates/btree/src/tree.rs:398-406, crates/buffer/src/change.rs:58-66).
    • Q9: yes — get, scan, ceiling (via max across scanned leaves), floor, and no-op delete return the covering leaves' page_lsn (crates/btree/src/tree.rs:518,544,570,611,667), and atomic split groups update both halves' page_lsn (crates/buffer/src/pool.rs:664-670);
    floor requires no removals and documents this on Tree::floor (crates/btree/src/tree.rs:587-588).
    • Q10: yes — check.rs catches duplicate reachability, sibling cycles, skipped siblings, last-node siblings, and CUT-without-INSERT via strict fence partitioning and level/sibling tracking (crates/btree/src/check.rs:102-117), but misses overlapping heap slices,
    keys > 2040, entries > 2048, dirty unused heap bytes, and flags != 0 (crates/btree/src/node.rs:277-306), while sim/src/tree.rs ignores get/scan LSNs, mutates self.now before durability, and skips checking after the final round (testing/sim/src/tree.rs:193,203,227,
    427-440).
    • Q11: no — TreeError::Damaged omits the failed check and blindly hints "restore from a backup" even for post-CRC logic/caller bugs (crates/btree/src/tree.rs:47,74), and TreeError::TooLong falsely states "an index entry is longer than 2048 bytes" for a 2041..
    =2048-byte key with an empty value (crates/btree/src/tree.rs:48,75,359).
    ──────
    4. Tests

    Commands run (macOS host and Linux COLUMNITE_TARGET_VOLUME=columnite-target-review-08 sh docker/test.sh ...):
    1. node::tests::cut_with_empty_fence_leaves_unopenable_page (crates/btree/src/node/tests.rs) — Applies CUT (sibling = 9, high = b"") to an openable leaf whose entry(1) has key_len = 0. Fails on unchanged code (exit 101):
      thread 'node::tests::cut_with_empty_fence_leaves_unopenable_page' panicked at crates/btree/src/node/tests.rs:318:9:
      CUT returned true but left a page that Node::open refuses
    2. node::tests::insert_and_remove_with_inflated_garbage_panic_and_corrupt (crates/btree/src/node/tests.rs) — Applies REMOVE and compacting INSERT to openable leaves with GARBAGE = END - heap. Fails on unchanged code (exit 101):
      thread 'node::tests::insert_and_remove_with_inflated_garbage_panic_and_corrupt' panicked at crates/btree/src/node.rs:489:36:
      attempt to subtract with overflow
      REMOVE returned true but left an unopenable page
    3. node::tests::problem_rejects_overlapping_heap_oversized_keys_and_nonzero_flags (crates/btree/src/node/tests.rs) — Tests Node::problem() on an entry overlapping high fence, a 9,000-byte key, and flags = 1. Fails on unchanged code (exit 101):
      thread 'node::tests::problem_rejects_overlapping_heap_oversized_keys_and_nonzero_flags' panicked at crates/btree/src/node/tests.rs:404:5:
      problem() accepted entry overlapping fence
    4. node::tests::rebuild_over_non_root_leaf_is_refused (crates/btree/src/node/tests.rs) — Applies REBUILD over an existing leaf with fences and sibling 77. Fails on unchanged code (exit 101):
      thread 'node::tests::rebuild_over_non_root_leaf_is_refused' panicked at crates/btree/src/node/tests.rs:417:5:
      REBUILD accepted over an existing non-root leaf
    5. node::tests::record_truncations_and_padding_boundaries (crates/btree/src/node/tests.rs) — Tests every prefix truncation, 0..=7 zero padding bytes, non-zero padding, and 8 zero bytes on all 4 record kinds.
        • Unchanged code: test node::tests::record_truncations_and_padding_boundaries ... ok (exit 0).
        • Mutation (if len <= 8 at crates/btree/src/node.rs:418, reverted):
          assertion failed: !apply(change(REBUILD, &eight), &mut p)
          test result: FAILED. 0 passed; 1 failed; ... (exit 101)
    6. node::tests::split_point_uses_middle_when_node_has_sibling (crates/btree/src/node/tests.rs) — Tests split_point on a non-last node (sibling = 77) with 6 entries (last = 5 != midpoint = 1).
        • Unchanged code: test node::tests::split_point_uses_middle_when_node_has_sibling ... ok (exit 0).
        • Mutation (drop self.sibling().is_none() && at crates/btree/src/node.rs:254, reverted; existing suite exited 0!):
          assertion `left == right` failed: left: Some(5), right: Some(1)
          test result: FAILED. 0 passed; 1 failed; ... (exit 101)

    7. tree::tests::check_clean_overlapping_heap_leaf_panics_on_put (crates/btree/src/tree/tests.rs) — Runs check::check (returns Ok) on two overlapping entries, then calls tree.put(b"aa", b"x"). Fails on unchanged code (exit 101):
      check result on overlapping-entries leaf: Ok(Summary { levels: 1, nodes: 1, entries: 2 })
      thread 'tree::tests::check_clean_overlapping_heap_leaf_panics_on_put' panicked at crates/buffer/src/pool.rs:1418:9:
      change 2/2 does not fit to PageId(1)
    8. tree::tests::leaf_with_room_loops_forever_on_non_rising_fence_cycle (crates/btree/src/tree/tests.rs) — Sets the last leaf's high fence and sibling back to leaf 1 (high < low) and calls tree.put under max_steps: 40_000. Fails on unchanged code (exit 101):
      put spun until SimError::StepLimit instead of reporting XX001 Damaged: Err(StepLimit(40000))
    9. tree::tests::split_below_panics_when_early_slot_is_damaged_in_ascending_load (crates/btree/src/tree/tests.rs) — Damages slot[0] of a full rightmost non-root leaf and inserts the next ascending key. Fails on unchanged code (exit 101):
      thread 'tree::tests::split_below_panics_when_early_slot_is_damaged_in_ascending_load' panicked at crates/buffer/src/pool.rs:1418:9:
      change 2/4 does not fit to PageId(3)
    10. tree::tests::too_long_key_with_empty_value_falsely_claims_entry_exceeds_2048 (crates/btree/src/tree/tests.rs) — Calls put with a 2,041-byte key and b"" value. Fails on unchanged code (exit 101):
      2041-byte entry falsely reported as: an index entry is longer than 2048 bytes
    11. tree::tests::descent_catches_skipped_sibling_and_concurrent_splits_restart_cleanly (crates/btree/src/tree/tests.rs) — Concurrent ascending/descending/random 2,040-byte-key (2,048-byte-entry) inserts to 4 levels, plus right-step detection of a skipped sibling
    (leaf0 -> leaf2).
        • Unchanged code: test tree::tests::descent_catches_skipped_sibling_and_concurrent_splits_restart_cleanly ... ok (exit 0).
        • Mutation (drop || low.as_ref().is_some_and(|low| *low != node.low()) at crates/btree/src/tree.rs:316, reverted; existing suite exited 0!):
          assertion `left == right` failed: left: None, right: Some(Damaged(PageId(4)))
      test result: FAILED. 0 passed; 1 failed; ... (exit 101)
    12. tree::tests::oversized_key_accepted_by_write_and_check_panics_split (crates/btree/src/tree/tests.rs) — Writes a 9,000-byte key via leaf+place+write, runs check (Ok), then splits. Fails on unchanged code (exit 101):
      check result on 9000-byte key tree: Ok(Summary { levels: 1, nodes: 1, entries: 2 })
      thread 'tree::tests::oversized_key_accepted_by_write_and_check_panics_split' panicked at crates/buffer/src/pool.rs:1418:9:
      change 2/1 does not fit to PageId(3)
    13. tree::tests::misused_write_and_erase_silently_delete_wrong_entry_instead_of_panicking (crates/btree/src/tree/tests.rs) — Calls wrong_tree.write(w, 0, place_of_c, b"d", b"new"). Fails on unchanged code (exit 101):
      wrong_tree.write with place of 'c' and key 'd' did not panic and silently deleted 'c'
    14. tree::tests::scenario_world_accepts_get_whose_record_vanishes_on_crash (testing/sim/src/tree.rs) — Performs an unconfirmed put, runs World's get check, crashes before WAL flush, and runs World::compare. Fails on unchanged code (exit 101):
      World::compare accepted loss of a value that an earlier get already observed and returned
    15. tree::tests::get_lsn_protects_confirmed_read_across_crash (testing/sim/src/tree.rs) — Confirms v2 solely via wait_durable(get_lsn) and crashes immediately.
        • Unchanged code: test tree::tests::get_lsn_protects_confirmed_read_across_crash ... ok (exit 0).
        • Mutation (Some((value, Lsn::new(1))) at crates/btree/src/tree.rs:518, reverted; existing suite exited 0!):
          assertion `left == right` failed: left: Some([118, 49]), right: Some([118, 50])
          test result: FAILED. 0 passed; 1 failed; ... (exit 101)
    Full Test git diff
      diff --git a/crates/btree/src/node/tests.rs b/crates/btree/src/node/tests.rs
      index 13d5eee..47c2b56 100644
      --- a/crates/btree/src/node/tests.rs
      +++ b/crates/btree/src/node/tests.rs
      @@ -300,3 +300,191 @@ fn bytes_of_the_format() {
               b"\x05\0\0\x80\x01\0\x01\0\x4d\0\0\0\0\0\0\0\x01\0\x01\0\0\0\0\0ac\x01\0\x08\0a12345678"
           );
       }
      +
      +#[test]
      +fn cut_with_empty_fence_leaves_unopenable_page() {
      +    let mut twin = Twin::new(&contents(0, &[], &[]));
      +    assert!(twin.put(b"a", b"1") && twin.put(b"b", b"2"));
      +    let mut bytes = twin.0;
      +    // Corrupt entry 1's key length to 0 while keeping header invariants intact.
      +    let slot1 = usize::from(u16::from_le_bytes([bytes[66], bytes[67]]));
      +    bytes[slot1..slot1 + 2].copy_from_slice(&0u16.to_le_bytes());
      +    assert!(Node::open(Page::from_bytes(&bytes).unwrap()).is_some());
      +
      +    let accepted = with(&mut bytes, |page| {
      +        apply(change(CUT, &cut_body(1, PageId::new(9), b"")), page)
      +    });
      +    if accepted {
      +        assert!(
      +            Node::open(Page::from_bytes(&bytes).unwrap()).is_some(),
      +            "CUT returned true but left a page that Node::open refuses"
      +        );
      +    }
      +}
      +
      +#[test]
      +fn insert_and_remove_with_inflated_garbage_panic_and_corrupt() {
      +    // 1. REMOVE with GARBAGE near END - heap leaves a page that does not open.
      +    let mut twin = Twin::new(&contents(0, &[], &[]));
      +    assert!(twin.put(b"abc", b"xyz"));
      +    let mut rem_bytes = twin.0.clone();
      +    let heap = usize::from(Page::from_bytes(&rem_bytes).unwrap().free());
      +    let max_garbage = u16::try_from(END - heap).unwrap();
      +    rem_bytes[GARBAGE..GARBAGE + 2].copy_from_slice(&max_garbage.to_le_bytes());
      +    assert!(Node::open(Page::from_bytes(&rem_bytes).unwrap()).is_some());
      +    let rem_ok = with(&mut rem_bytes, |page| {
      +        apply(change(REMOVE, &remove_body(0)), page)
      +    });
      +    let reopens = Node::open(Page::from_bytes(&rem_bytes).unwrap()).is_some();
      +
      +    // 2. INSERT that triggers compact() with inflated GARBAGE underflows/panics or corrupts slots.
      +    let mut full = Twin::new(&contents(0, &[], &[]));
      +    for n in 0..8u8 {
      +        assert!(full.put(&[n * 2], &[n; 2000]));
      +    }
      +    let mut ins_bytes = full.0;
      +    let ins_heap = usize::from(Page::from_bytes(&ins_bytes).unwrap().free());
      +    let inflated = u16::try_from(END - ins_heap).unwrap();
      +    ins_bytes[GARBAGE..GARBAGE + 2].copy_from_slice(&inflated.to_le_bytes());
      +    assert!(Node::open(Page::from_bytes(&ins_bytes).unwrap()).is_some());
      +
      +    let panicked = std::panic::catch_unwind(|| {
      +        let mut copy = ins_bytes.clone();
      +        with(&mut copy, |page| {
      +            apply(change(INSERT, &insert_body(1, &[1], &[7; 500])), page)
      +        })
      +    });
      +    assert!(
      +        !rem_ok || reopens,
      +        "REMOVE returned true but left an unopenable page"
      +    );
      +    assert!(
      +        panicked.is_ok(),
      +        "INSERT panicked on damaged page with inflated GARBAGE"
      +    );
      +}
      +
      +#[test]
      +fn problem_rejects_overlapping_heap_oversized_keys_and_nonzero_flags() {
      +    // 1. Entry overlapping the high fence, with sizes summing to END - heap.
      +    let mut bytes = vec![0u8; PAGE_SIZE];
      +    {
      +        let mut page = PageMut::empty(&mut bytes, PageId::new(9)).unwrap();
      +        page.set_kind(PageType::BtreeLeaf, OWNER);
      +        page.set_count(1);
      +        page.set_free(short(END - 7));
      +        page.put_u64(SIBLING, 77);
      +        // High fence "z" at END - 1..END (1 byte).
      +        page.put_u16(HIGH, short(END - 1));
      +        page.put_u16(HIGH + 2, 1);
      +        // Entry "b" -> "z" at END - 6..END (6 bytes), sharing END - 1 with high fence.
      +        page.put_u16(SLOTS, short(END - 6));
      +        page.put(END - 6, b"\x01\0\x01\0bz");
      +    }
      +    let overlap_clean = Node::open(Page::from_bytes(&bytes).unwrap())
      +        .and_then(|n| n.problem().map(|_| ()).or(Some(())))
      +        .is_some()
      +        && Node::open(Page::from_bytes(&bytes).unwrap())
      +            .unwrap()
      +            .problem()
      +            .is_none();
      +
      +    // 2. Oversized 9,000-byte key (> MAX_KEY = 2,040 and > MAX_ENTRY = 2,048).
      +    let mut big = Twin::new(&contents(0, &[], &[]));
      +    let huge_accepted = big.apply(INSERT, &insert_body(0, &vec![b'k'; 9000], b""));
      +    let huge_clean = Node::open(Page::from_bytes(&big.0).unwrap())
      +        .is_some_and(|n| n.problem().is_none());
      +
      +    // 3. Non-zero common header flags (docs/format/btree.md: "flags are 0").
      +    let mut flagged = Twin::new(&contents(0, &[], &[])).0;
      +    flagged[5] = 1;
      +    let flags_clean = Node::open(Page::from_bytes(&flagged).unwrap())
      +        .is_some_and(|n| n.problem().is_none());
      +
      +    assert!(!overlap_clean, "problem() accepted entry overlapping fence");
      +    assert!(
      +        !huge_accepted && !huge_clean,
      +        "apply/problem() accepted 9000-byte key"
      +    );
      +    assert!(!flags_clean, "problem() accepted non-zero header flags");
      +}
      +
      +#[test]
      +fn rebuild_over_non_root_leaf_is_refused() {
      +    let mut non_root = Twin::new(&contents(0, b"a", b"m"));
      +    assert!(non_root.put(b"b", b"1"));
      +    let replacement = contents(0, b"a", b"m");
      +    assert!(
      +        !non_root.apply(REBUILD, &replacement.body()),
      +        "REBUILD accepted over an existing non-root leaf"
      +    );
      +}
      +
      +#[test]
      +fn record_truncations_and_padding_boundaries() {
      +    let mut base = Twin::new(&contents(0, b"a", b"z"));
      +    assert!(base.put(b"d", b"111") && base.put(b"m", b"222"));
      +
      +    let mut fresh = vec![0u8; PAGE_SIZE];
      +    let rebuild_body = contents(0, b"a", b"z").body();
      +    for cut_at in 0..rebuild_body.len() {
      +        let mut p = PageMut::empty(&mut fresh, PageId::new(9)).unwrap();
      +        assert!(!apply(change(REBUILD, &rebuild_body[..cut_at]), &mut p));
      +    }
      +    for pad in 0..=7 {
      +        let mut padded = rebuild_body.clone();
      +        padded.resize(rebuild_body.len() + pad, 0);
      +        let mut p = PageMut::empty(&mut fresh, PageId::new(9)).unwrap();
      +        assert!(apply(change(REBUILD, &padded), &mut p));
      +        if pad > 0 {
      +            padded[rebuild_body.len() + pad - 1] = 1;
      +            let mut p = PageMut::empty(&mut fresh, PageId::new(9)).unwrap();
      +            assert!(!apply(change(REBUILD, &padded), &mut p));
      +        }
      +    }
      +    let mut eight = rebuild_body.clone();
      +    eight.resize(rebuild_body.len() + 8, 0);
      +    let mut p = PageMut::empty(&mut fresh, PageId::new(9)).unwrap();
      +    assert!(!apply(change(REBUILD, &eight), &mut p));
      +
      +    for (kind, valid_body) in [
      +        (INSERT, insert_body(1, b"g", b"333")),
      +        (REMOVE, remove_body(0).to_vec()),
      +        (CUT, cut_body(1, PageId::new(88), b"m")),
      +    ] {
      +        for cut_at in 0..valid_body.len() {
      +            let mut copy = base.0.clone();
      +            assert!(!with(&mut copy, |p| apply(
      +                change(kind, &valid_body[..cut_at]),
      +                p
      +            )));
      +        }
      +        for pad in 0..=7 {
      +            let mut padded = valid_body.clone();
      +            padded.resize(valid_body.len() + pad, 0);
      +            let mut copy = base.0.clone();
      +            assert!(with(&mut copy, |p| apply(change(kind, &padded), p)));
      +            if pad > 0 {
      +                padded[valid_body.len() + pad - 1] = 1;
      +                let mut copy = base.0.clone();
      +                assert!(!with(&mut copy, |p| apply(change(kind, &padded), p)));
      +            }
      +        }
      +        let mut eight = valid_body.clone();
      +        eight.resize(valid_body.len() + 8, 0);
      +        let mut copy = base.0.clone();
      +        assert!(!with(&mut copy, |p| apply(change(kind, &eight), p)));
      +    }
      +}
      +
      +#[test]
      +fn split_point_uses_middle_when_node_has_sibling() {
      +    // Non-last node (sibling = 77) with 6 entries so `last` (5) != midpoint (1).
      +    let mut twin = Twin::new(&contents(0, &[], &[99]));
      +    assert!(twin.put(&[0], &[0; 1000]));
      +    assert!(twin.put(&[1], &[0; 1000]));
      +    for k in 2..6u8 {
      +        assert!(twin.put(&[k], &[0; 10]));
      +    }
      +    assert_eq!(twin.node().split_point(&[50]), Some(1));
      +}
      diff --git a/crates/btree/src/tree/tests.rs b/crates/btree/src/tree/tests.rs
      index 45c95b9..127f74f 100644
      --- a/crates/btree/src/tree/tests.rs
      +++ b/crates/btree/src/tree/tests.rs
      @@ -461,3 +461,339 @@ fn errors_speak_for_their_source() {
               assert!(error.hint().is_some());
           }
       }
      +
      +#[test]
      +fn check_clean_overlapping_heap_leaf_panics_on_put() {
      +    run(|e| async move {
      +        let apply: columnite_buffer::change::Apply = |change, page| {
      +            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
      +            if change.body.windows(7).any(|w| w == b"overlap") {
      +                let end = BODY.end;
      +                page.fill(BODY, 0);
      +                page.set_count(2);
      +                page.set_free(u16::try_from(end - 20).unwrap());
      +                // Entry 0 at end - 16 (12 bytes): key "aa", value [2, 0, 2, 0, 'z', 'z'].
      +                page.put_u16(64, u16::try_from(end - 16).unwrap());
      +                page.put(end - 16, b"\x02\0\x06\0aa\x02\0\x02\0zz");
      +                // Entry 1 at end - 10 (8 bytes, overlapping entry 0's value!): key "zz", value "vv".
      +                page.put_u16(66, u16::try_from(end - 10).unwrap());
      +                page.put(end - 6, b"zzvv");
      +            }
      +            done
      +        };
      +        let (tree, wal) = start_with(&e, 2 * SPLIT_PINS, apply).await;
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        tree.put(&permit, b"overlap", b"1").await.unwrap();
      +        drop(permit);
      +
      +        let read = async |id| page(&tree, id).await;
      +        let check_res = check(tree.root, OWNER, read, |_, _| {}).await;
      +        eprintln!("check result on overlapping-entries leaf: {check_res:?}");
      +
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        // Overwriting "aa" runs REMOVE(0) (which zeroes entry 1's header) followed by INSERT(0), panicking!
      +        let res = tree.put(&permit, b"aa", b"x").await;
      +        assert!(
      +            check_res.is_err() && matches!(res, Err(TreeError::Damaged(_))),
      +            "expected check and put to report damage, got check={check_res:?}, put={res:?}"
      +        );
      +        drop(permit);
      +        close(tree, wal).await;
      +    });
      +}
      +
      +#[test]
      +fn leaf_with_room_loops_forever_on_non_rising_fence_cycle() {
      +    use std::sync::atomic::{AtomicU8, AtomicU64, Ordering as AtomicOrdering};
      +    static LAST_LEAF: AtomicU64 = AtomicU64::new(0);
      +    static LOOP_TO: AtomicU64 = AtomicU64::new(0);
      +    static LOOP_BYTE: AtomicU8 = AtomicU8::new(0);
      +
      +    LAST_LEAF.store(0, AtomicOrdering::Relaxed);
      +    let cfg = SimConfig {
      +        max_steps: 40_000,
      +        ..SimConfig::default()
      +    };
      +    let env = SimEnv::new(1, cfg);
      +    let e = env.clone();
      +    let outcome = env.block_on(async move {
      +        let apply: columnite_buffer::change::Apply = |change, page| {
      +            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
      +            let target = LAST_LEAF.load(AtomicOrdering::Relaxed);
      +            if target != 0 && page.as_page().page_id().get() == target {
      +                let end = BODY.end;
      +                let node = Node::open(page.as_page()).unwrap();
      +                let low = node.low();
      +                let high = [LOOP_BYTE.load(AtomicOrdering::Relaxed)];
      +                page.fill(BODY, 0);
      +                page.put_u64(32, LOOP_TO.load(AtomicOrdering::Relaxed));
      +                let low_at = end - low.len();
      +                let high_at = low_at - high.len();
      +                page.put(low_at, &low);
      +                page.put(high_at, &high);
      +                page.put_u16(44, u16::try_from(low_at).unwrap());
      +                page.put_u16(46, u16::try_from(low.len()).unwrap());
      +                page.put_u16(48, u16::try_from(high_at).unwrap());
      +                page.put_u16(50, 1);
      +                page.set_count(0);
      +                page.set_free(u16::try_from(high_at).unwrap());
      +            }
      +            done
      +        };
      +        // Pool holds SPLIT_PINS (9) frames; cycling across >9 leaves evicts and yields each round.
      +        let (tree, _wal) = start_with(&e, SPLIT_PINS, apply).await;
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        for n in 1..=100u8 {
      +            tree.put(&permit, &[n], &[n; 2000]).await.unwrap();
      +        }
      +        drop(permit);
      +
      +        let mut leaves = Vec::new();
      +        let read = async |id| page(&tree, id).await;
      +        check(tree.root, OWNER, read, |id, node| {
      +            if node.level() == 0 {
      +                leaves.push((id, node.low()));
      +            }
      +        })
      +        .await
      +        .unwrap();
      +        assert!(leaves.len() > SPLIT_PINS + 2);
      +        let (second_id, second_low) = leaves[1].clone();
      +        let last_id = leaves.last().unwrap().0;
      +        LOOP_TO.store(second_id.get(), AtomicOrdering::Relaxed);
      +        LOOP_BYTE.store(second_low[0], AtomicOrdering::Relaxed);
      +        LAST_LEAF.store(last_id.get(), AtomicOrdering::Relaxed);
      +
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        // Trigger the damage on `last_id` so its high fence < low fence and sibling = `second_id`.
      +        tree.put(&permit, &[101], b"trigger").await.unwrap();
      +        LAST_LEAF.store(0, AtomicOrdering::Relaxed);
      +
      +        // Now `put` for key `[250]` enters `leaf_with_room` -> `descend_from` and spins forever.
      +        tree.put(&permit, &[250], b"1").await
      +    });
      +    assert!(
      +        matches!(outcome, Ok(Err(TreeError::Damaged(_)))),
      +        "put spun until SimError::StepLimit instead of reporting XX001 Damaged: {outcome:?}"
      +    );
      +}
      +
      +#[test]
      +fn split_below_panics_when_early_slot_is_damaged_in_ascending_load() {
      +    run(|e| async move {
      +        let apply: columnite_buffer::change::Apply = |change, page| {
      +            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
      +            if change.body.windows(8).any(|w| w == b"poison78") {
      +                // Corrupt slot 0 of the full rightmost non-root leaf.
      +                page.put_u16(64, 0);
      +            }
      +            done
      +        };
      +        let (tree, wal) = start_with(&e, 2 * SPLIT_PINS, apply).await;
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        // 738 entries of 22 bytes split the root once (2 levels); find where the 2nd leaf fills up.
      +        let step_space = entry_space(8, 8);
      +        let mut n = 0u64;
      +        loop {
      +            tree.put(&permit, &n.to_be_bytes(), b"12345678")
      +                .await
      +                .unwrap();
      +            n += 1;
      +            if n > 800 {
      +                let leaf = tree.leaf(&permit, &n.to_be_bytes()).await.unwrap();
      +                let room = leaf
      +                    .read(|p| Node::open(p).unwrap().room())
      +                    .unwrap();
      +                if room >= step_space && room < 2 * step_space {
      +                    break;
      +                }
      +            }
      +        }
      +        // Fill the last remaining slot of the rightmost leaf and poison slot[0].
      +        tree.put(&permit, &n.to_be_bytes(), b"poison78")
      +            .await
      +            .unwrap();
      +        n += 1;
      +        // Next ascending key triggers `split_below`, which panics after `w.init` instead of returning Damaged.
      +        let res = tree.put(&permit, &n.to_be_bytes(), b"12345678").await;
      +        assert!(matches!(res, Err(TreeError::Damaged(_))), "{res:?}");
      +        drop(permit);
      +        close(tree, wal).await;
      +    });
      +}
      +
      +#[test]
      +fn too_long_key_with_empty_value_falsely_claims_entry_exceeds_2048() {
      +    run(|e| async move {
      +        let (tree, wal) = start(&e, SPLIT_PINS).await;
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        // Key is 2,041 bytes (> MAX_KEY = 2,040), value is empty -> total entry is 2,041 <= 2,048 bytes.
      +        let err = tree
      +            .put(&permit, &vec![b'k'; MAX_KEY + 1], b"")
      +            .await
      +            .unwrap_err();
      +        assert_eq!(err, TreeError::TooLong);
      +        let msg = err.to_string();
      +        assert!(
      +            !msg.contains("longer than 2048 bytes"),
      +            "2041-byte entry falsely reported as: {msg}"
      +        );
      +        drop(permit);
      +        close(tree, wal).await;
      +    });
      +}
      +
      +#[test]
      +fn descent_catches_skipped_sibling_and_concurrent_splits_restart_cleanly() {
      +    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
      +    static SKIP_FROM: AtomicU64 = AtomicU64::new(0);
      +    static SKIP_TO: AtomicU64 = AtomicU64::new(0);
      +
      +    SKIP_FROM.store(0, AtomicOrdering::Relaxed);
      +    run(|e| async move {
      +        let apply: columnite_buffer::change::Apply = |change, page| {
      +            let done = change.rm == RM_BTREE && crate::node::apply(change, page);
      +            let target = SKIP_FROM.load(AtomicOrdering::Relaxed);
      +            if target != 0 && page.as_page().page_id().get() == target {
      +                page.put_u64(32, SKIP_TO.load(AtomicOrdering::Relaxed));
      +            }
      +            done
      +        };
      +        let (tree, wal) = start_with(&e, 6 * SPLIT_PINS, apply).await;
      +
      +        // Part 1: Concurrent tasks inserting 2,040-byte keys (2,048-byte entries) in ascending,
      +        // descending, and interleaved order until the tree reaches 4 levels, contending on splits.
      +        let mut tasks = Vec::new();
      +        for task_id in 0..3u64 {
      +            let t_clone = tree.clone();
      +            tasks.push(e.spawn(async move {
      +                let permit = t_clone.pool.permit(SPLIT_PINS).await.unwrap();
      +                for i in 0..80u64 {
      +                    let ord = match task_id {
      +                        0 => i,
      +                        1 => 300 - i,
      +                        _ => (i * 73) % 240 + 301,
      +                    };
      +                    let mut key = vec![b'p'; MAX_KEY - 8];
      +                    key.extend_from_slice(&ord.to_be_bytes());
      +                    assert_eq!(key.len(), MAX_KEY);
      +                    let val = ord.to_le_bytes();
      +                    assert_eq!(key.len() + val.len(), MAX_ENTRY);
      +                    t_clone.put(&permit, &key, &val).await.unwrap();
      +                }
      +            }));
      +        }
      +        for task in tasks {
      +            task.await;
      +        }
      +        let summary = checked(&tree).await;
      +        assert!(summary.levels >= 4, "{summary:?}");
      +
      +        // Part 2: Corrupt leaf 0's sibling pointer to skip leaf 1 and point directly to leaf 2.
      +        let mut leaves = Vec::new();
      +        let read = async |id| page(&tree, id).await;
      +        check(tree.root, OWNER, read, |id, node| {
      +            if node.level() == 0 {
      +                leaves.push((id, node.low()));
      +            }
      +        })
      +        .await
      +        .unwrap();
      +        let (leaf0, leaf2, leaf2_low) = (leaves[0].0, leaves[2].0, leaves[2].1.clone());
      +        SKIP_FROM.store(leaf0.get(), AtomicOrdering::Relaxed);
      +        SKIP_TO.store(leaf2.get(), AtomicOrdering::Relaxed);
      +
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        // Write into leaf 0 to apply the skipped-sibling pointer, then step right from leaf 0 to leaf 2.
      +        tree.put(&permit, &[0], b"x").await.unwrap();
      +        SKIP_FROM.store(0, AtomicOrdering::Relaxed);
      +
      +        let first = tree.leaf(&permit, &[0]).await.unwrap();
      +        let res = tree.descend_from(&permit, first, &leaf2_low, 0).await;
      +        assert_eq!(res.err(), Some(TreeError::Damaged(leaf2)));
      +        drop(permit);
      +        close(tree, wal).await;
      +    });
      +}
      +
      +#[test]
      +fn oversized_key_accepted_by_write_and_check_panics_split() {
      +    run(|e| async move {
      +        let (tree, wal) = start(&e, 2 * SPLIT_PINS).await;
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        tree.put(&permit, b"a", b"1").await.unwrap();
      +
      +        // Bypass `leaf_with_room` via public `leaf` + `place` + `write` with a 9,000-byte key (> MAX_KEY).
      +        let huge = vec![b'k'; 9_000];
      +        let pin = tree.leaf(&permit, &huge).await.unwrap();
      +        let credit = tree
      +            .pool
      +            .credit(change_len(8 + huge.len()).unwrap(), 1)
      +            .await
      +            .unwrap();
      +        let done = tree
      +            .pool
      +            .with_write(&[&pin], credit, |w| {
      +                let place = tree.place(w.page(0), &huge, entry_space(huge.len(), 0))?;
      +                tree.write(w, 0, place, &huge, b"");
      +                Ok::<(), Refused>(())
      +            })
      +            .unwrap();
      +        assert!(done.is_ok(), "place/write accepted 9000-byte key");
      +        drop((pin, permit));
      +
      +        // `check` accepts the oversized key without reporting any fault!
      +        let read = async |id| page(&tree, id).await;
      +        let check_res = check(tree.root, OWNER, read, |_, _| {}).await;
      +        eprintln!("check result on 9000-byte key tree: {check_res:?}");
      +
      +        // Filling the leaf before `huge` makes `huge` the split separator, panicking `grow` (`9000 + 9004 > 16256`).
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        for n in 0..5u8 {
      +            let _ = tree.put(&permit, &[b'b', n], &[n; 1_600]).await;
      +        }
      +        assert!(
      +            check_res.is_err(),
      +            "check accepted a 9,000-byte key (> MAX_KEY)"
      +        );
      +        drop(permit);
      +        close(tree, wal).await;
      +    });
      +}
      +
      +#[test]
      +fn misused_write_and_erase_silently_delete_wrong_entry_instead_of_panicking() {
      +    run(|e| async move {
      +        let (tree, wal) = start(&e, 2 * SPLIT_PINS).await;
      +        let permit = tree.pool.permit(SPLIT_PINS).await.unwrap();
      +        for k in [b"a", b"c", b"e"] {
      +            tree.put(&permit, k, b"orig").await.unwrap();
      +        }
      +        // Another Tree handle with a different Owner (`Owner::SYSTEM`), which must reject `tree`'s pages.
      +        let wrong_tree = Tree::new(tree.pool.clone(), tree.root, Owner::SYSTEM);
      +
      +        // Find `place` for "c" (`found = true, index = 1`), then call `wrong_tree.write(w, 0, place, b"d", b"new")`!
      +        // Despite `# Panics: If the place is wrong` (wrong key "d" != "c" AND wrong tree owner), it succeeds
      +        // without panicking and silently deletes "c" while inserting "d"!
      +        let pin = tree.leaf(&permit, b"c").await.unwrap();
      +        let credit = tree.pool.credit(write_log(1, 3), 1).await.unwrap();
      +        let _ = tree
      +            .pool
      +            .with_write(&[&pin], credit, |w| {
      +                let place = tree.place(w.page(0), b"c", entry_space(1, 3)).unwrap();
      +                wrong_tree.write(w, 0, place, b"d", b"new");
      +                Ok::<(), ()>(())
      +            })
      +            .unwrap();
      +        drop(pin);
      +
      +        let c_val = tree.get(&permit, b"c").await.unwrap().0;
      +        assert_eq!(
      +            c_val.as_deref(),
      +            Some(&b"orig"[..]),
      +            "wrong_tree.write with place of 'c' and key 'd' did not panic and silently deleted 'c'"
      +        );
      +        drop(permit);
      +        close(tree, wal).await;
      +    });
      +}
      diff --git a/testing/sim/src/tree.rs b/testing/sim/src/tree.rs
      index a3de18d..95f7916 100644
      --- a/testing/sim/src/tree.rs
      +++ b/testing/sim/src/tree.rs
      @@ -461,4 +461,164 @@ mod tests {
               assert!(sum.lost > 30 && sum.checkpoints > 100, "{sum:?}");
               assert!(sum.levels >= 3 && sum.nodes > 4000, "{sum:?}");
           }
      +
      +    #[test]
      +    fn scenario_world_accepts_get_whose_record_vanishes_on_crash() {
      +        let cfg = SimConfig {
      +            max_io_latency_ns: 5_000_000,
      +            ..SimConfig::default()
      +        };
      +        let env = SimEnv::new(7, cfg);
      +        let geometry = Geometry::new(SEGMENT).unwrap();
      +        let world = Rc::new(World {
      +            env: env.clone(),
      +            config: Config {
      +                geometry,
      +                log_buffer: 256 << 10,
      +                budget: MemoryBudget::root("tree-test", Limit::Unlimited),
      +                max_frames: 2 * SPLIT_PINS,
      +                grow_by: 16 * PAGE_SIZE as u64,
      +                apply: |change, page| change.rm == RM_BTREE && apply(change, page),
      +                checkpoints: crate::checkpoints(&env),
      +            },
      +            now: RefCell::default(),
      +            base: RefCell::default(),
      +            since: RefCell::default(),
      +            acked: Cell::new(Lsn::ZERO),
      +            ascending: Cell::new(0),
      +            coverage: Cell::default(),
      +        });
      +
      +        let (e, budget) = (env.clone(), world.config.budget.clone());
      +        env.block_on(async move { create(e, geometry, &budget).await })
      +            .unwrap()
      +            .unwrap();
      +
      +        // Open store, create empty tree via `compare`, then put a key without waiting for WAL flush,
      +        // read and accept it via the same logic `World::operate` arm 8 uses, and crash immediately.
      +        let (w1, e1) = (Rc::clone(&world), env.clone());
      +        let read_before_crash = env
      +            .block_on(async move {
      +                let store = Store::open(e1, w1.config.clone()).await.unwrap();
      +                assert!(w1.compare(&store).await.is_ok());
      +
      +                let tree = Tree::new(store.pool().clone(), ROOT, owner());
      +                let permit = store.pool().permit(SPLIT_PINS).await.unwrap();
      +                let key = b"uncommitted-key".to_vec();
      +                let val = b"uncommitted-val".to_vec();
      +                let end = tree.put(&permit, &key, &val).await.unwrap();
      +
      +                // As `World::changed` does before `wait_durable(end).await`:
      +                let done = Change {
      +                    end,
      +                    key: key.clone(),
      +                    value: Some(val.clone()),
      +                };
      +                change(&mut w1.now.borrow_mut(), &done);
      +                w1.since.borrow_mut().push(done);
      +                assert!(store.wal().durable() < end, "WAL must not be durable yet");
      +
      +                // Exact check of `World::operate` arm 8 (`get` throws away LSN and returns Ok(())):
      +                let r_permit = store.pool().permit(1).await.unwrap();
      +                let (got, _ignored_lsn) = tree.get(&r_permit, &key).await.unwrap();
      +                assert_eq!(got.as_ref(), w1.now.borrow().get(&key));
      +                assert_eq!(got, Some(val));
      +                got
      +            })
      +            .unwrap();
      +        assert!(read_before_crash.is_some());
      +
      +        // Power loss before the WAL flush finishes.
      +        env.crash();
      +
      +        // After recovery, the uncommitted record is gone, yet `World::compare` accepts the loss
      +        // even though an acknowledged `get` already returned `Some("uncommitted-val")`!
      +        let (w2, e2) = (Rc::clone(&world), env.clone());
      +        let (post_crash_val, compare_ok) = env
      +            .block_on(async move {
      +                let store = Store::open(e2, w2.config.clone()).await.unwrap();
      +                let compare_ok = w2.compare(&store).await.is_ok();
      +                let tree = Tree::new(store.pool().clone(), ROOT, owner());
      +                let permit = store.pool().permit(1).await.unwrap();
      +                let (val, _) = tree.get(&permit, b"uncommitted-key").await.unwrap();
      +                store.close().await.unwrap();
      +                (val, compare_ok)
      +            })
      +            .unwrap();
      +        assert_eq!(post_crash_val, None);
      +        assert!(
      +            !compare_ok,
      +            "World::compare accepted loss of a value that an earlier get already observed and returned"
      +        );
      +    }
      +
      +    #[test]
      +    fn get_lsn_protects_confirmed_read_across_crash() {
      +        let cfg = SimConfig {
      +            max_io_latency_ns: 5_000_000,
      +            ..SimConfig::default()
      +        };
      +        let env = SimEnv::new(11, cfg);
      +        let geometry = Geometry::new(SEGMENT).unwrap();
      +        let config = Config {
      +            geometry,
      +            log_buffer: 256 << 10,
      +            budget: MemoryBudget::root("tree-lsn", Limit::Unlimited),
      +            max_frames: 2 * SPLIT_PINS,
      +            grow_by: 16 * PAGE_SIZE as u64,
      +            apply: |change, page| change.rm == RM_BTREE && apply(change, page),
      +            checkpoints: crate::checkpoints(&env),
      +        };
      +        let (e, budget) = (env.clone(), config.budget.clone());
      +        env.block_on(async move { create(e, geometry, &budget).await })
      +            .unwrap()
      +            .unwrap();
      +
      +        let (e1, c1) = (env.clone(), config.clone());
      +        env.block_on(async move {
      +            let store = Store::open(e1, c1).await.unwrap();
      +            let pool = store.pool();
      +            let permit = pool.permit(SPLIT_PINS).await.unwrap();
      +            let new = permit.allocate(1).await.unwrap();
      +            let credit = pool.credit_new(INIT_LOG, 0, &new).await.unwrap();
      +            let made = pool
      +                .with_new(&[], new, credit, |w| {
      +                    init_root(w, 0, owner());
      +                    Ok::<_, ()>(())
      +                })
      +                .unwrap()
      +                .unwrap();
      +            store.wal().wait_durable(made.1.unwrap()).await.unwrap();
      +
      +            let tree = Tree::new(pool.clone(), ROOT, owner());
      +            // Durable baseline value v1 (so Lsn::new(1) is already <= durable).
      +            let end1 = tree.put(&permit, b"k", b"v1").await.unwrap();
      +            store.wal().wait_durable(end1).await.unwrap();
      +
      +            // Write v2 without waiting on `end2`; instead, confirm via `Tree::get`'s returned LSN!
      +            let end2 = tree.put(&permit, b"k", b"v2").await.unwrap();
      +            assert!(store.wal().durable() < end2);
      +            let r_permit = pool.permit(1).await.unwrap();
      +            let (seen, read_lsn) = tree.get(&r_permit, b"k").await.unwrap();
      +            assert_eq!(seen.as_deref(), Some(&b"v2"[..]));
      +            store.wal().wait_durable(read_lsn).await.unwrap();
      +        })
      +        .unwrap();
      +
      +        // Crash right after `wait_durable(read_lsn)` returned!
      +        env.crash();
      +
      +        let (e2, c2) = (env.clone(), config);
      +        let recovered = env
      +            .block_on(async move {
      +                let store = Store::open(e2, c2).await.unwrap();
      +                let tree = Tree::new(store.pool().clone(), ROOT, owner());
      +                let permit = store.pool().permit(1).await.unwrap();
      +                let (val, _) = tree.get(&permit, b"k").await.unwrap();
      +                store.close().await.unwrap();
      +                val
      +            })
      +            .unwrap();
      +        assert_eq!(recovered.as_deref(), Some(&b"v2"[..]));
      +    }
       }
    ──────
    5. Limits

    • Multi-threaded races not checked: Pool in Phase 1 is single-threaded (P1-A19). Notably, get, scan, ceiling, and floor (crates/btree/src/tree.rs:511-613) call pin.read(|page| Node::open(page)...) without re-checking level == 0 or side(key) == Side::Here after
    self.leaf returns; that is safe on one thread (no .await between self.leaf and pin.read), but under multi-threaded workers in Phase 3 another thread could split the leaf or grow the root before pin.read latches the frame.
    • Out-of-scope dependencies: Pool frame management, WAL group durability, and page mapping (crates/buffer, crates/wal), as well as Table uniqueness probes (step 10) and columnitectl check without a pool (step 11), were inspected only at their interface boundaries
    with columnite-btree.
    • Simulation scale: I ran 10,000 seeds (tree --from 0 --seeds 10000 under --profile sim, 0 failures on existing oracle) plus 150 debug seeds and targeted adversarial tests on macOS and Linux Docker, not the 10-million-seed or 1-billion-key gate runs.
    • Rule 1 confirmation: Confirmed. I did not read docs/review/reports/, docs/review/audits/, commit messages, git log, or git show at any point during this review, and all production source files remain unmodified and uncommitted.

  ─────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  >
```

## Disposition

The reviewer's tests were added to `phase1-close` at `372c031`, which has the fixes of lens A. Eleven
of the fifteen passed there; four failed (F1 put, F6 key length through `write`, F10, and the
simulation test of F7.1). The removal went through an EGM review (`egm-design`,
`egm-inventive-catalyst`, `egm-zoom-out`, `egm-codebase-details`), whose outcome P1-A21 records.

| Finding | Outcome | Commit |
| --- | --- | --- |
| F1 overlapping heap ranges, a put panics | `problem` and `check` found the overlap since lens A (F6), but a put over it still panicked: the removal zeroed part of the other entry. Fixed by the cause: a removal leaves its bytes as garbage, so no record writes into the heap in place. The format lets garbage hold anything, and `problem` checks the gap between the offsets and the heap. An overlap check in `removable` was measured (0.4 to 2.7 µs per call, up to three calls per update) and rejected. | `03414b6` |
| F2 inflated GARBAGE | Fixed before (lens A F1, F2): the reviewer's test passes. | `2334926` |
| F3 fences that do not rise, a loop | Fixed before (lens A F3, F4): `put` returns `XX001`. | `2334926` |
| F4 CUT with an empty fence | Fixed before (lens A F2). | `2334926` |
| F5 a damaged early slot in an ascending split | Fixed before: a split checks the node with `problem` first (lens A F5). | `2334926` |
| F6 MAX_KEY, MAX_ENTRY, flags | Fixed before in records, `problem` and `check` (lens A F5, F6). Through `place` and `write` a long key panicked inside the pool; `write` now asserts both lengths first. | `2334926`, `03414b6` |
| F7.1 reads not tied to durability | Fixed before (lens A F7.1): each get, scan batch and empty delete is checked against the changes it may have seen. The reviewer's test calls `get` without that check, so it is changed to show it. A read is certain only once the log is durable up to the position it returns; a loss that nobody waited for is allowed. | `f5ca1f2` |
| F7.2 no check after the last round | Fixed: the tree, table, pages and wal scenarios open the database once more after the last crash and compare it. The wal scenario then stops the log, which otherwise held each seed's disk (2.2 GB for 2,000 seeds; the Linux CI container killed the run). | `03414b6`, `84372e4` |
| F7.3 mutations not caught | The reviewer's tests catch both: `split_point_uses_middle_when_node_has_sibling` and the skipped sibling. | `0e114e7` |
| F8 REBUILD over a non-root page | Fixed before (lens A F5). | `2334926` |
| F9 messages | Fixed before (lens A F7.2): `TooLong` names both limits; the hint of `Damaged` points to `columnitectl check`. Which check failed is not carried: `columnitectl check` reports it. | `2334926` |
| F10 a wrong place deletes the wrong entry | Fixed: a place carries its page; `write` and `erase` panic before logging if the page is another one or of another tree, and `write` if the key is not where the place says (`search`, O(log n)). Rejected: room for two writes in `leaf_with_room` (no caller needs it), and crediting the old entry of an update, which saves at most one split. | `03414b6` |

The reviewer's tests are kept (`0e114e7`). Changes:
- the test of the overlapping heap asserts that `check` finds the overlap and that the put succeeds
  without hurting the other entry;
- the test of the 9,000-byte key and the test of the other tree's place expect the new panics;
- the problem test expects a refused 9,000-byte key to leave the page as it was;
- the simulation test of F7.1 shows the position that the read returns;
- names say what the code does now.
