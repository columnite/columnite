# Page mapping, format 1

Where every page of `pages/main.db` is. Decision: P1-A20 in `docs/design/05-phase-1-decisions.md`.
Code: `columnite_buffer::mapping`. All numbers are little-endian. Both kinds of pages have the common
[page header](page.md) with owner 0, flags, count and free 0.

```mermaid
flowchart TD
    SP["slot 1: space page<br/>next page ID, next slot"]
    R["slot 2: root, level 3"] --> M["level 2"] --> L["level 1: leaf"] --> P["page"]
```

## Space page (type 2)

Page ID 2^63, always in slot 1.

| Offset | Size | Field |
| --- | --- | --- |
| 32 | 8 | the first page ID that was never used, 1 to 1,018³ |
| 40 | 8 | the first slot that was never used, 3 to 2^32 |
| 48 | 16,272 | zero |

## Mapping page (type 1)

The tree always has three levels, with the root in slot 2. The ID of a mapping page has bit 63 set, the level (1 to 3)
in bits 56 to 62, and in bits 0 to 55 its number on that level. Page *n* of a level covers the entries *n* × 1,018 to
*n* × 1,018 + 1,017 of the level below; level 0 are the mapped pages with their IDs.

A page has 1,018 entries of 16 bytes from offset 32 on:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 4 | slot |
| 4 | 2 | zero |
| 6 | 2 | bit 0: allocated. Bit 15 is reserved for "shared, copy before write" (Phase 6). All others zero |
| 8 | 8 | zero; reserved for the expected `page_lsn` (P1-A7) |

An entry that is not allocated is all zero. Anything else is corruption. Page ID 0 is never allocated. Page ID 1 is the
system root: the first allocation in a database must be for it.

## Records

[Page records](wal.md#page-records) of resource manager 1. An allocation is in the same group as the records that
initialise the new pages, and comes first in it: the counters, then for each mapping page its `init` if it is new
and its entries, a parent before its new children; then the records of the operation. Redo relies on this order
(P1-A22, broad review B1): the counters open a window from the old next slot to the new one, every entry gives a
slot of that window to one page, and a page that starts from empty must be at the slot that an entry of its group
gave it.

| `kind` | Page | Body | Change |
| --- | --- | --- | --- |
| 1 | space | next page ID (8), next slot (8) | sets both; neither may fall |
| 2 | mapping | none | the empty page becomes a mapping page without entries |
| 3 | mapping | index (2), count (2), slot (4) | *count* ≥ 1 entries from *index* on, not allocated so far, get consecutive slots from *slot* on |

Example: the body `f8 03 02 00 fe ff ff ff` maps the entries 1,016 and 1,017 to the last two slots.

## In a new database

Creation writes slots 0 to 2 and syncs them before the manifest exists. Space page and root have `page_lsn` 0, so
their first change carries an image like that of any other page. A database without them is damaged.

The file is at least as long as the next slot at every moment at which the log mentions that slot, also after a power
loss: it grows and is synced first.
