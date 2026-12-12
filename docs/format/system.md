# System root, format 1

The page with ID 1 and type 7. It says where the trees of the tables are. Decision: P1-A22 in
`docs/design/05-phase-1-decisions.md`. Code: `columnite_storage::system`. All numbers are little-endian.

## Page

In the common [page header](page.md): the owner is 0, flags are 0, *count* is the number of tables, *free* the end of the list.

| Offset | Size | Field |
| --- | --- | --- |
| 32 | 4 | ID of the next table |
| 36 | 4 | ID of the next index |
| 40 | 24 | zero |
| 64 | to *free* | the tables, one after the other |

A table:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | its ID |
| 4 | 4 | number of indexes, at most 16 |
| 8 | 8 | root of its [row ID tree](hot.md#row-id-tree) |
| 16 | 16 each | ID (8) and root (8) of an index |

The IDs of tables and of indexes begin at 1 and have no gaps.

## Records

[Page records](wal.md#page-records) of resource manager 4.

| `kind` | Body | Change |
| --- | --- | --- |
| 1 | empty | an empty system root, when a database is opened for the first time |
| 2 | a table as above | it is added at the end |

A table is created in one group: this record, and one of kind 1 of the [B+tree](btree.md) for each root.
