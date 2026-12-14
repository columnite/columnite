# Review brief: Phase 1 step 8, B+tree with splits

Step 8 of the order of work in `docs/design/05-phase-1-decisions.md` is a B-link tree over the page
pool. Every node has a right sibling and two fence keys. A split only moves keys to the right, and no
page is ever freed, so a descent holds one pin and follows the sibling if its key has moved. The root
keeps its page ID: when it is full, its entries move into two new children. Each split is an atomic
group of its own, made before the insert that needs the room. Reads return the LSN up to which the
log must be durable before the answer may be given. P1-A21 governs. It replaces P1-D8 where they
differ and the split cascade in P1-D4. P1-A3 (entries at most 2 KiB) and P1-A10 (no merges, no
prefix truncation, no bulk load) apply too. Reviewers get the [prompt](../s4-review-prompt.md) with
this brief and one lens below.

## Scope

- Design: `docs/design/05-phase-1-decisions.md`, P1-A21 (all of it, including "For later steps"),
  P1-D8, P1-A3, P1-A10.
- Specification: `docs/format/btree.md`; `docs/format/wal.md`, Page records.
- Code: `crates/btree/src/node.rs` (`Node`, `split_point`, `problem`, `apply` and the four records),
  `crates/btree/src/tree.rs` (`descend_from`, `leaf_with_room`, `split`, `grow`, `split_below`,
  `place`, `write`, `erase`, `erase_key`, `get`, `scan`, `ceiling`, `floor`, `put`, `delete`),
  `crates/btree/src/check.rs`.
- Tests: `crates/btree/src/node/tests.rs`, `crates/btree/src/tree/tests.rs`.
- Checker: `testing/sim/src/tree.rs` (scenario `tree`). What it accepts is a claim of the author too.
- Used: in `crates/buffer/src/pool.rs`, `Pool::with_write`, `Pool::with_new`, `write_group` (the
  assertion "an error after a change") and `Writer::change`; `Pool::credit` there and
  `Pool::credit_new` in `crates/buffer/src/pool/mapping.rs`; `crates/buffer/src/change.rs`
  (`change_len`, the padding of bodies).

Out of scope: the pool, its frames and credit (step 5); recovery (step 6); allocation (step 7); the
users of the tree, that is the row ID tree, the indexes and the uniqueness probe (step 10);
`columnitectl check`, which calls `check.rs` without a pool (step 11).

## Questions

1. Can a descent end at the wrong node or loop? Follow `descend_from` while other tasks split the
   node it waits for, split the root into a new level, or split its parent. It checks the level and,
   after a step to the right, that the low fence equals the high fence it came from. After a step
   down it checks neither the child's low fence nor its owner beyond `Tree::node`. Is any reachable
   interleaving reported as `Damaged` although nothing is damaged?
2. Is every split complete in one group, and is the tree valid after each group, also after a crash
   between the groups of a cascade? Check `grow` (two `init` and one `REBUILD` of the root) and
   `split_below` (`REBUILD` of the right half, `CUT` of the left, `INSERT` in the parent). Is the
   claim "a crash in between leaves one split more than needed" true for every level?
3. Is everything decided inside the closure of `with_new`, after the last await? `split` awaits
   `allocate`, a second `descend` for the parent and `credit_new`. Can the parent found by that
   second descent be the wrong one, so that `split_below` returns `Damaged` (its `child(at - 1) ==
   left` test) where it should restart?
4. Can a closure return an error after its first change? In `put` and `delete`, and in a caller
   that changes several trees in one group, is every `place` found before the first `write` or
   `erase`? `write` with `place.found` erases and then inserts at the same index; is the room that
   `place` checked enough for that?
5. Does `leaf_with_room` always end? It treats any error of `place`, also `Refused::Damaged`, as
   "no room" (`tree.rs`, the `is_ok()` after `self.leaf`). A leaf whose header opens but one of whose
   entry offsets is out of range, and which has room, makes `place` fail with `Damaged` and the
   split closure return `Restart`. Does `put` then spin for ever, allocating and dropping a page in
   each round, instead of reporting `XX001`?
6. Does `node::apply` refuse every record that `tree.rs` cannot produce, in redo as `XX001` and live
   as a panic? `INSERT` checks the index, the fences, the room and the length of a child ID. Does
   `CUT` check that the sibling is not 0, that the new high fence is above the low fence, and that
   the result opens? Does `REBUILD` over an existing page accept anything but the tree's root or a
   fresh page? Are up to 7 zero bytes of padding accepted and an eighth refused, in every record?
7. Is `Node::open` with `problem` strict enough that no damaged page can make a later call panic or
   read outside the page? Look at fences that overlap entries, a heap that starts inside the slot
   array, `GARBAGE` near `END - heap`, and offsets near `u16::MAX`. Is the format example in
   `btree.md` byte for byte what the code writes?
8. Do the limits hold? A key of 2,040 bytes plus a child ID must fit into an inner node, and a node
   must always take at least the entry that needs room after one split. Check `split_point`: the
   "last entry only" rule for loads in key order, a full last node that gets a high fence, and a node
   of one huge entry next to small ones. Is the credit in `split` (`REBUILD_HEAD + BODY.len()` per
   new node) an upper bound for every record it writes?
9. Do answers rest on the log? `get`, `scan`, `ceiling` and `floor` return the greatest `page_lsn`
   of the leaves they read; `delete` without a change returns the leaf's `page_lsn`. Can a reader
   report an absence or a value that a crash undoes, because a change of that leaf lies after the
   returned LSN? Is `floor` right only because entries of that tree are never removed, and is that
   assumption written where the next user will see it?
10. Can the checker miss a violation? `World::changed` updates the model right after the change
    returns; the `get` answer's LSN is thrown away; `compare` accepts any prefix after the
    acknowledged changes. Would the scenario notice a `get` that reports a value whose record is not
    durable, a split whose `CUT` lands without its `INSERT`, or a sibling chain that skips a node?
    Does `check.rs` notice a node reachable twice, a cycle of siblings, or a last node of a level
    that has a sibling?
11. Errors: `TreeError::Damaged` names the page and maps to `XX001` with the hint "restore from a
    backup"; `TooLong` maps to `54000`. Is the hint right where a bug, not the disk, made the page
    wrong? Is the text of `TooLong` ("an index entry is longer than 2048 bytes") right for a key
    of 2,041 to 2,048 bytes with an empty value?

**Blocking:** a "yes" to the first question of 1 (wrong node) or to 4; a "no" to the first
question of 2, to 3 or to 9 (first question); an endless loop in 5; a record accepted in 6 that
`tree.rs` cannot produce and that leaves a page that does not open; a panic or a read outside the
page in 7; a node that cannot take its entry in 8; for 10, a violation that the checker is meant to
find and accepts.

## How to try to break it

- Tests go in `crates/btree/src/node/tests.rs` (pure page functions), in
  `crates/btree/src/tree/tests.rs` (a tree on a simulated pool; see `start`, `checked` and
  `a_descent_that_comes_late` there), or in the `tests` module of `testing/sim/src/tree.rs`.
- Commands: `cargo test -p columnite-btree` (16 tests, about 4 seconds);
  `cargo test -p columnite-sim tree::` (150 seeds, about 11 seconds in debug); many random runs:
  `cargo run -q -p columnite-sim --profile sim -- tree --from 0 --seeds 10000` (about 25 seconds
  on 10 cores after the build). Linux: `sh docker/test.sh cargo nextest run -p columnite-btree
  -p columnite-sim`.
- Ideas:
  - A deliberate bug: in `split_point`, return `last` also when the node has a sibling, or in
    `descend_from` drop the test that the low fence equals the fence it came from. One of the tests
    or the scenario should fail; if none does, that is a finding for question 10.
  - Damage one entry offset of a leaf that has room (keep the checksum valid, as the fuzz target
    `testing/fuzz/fuzz_targets/pages.rs` does), then call `put` with a key that belongs into that
    leaf. Bound the test by the simulator's step limit; an endless loop is the answer to question 5.
  - Two tasks: one waits in `split` between `allocate` and `with_new` while the other splits the
    same node and its parent. Check that the first one restarts and never reports `Damaged`.
  - Feed `node::apply` every record kind with bodies cut at each length, a `CUT` with sibling 0 or
    a fence below the low fence, and a `REBUILD` over a leaf of the same owner that is not the root.
    Then call `Node::open` and `problem` on the result.
  - Keys of exactly 2,040 bytes with values that make the entry 2,048 bytes, inserted in ascending,
    descending and random order until the tree has four levels; then `check` it.

## Lenses

**Lens A, durability and correctness.** Questions 1 to 6, 8 and 9: descents under concurrent splits,
atomic and complete splits, decisions inside the closure, termination, strict records, limits,
answers that wait for the log.

**Lens B, checker, errors, interface, security and performance.** Questions 5, 6, 7, 10 and 11:
what the tests, `check.rs` and the scenario `tree` miss, parsing of untrusted page bytes, error
texts and hints, and misuse of `place`, `write` and `erase` by callers.
