# Review brief: Phase 1 step 10, hot row page, system root, row ID tree, indexes and the table

Step 10 of the order of work in `docs/design/05-phase-1-decisions.md` puts rows on top of the tree.
A page of hot rows holds the values of each column together (PAX) and describes itself, so redo
needs no schema. The system root (page 1) lists the roots of each table's row ID tree and indexes.
The row ID tree maps the first row ID of each page to the page. Every index entry is the encoded key
followed by the row ID. A table offers `insert`, `get`, `update`, `delete`, `scan` and `scan_index`
without transactions: each change is one atomic group, and every answer is `Unconfirmed` until the
log is durable up to its LSN. Writers of a table take turns from before they read until their group
is in the log; that turn is what makes the uniqueness check safe. A row that outgrows its page is
deleted and inserted again with a new ID, in one group with all index entries. P1-A22 governs. It
replaces P1-D10 and P1-D11 where they differ; the "For later steps" of P1-A21 (uniqueness, the
reserved hint, the smallest log buffer) apply too. Reviewers get the
[prompt](../s4-review-prompt.md) with this brief and one lens below.

## Scope

- Design: `docs/design/05-phase-1-decisions.md`, P1-A22 (all of it), P1-D10, P1-D11, and in
  P1-A21 the three items "Step 10" under "For later steps".
- Specification: `docs/format/hot.md` (page, records, row ID tree, indexes), `docs/format/system.md`.
- Code: `crates/hot/src/page.rs` (`capacity`, `HotPage`, `problem`, the record bodies and `apply`);
  `crates/storage/src/system.rs`; `crates/storage/src/table.rs`; `crates/storage/src/turn.rs`;
  `crates/storage/src/database.rs` (`open`, `prepare`, `create_table`, `table`, `MIN_LOG_BUFFER`).
- Tests: `crates/hot/src/page/tests.rs`, the `tests` modules of `system.rs` and `turn.rs`,
  `crates/storage/src/database/tests.rs`.
- Checker: `testing/sim/src/table.rs` (scenario `table`, that is `Params::new`). What it accepts is
  a claim of the author too.
- Used: `crates/btree/src/tree.rs` (`leaf_with_room`, `place`, `write`, `erase_key`, `ceiling`,
  `floor`), `crates/types/src/key.rs` (`encode`, `encode_row_id`), `crates/buffer/src/pool.rs`
  (`with_write`, `with_new`, and the assertion that a change fits in `Writer::change`).

Out of scope: the B+tree itself (step 8); the key encoding (step 9); `crates/storage/src/check.rs`,
`verify.rs` and the silent faults of the scenario `storage` (step 11); the pool and recovery (steps
5 and 6).

## Questions

1. Is every operation wholly present or wholly absent after a crash or a kill at any I/O? Follow
   `insert`, `update` (both the in-place path with an optional `COMPACT` and the move) and `delete`
   into `commit`. `add_page` is a group of its own that comes before the operation's group, and so
   are splits. After a crash between them, does the database still open, is the empty page reused
   by the next insert, and do the row IDs stay without gaps?
2. Can a record fail to apply after it was logged? `Writer::change` logs first and then asserts
   that `apply` succeeded. In `commit`, only the index places are checked inside the closure; the
   hot records (`INSERT` at `last.count`, `UPDATE`, `DELETE`, `COMPACT`) rely on what was read
   before the awaits for leaves, splits and credit. Is the turn enough to make that safe on every
   path, also when `place` reads the last page and `add_page` then re-initialises an empty one?
   Check that `insert_body` and `update_body` always agree with the page's directory (number of
   columns, nulls in columns that cannot be null, duplicate columns).
3. Can two rows with the same unique key both be acknowledged? `conflict` uses `Tree::ceiling` on
   the encoded key and `starts_with`, outside the closure, under the turn. Are keys with a null
   excluded exactly when SQL excludes them? In `update`, the probe runs only when the key changes;
   is a row that moves (new row ID, same key) then still unique? Is a refusal (`23505`) given only
   after the log is durable up to what it saw (`refuse` waits on `confirm`)?
4. Is every answer safe to give? `Unconfirmed::lsn` for reads is the greatest `page_lsn` of the
   pages used, which may lie inside a group (P1-A22 argues the log becomes durable only at group
   ends). Check `get` and `scan` (row ID tree leaf and page of rows), `scan_index`, a `delete` or
   `update` that finds nothing, and the `Unique` refusal. `peek` hands out the value before it is
   confirmed: can a row ID that a crash gives out again reach anybody but the next operation of the
   same client?
5. Are row IDs right? They come from the last page: base + number of slots used, with no gaps, and a
   new page starts where the last one ended. Check `find_end` (the row ID tree's `floor` of
   `RowId::MAX`), `used_slot`, `add_page` and `place` after an error in `commit` and after a crash.
   Can a row ever get the ID of a row that a client has seen, or can `update` move a row into its own
   page (P1-A22 says it cannot)?
6. Does `hot::apply` refuse every record that `table.rs` cannot produce, in redo as `XX001`? Look at
   `INIT` over a page that has rows (`hot.md` allows only a new page or one without rows; the code
   does not check `count`), `INSERT` and `UPDATE` that change the page and then fail half way,
   `UPDATE` of the same column twice, a variable value at the heap's floor, and padding of up to 7
   bytes. Is `system::apply`'s `INIT` safe over a page that is not empty, and does it check the body
   before it changes the page?
7. Are `HotPage::open` and `problem` strict enough that a damaged page cannot cause a panic, an
   out-of-range read or an endless loop in `table.rs`? Think of a directory whose arrays overlap,
   references that overlap each other, `GARBAGE` that does not add up, a state byte other than 0 to
   2, and text that is not UTF-8. Does `System::read` refuse non-zero bytes 40 to 64, index IDs above
   `u32::MAX`, and a root of 0?
8. Is the capacity of a new page right? `capacity` takes the larger of the average and 32 bytes per
   row when there are variable columns. Can a row that `Schema::fits` accepted ever find no page,
   or a page be laid out with room for fewer rows than its capacity promises? Is the 2,048-byte value
   limit enforced both in `Schema::value` and in `apply`?
9. Are the limits checked where P1-A22 says: 16 indexes, 256 columns, keys of at most 2,040 bytes with
   the row ID, `log_buffer` at least 1 MiB, `MAX_PINS` frames? Derive the largest group (an update that
   moves a row of a table with 16 indexes) and check that its credit fits into `MIN_LOG_BUFFER` and its
   pins into `pins(16)`. Are splits inside `commit` (one `leaf_with_room` per index, with earlier
   leaves still pinned) covered by `SPLIT_PINS`?
10. Is the interface safe? `Database::table` accepts any column schema for a table that has no page
    yet, and never compares index definitions or the `unique` flag, because the page file does not
    store them. `Table` objects are cached per database so that turns and `last` are shared; can a
    caller get two `Table` objects for one table? Do `TableError` values map to the right SQLSTATE
    (`Limits` is `F0000`, `Changed` and `Schema` are `XX000`), and is the hint of `Limits` ("log_buffer
    needs 1 MiB at least") right when the pool is the reason?
11. Can the checker miss a violation of questions 1 to 5? In `testing/sim/src/table.rs`, `get` accepts
    the row as it was before the operation began; a refused key is accepted if any row written since
    the operation began had it, even one deleted again; `compare` accepts any prefix after the
    acknowledged changes and builds the expected index entries from the model rows. Would it notice
    an index entry with the wrong key for its row, a moved row whose old entry stays, or a row ID given
    out twice across a crash? There is only one table per seed; is anything that depends on several
    tables (the system root, owners, turns) tested elsewhere?

**Blocking:** a "no" to the first question of 1; a "yes" to 2 (a record that can fail after it is
logged); a "yes" to the first question of 3; a "no" to the first question of 4 or 5; a record
accepted in 6 that the code cannot produce and that leaves a page that does not open; a panic or a
read outside the page in 7; a row accepted by `fits` that finds no page in 8; a group in 9 larger
than the log buffer; for 11, a violation that the checker is meant to find and accepts.

## How to try to break it

- Tests go in `crates/hot/src/page/tests.rs` (pure page functions; see `Twin`, which applies each
  record live and padded as in redo, and the property tests there), in `crates/storage/src/database/tests.rs` (tables on a simulated disk; see `start`,
  `checked`, `rows_that_move` and `contradictions_between_pages`), or in the `tests` module of
  `testing/sim/src/table.rs`.
- Commands: `cargo test -p columnite-hot` (6 tests, about 4 seconds);
  `cargo test -p columnite-storage -- database table system turn` (19 tests, under a second);
  `cargo test -p columnite-sim table::` (two tests of 150 seeds each, about 35 seconds in debug);
  many random runs: `cargo run -q -p columnite-sim --profile sim -- table --from 0 --seeds 10000`
  (about 30 seconds on 10 cores after the build). Linux: `sh docker/test.sh cargo nextest run -p
  columnite-hot -p columnite-storage -p columnite-sim`.
- Ideas:
  - A deliberate bug: in `Table::conflict`, return `None` when the index has more than one column,
    or in `update`, skip the edits of indexes whose key did not change also when the row moved.
    `table::` or the scenario should fail; if not, that is a finding for question 11.
  - Kill the process after the group of `add_page` and before the operation's group, at every I/O,
    then insert again. Check row IDs, the reused empty page and `storage::check`.
  - Two tasks insert the same unique key while a third deletes the row that has it, with page misses
    on the index leaves (a pool of `MAX_PINS` frames). Count acknowledged rows with that key.
  - An update that grows a text column of a row in a full page of a table with 16 indexes and keys of
    2,032 bytes: count pins and the bytes of its group against `pins(16)` and `MIN_LOG_BUFFER`.
  - Feed `hot::apply` an `INIT` over a page with rows, an `UPDATE` that names a column twice, and an
    `INSERT` whose null bitmap marks a column that cannot be null; check what redo does with each.

## Lenses

**Lens A, durability and correctness.** Questions 1 to 6, 8 and 9: atomic operations, records that
cannot fail after logging, uniqueness, answers that wait for the log, row IDs, strict records,
capacity and limits.

**Lens B, checker, errors, interface, security and performance.** Questions 6, 7, 10 and 11: what the
tests and the scenario `table` miss, parsing of untrusted page bytes, misuse of `Database` and
`Table`, error codes and hints, and agreement between `hot.md`, `system.md` and the code.
