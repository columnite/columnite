# Page mapping and free pages

Where every page of `pages/main.db` is. Which of them are free. Decisions: P1-A20 in
`docs/design/05-phase-1-decisions.md`, P2-A10 in `docs/design/06-phase-2-decisions.md`.
Code: `columnite_buffer::mapping`. All numbers are little-endian. All three kinds of pages have the common
[page header](page.md) with owner 0, flags and free 0; the count is 0 but for list pages.

```mermaid
flowchart TD
    SP["slot 1: space page<br/>next page ID, next slot"]
    R["slot 2: root, level 3"] --> M["level 2"] --> L["level 1: leaf"] --> P["page"]
```

## Space page (type 2, format 2)

Page ID 2^63, always in slot 1.

| Offset | Size | Field |
| --- | --- | --- |
| 32 | 8 | the first page ID that was never used, 1 to 1,018³ |
| 40 | 8 | the first slot that was never used, 3 to 2^32 |
| 48 | 8 | page ID of the first list page; 0 if no page is free |
| 56 | 16,264 | zero |

## Mapping page (type 1, format 1)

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

## List page (type 8, format 1)

A page that is given back keeps its ID, its slot and its entry in the mapping. The list of free pages names all of them. Its own pages are
free pages too, with ordinary IDs; nothing is written to the others, and what they hold means nothing.

| Offset | Size | Field |
| --- | --- | --- |
| 28 | 2 | *count* (header), at most 2,000 |
| 32 | 8 | page ID of the next list page; 0 in the last one |
| 40 | 8 | number of free pages behind this one: the list pages that follow, and the IDs on them; 0 only in the last one |
| 48 | 8 × *count* | page IDs of free pages, in no order |
| 48 + 8 × *count* | to 16,320 | zero |

Every free page is named once: as a list page or on one. No free page is the system root or a page of the mapping. All list pages but the
first are full, or at least have 64 IDs, as many as an operation can allocate.

## Records

[Page records](wal.md#page-records) of resource manager 1. An allocation is in the same group as the records that
initialise the new pages, and comes first in it: the counters, then for each mapping page its `init` if it is new
and its entries, a parent before its new children; then the records of the operation. Redo relies on this order
(P1-A22, broad review B1): the counters open a window from the old next slot to the new one, every entry gives a
slot of that window to one page, and a page that starts from empty must be at the slot that an entry of its group
gave it, or have been free.

| `kind` | Page | Body | Change |
| --- | --- | --- | --- |
| 1 | space | next page ID (8), next slot (8) | sets both. The ID must rise, and the slot by at least as much |
| 2 | mapping | none | the empty page becomes a mapping page without entries |
| 3 | mapping | index (2), count (2), slot (4) | *count* ≥ 1 entries from *index* on, not allocated so far, get consecutive slots from *slot* on |
| 4 | list | *n* ≥ 1 page IDs (8 each) | these IDs, the last ones on the page in this order, go; their bytes become zero |
| 5 | space | next list page or 0 (8), page IDs (8 each) | the next list page is the first one now. The IDs are all that were on the one before |
| 6 | space | page ID (8) | this page is the first list page now |
| 7 | list, from empty | next list page or 0 (8), number of free pages behind it (8) | the empty page becomes a list page without IDs |
| 8 | list | *n* ≥ 1 page IDs (8 each) | these IDs are added behind the others |

A group either allocates or gives back. An allocation takes free pages first (5, then 4), and only when none is left does it advance the counters. A group
that gives pages back has 8 for the first list page as far as there is room, then 6, 7 and 8 for a new one. The records of the list come
before the counters.

Redo lets a page that exists start from empty once in a group, if a record before it in the group has made it free to do so: 4 all its IDs,
5 the list page that was the first one and all its IDs, 6 its page (for 7). The slot in that record must be the page's own.

Example: the body `f8 03 02 00 fe ff ff ff` maps the entries 1,016 and 1,017 to the last two slots.

## In a new database

Creation writes slots 0 to 2 and syncs them before the manifest exists. Space page and root have `page_lsn` 0, so
their first change carries an image like that of any other page. A database without them is damaged.

The file is at least as long as the next slot at every moment at which the log mentions that slot, also after a power
loss: it grows and is synced first.
