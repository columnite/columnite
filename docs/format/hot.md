# Pages of hot rows, format 2

Pages of type 5. The values of a column lie together (PAX). The page describes itself, so redo and tools need no schema.
Format 2 is provisional until overflow pages exist; format 1 is refused with `0A000`.
Decisions: P1-A22 in `docs/design/05-phase-1-decisions.md`, P2-A2 in `docs/design/06-phase-2-decisions.md`. Code: `columnite_hot::page`. All numbers are little-endian.

```mermaid
flowchart LR
    H["header<br/>0..64"] --> D["directory<br/>8 bytes per column"] --> S["states<br/>1 byte per slot"] --> A["arrays<br/>column after column"] --> G["gap"] --> V["variable values<br/>grow to the left"]
```

## Page

In the common [page header](page.md): the owner is the table, flags are 0, *count* is the number of slots that were used, *free* the start
of the variable values. Slots are used in order and never again. The row in slot *n* has the ID *base + n*.

| Offset | Size | Field |
| --- | --- | --- |
| 32 | 8 | *base*: ID of the first row |
| 40 | 4 | version of the table's schema |
| 44 | 2 | *capacity*: number of slots, at least 1 |
| 46 | 2 | number of columns, at most 256 |
| 48 | 2 | bytes of the variable values that no live row uses |
| 50 | 14 | zero |
| 64 | 8 × columns | directory |
| then | *capacity* | state per slot: 0 not used yet, 1 live, 2 deleted |

A column in the directory: type (1), zero (1), column ID (2), offset of its null bitmap (2), offset of its values (2). Column IDs are at
least 1 and rise from column to column. A column keeps its ID as long as it is there, and no other one of the table gets it. The bitmap's offset is 0 if the column
cannot be null.

Then follow, for each column, the null bitmap (bit *n* of the slot, lowest bit first; 1 is null) and the values. The states and every array are
filled up with zeros to a multiple of 8 bytes; so all begin at one. The bytes up to *free* are zero.

| Type | Code | Width | Value |
| --- | --- | --- | --- |
| boolean | 1 | 1 | 0 or 1 |
| smallint, integer, bigint | 2, 3, 4 | 2, 4, 8 | |
| real, double precision | 5, 6 | 4, 8 | IEEE 754, all bits kept |
| text, bytea | 7, 8 | 4 | offset (2) and length (2) of the variable value; both 0 if it is empty |
| date | 9 | 4 | days since 2000-01-01 |
| timestamp without, with time zone | 10, 11 | 8 | microseconds since 2000-01-01 00:00 (UTC) |
| uuid | 12 | 16 | |

- A null has zeros in the array; a variable null has the reference 0 with length 0. A variable value has at most 2,048 bytes;
  text is UTF-8. The values of live rows do not overlap.
- *base* is at least 1, and *base* + *capacity* is at most 2^64 − 1: the last slot's ID is below the largest row ID.
- A deleted row keeps its values until the page is compacted. After that its variable values are empty.
- The lengths of the variable values of live rows and the unused bytes add up to the bytes from *free* to 16,320.

## Records

[Page records](wal.md#page-records) of resource manager 3. Up to 7 zero bytes of padding may follow.

| `kind` | Body | Change |
| --- | --- | --- |
| 1 | owner (4), schema version (4), *base* (8), *capacity* (2), number of columns (2), per column type (1), 1 if it can be null (1), column ID (2) | the page is empty and has this layout: a new page, or one of the same owner without rows. At least one column |
| 2 | slot (2), null bitmap of the columns, per column that is not null: fixed values as in the page; variable ones length (2), bytes | a live row in the next slot. Bits of the bitmap after the last column are zero |
| 3 | slot (2), then the row as in kind 2 | the row, which has these values, is deleted |
| 4 | slot (2), number of columns (2), per column: its number (2), new length (2; `0xFFFF` is null), new bytes, old length (2), old bytes | these values change from the old to the new ones, each column at most once. A variable value that is not longer than the old one takes its place; the rest of it becomes zero |
| 5 | empty | only the variable values of live rows stay: written from 16,320 downwards, column by column, in each in the order of the slots |
| 6 | slot (2), number of columns (2), per column: its number (2), length (2; `0xFFFF` is null), bytes | undoes 4: as there, without a check of old values |
| 7 | slot (2), then the row as in kind 2 | undoes 3: the deleted row is live again with these values. The unused bytes stay as many as they are |
| 8 | slot (2) | undoes 2: the row is deleted |

New variable values go directly below *free*. If those that a record of kind 2, 4, 6 or 7 puts there do not fit into the gap, the page is first
compacted as by kind 5, without the values that the record replaces, and then **all** its variable values go below *free*, none into an old
place. Whether they fit is a matter of the page and the body alone, so redo does the same.

Old values are compared byte by byte: a NaN with other bits, or 0.0 for −0.0, is another value.

A record of kind 4 whose body is longer than 16,392 bytes would not fit into the log beside an image of the page. One of kind 5 is before it
in its group and has the image instead.

A record that does not fit to the page changes nothing of it; redo then stops with `XX001`. The table asks the same question before it logs
a record, so a damaged page gives `XX001` and never stops the server.

Example: a page for 3 rows with an integer that cannot be null and a nullable text has the directory `03 00 01 00 00 00 58 00`,
`07 00 02 00 68 00 70 00`: states at 80, integers at 88, bitmap at 104, references at 112.

## Row ID tree

A [B+tree](btree.md) whose owner is the table. Key: *base* of a page, 8 bytes, big-endian. Value: kind (8; 1 is a page of hot rows), page
ID (8). Entries are never removed. A row is in the page of the last entry that is not greater than its ID. The first page has base 1, and each
other one begins where the one before ends.

## Indexes

A B+tree whose owner is the index. Key: the [index key](key.md) and the row ID. The value is empty. Every live row has the entry of its present
key. Other entries may be left from deleted rows, from keys that rows had before and from changes that were undone: they are stale until they are removed
(P2-A4), and a reader compares the key with the row. The row ID of every entry was given out.
