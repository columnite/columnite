# System root, format 2

The page with ID 1 and type 7. It says where the trees of the tables are. Decisions: P1-A22 in
`docs/design/05-phase-1-decisions.md`, P2-A6 in `docs/design/06-phase-2-decisions.md`. Code: `columnite_storage::system`.
All numbers are little-endian. Format 1 had no dropped tables; it is not read any more.

## Page

In the common [page header](page.md): the owner is 0, flags are 0, *count* is the number of tables, dropped ones included, *free* the end of the list.

| Offset | Size | Field |
| --- | --- | --- |
| 32 | 4 | ID of the next table, above all below |
| 36 | 4 | ID of the next index, above all below |
| 40 | 24 | zero |
| 64 | to *free* | the tables, one after the other |

A table:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | its ID |
| 4 | 4 | bits 0 to 30: number of indexes, at most 16; bit 31: *dropped* |
| 8 | 8 | root of its [row ID tree](hot.md#row-id-tree) |
| 16 | 16 each | ID (8) and root (8) of an index |

The IDs begin at 1. Those of tables rise, those of indexes are unique; there may be gaps. No two trees have the same root,
those of dropped tables included.

*dropped* says that the table was dropped, or that its creation was undone. Both may still be undone while the log has a
transaction without a commit. When recovery is over, nobody can see such a table any more; its trees are intact and still
take up their pages.

## Records

[Page records](wal.md#page-records) of resource manager 4.

| `kind` | Body | Change |
| --- | --- | --- |
| 1 | empty | an empty system root, when a database is opened for the first time |
| 2 | a table as above, not dropped, with the next IDs | it is added at the end |
| 3 | ID of a table (4), zero (4) | it is *dropped*, and was not before |
| 4 | ID of a table (4), zero (4) | it is not *dropped* any more, and was before |

A table is created in one group: the record of kind 2, and one of kind 1 of the [B+tree](btree.md) for each root. Kinds 2 and 3
are changes of a transaction. Kind 3 reverses kind 2, and kind 4 reverses kind 3; the roots of a table whose creation is
undone stay.
