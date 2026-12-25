# System root, format 3

The page with ID 1 and type 7. It says where the trees of the tables are. Decisions: P1-A22 in
`docs/design/05-phase-1-decisions.md`, P2-A6, P2-A7 and P2-A10 in `docs/design/06-phase-2-decisions.md`. Code: `columnite_storage::system`.
All numbers are little-endian. Format 1 had no dropped tables, and in format 2 they stayed for ever; neither is read any more.

## Page

In the common [page header](page.md): the owner is 0, flags are 0, *count* is the number of trees, dropped ones included,
*free* the end of the list.

| Offset | Size | Field |
| --- | --- | --- |
| 32 | 4 | ID of the next table, above all below |
| 36 | 4 | ID of the next index, above all below |
| 40 | 24 | zero |
| 64 | to *free* | the trees, one after the other, 16 bytes each |

A tree:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | ID of its table |
| 4 | 4 | bits 0 to 30: ID of the index, or 0 for the [row ID tree](hot.md#row-id-tree) of the table; bit 31: *dropped* |
| 8 | 8 | its root |

The IDs begin at 1. Each table has one row ID tree, before its indexes; these need not be neighbours. The IDs of tables
rise, those of indexes are unique; there may be gaps. No two trees have the same root, dropped ones included. A table has
at most 16 indexes that are not *dropped*.

A table is dropped if its row ID tree is *dropped*. That says that the table was dropped, or that its creation was
undone. An index is dead if it or its table is *dropped*. *dropped* says of an index that it was dropped, that its creation was
undone, or that it is not filled yet. All of this may still be undone while the log has a transaction without a commit.
When recovery is over, nobody can see a dead tree any more. Its pages are given back from its right end on, a group at a time, and the last
group removes its entry. Until then it is a valid tree, but for this: the last node of each level may have a sibling and a high fence, and a
dead index may lack entries of rows.

## Records

[Page records](wal.md#page-records) of resource manager 4.

| `kind` | Body | Change |
| --- | --- | --- |
| 1 | empty | an empty system root, when a database is opened for the first time; records of kind 2 for the tables of the [catalog](catalog.md) follow in the same group, and belong to no transaction |
| 2 | the trees of a table as above, none *dropped*, with the next IDs | they are added at the end |
| 2 | one index as above, *dropped*, with the next ID, of a table that is there and not *dropped* | it is added at the end |
| 3 | the first 8 bytes of a tree, without *dropped* | the tree is *dropped*, and was not before |
| 4 | the same | the tree is not *dropped* any more, and was before |
| 5 | the same | the entry of a dead tree goes, those behind it move up. For a table: only when it has no indexes any more, dropped ones included |

A table is created in one group: the record of kind 2, and one of kind 1 of the [B+tree](btree.md) for each root. An
index is created with a group like this too, then filled, and is there with a record of kind 4.

Changes of a transaction are kind 2 for a table, and kinds 3 and 4. Kind 3 reverses kind 2 and kind 4, and kind 4
reverses kind 3. Undo of a creation leaves the entries and the trees; they are given back later, as those of any dead table. Kind 2 for an index is not undone, nor is kind 5.
