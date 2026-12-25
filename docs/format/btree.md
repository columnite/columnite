# B+tree nodes, format 1

Pages of type 3 (inner node) and 4 (leaf). Decision: P1-A21 in `docs/design/05-phase-1-decisions.md`.
Code: `columnite_btree::node`. All numbers are little-endian; keys are compared as bytes.

```mermaid
flowchart TD
    R["root, level 2<br/>its page ID never changes"] --> A["level 1"] & B["level 1"]
    A -- sibling --> B
    A --> L1["leaf"] & L2["leaf"]
    B --> L3["leaf"]
    L1 -- sibling --> L2 -- sibling --> L3
```

## Page

In the common [page header](page.md): the owner is the table or index, flags are 0, *count* is the number of entries, *free* the
start of the heap.

| Offset | Size | Field |
| --- | --- | --- |
| 32 | 8 | page ID of the right sibling; 0 in the last node of a level |
| 40 | 2 | level; 0 in leaves and only there; at most 63 |
| 42 | 2 | unused bytes inside the heap |
| 44 | 4 | low fence: offset (2) and length (2) |
| 48 | 4 | high fence: offset (2) and length (2) |
| 52 | 12 | zero |
| 64 | 2 × *count* | offsets of the entries, in the order of their keys |
| *free* | to 16,320 | heap: fences and entries, in any order |

- The low fence is the smallest key that may be in the node, and is empty in the first one of a level. The high fence is the smallest key
  that is too great, and equals the low fence of the sibling. Without a sibling there is none. An empty fence has offset 0.
- A dead tree is given back from its right end ([system.md](system.md)). Until it is gone, the last node of a level may
  have a sibling, which is not part of the tree any more, and a high fence, and an inner node may have a single child.
- An entry is key length (2), value length (2), key, value. Keys are strictly ascending and at most 2,040 bytes
  long; key and value together at most 2,048.
- In an inner node the value is the page ID (8) of a child one level below. The key is the child's low fence, and the first one is the
  node's own. The tree's root has no fences.
- The bytes between the offsets and the heap are zero. Unused bytes in the heap (garbage) may hold anything: a removal leaves its
  entry there. The lengths of fences and entries and the garbage add up to the length of the heap.

## Records

[Page records](wal.md#page-records) of resource manager 2. Up to 7 zero bytes of padding may follow.

| `kind` | Body | Change |
| --- | --- | --- |
| 1 | owner (4), level (2), count (2), sibling (8), length of the low (2) and the high fence (2), zero (4), low fence, high fence, entries | the page becomes this node: a new page, or the root when it is split |
| 2 | index (2), zero (2), entry | a new entry at this index. If the free bytes are not in one piece, the heap is laid out again first |
| 3 | index (2), zero (6) | the entry goes; its bytes stay as garbage. Not the first one of an inner node; of inner nodes only the last one goes, when a [dead tree](system.md) is given back |
| 4 | count (2), length of the fence (2), zero (4), sibling (8), high fence | only the first entries stay; the fence is the key of the first one that goes |

Laying out means: low fence, high fence and the entries in order, from 16,320 downwards; everything else zero.

A split is one group: kind 1 for the new right node, 4 for the left one, 2 for the parent. If the root is split: kind 1 for two new children,
then for the root.

Example: a leaf of index 5 with the fences `a` and `c`, sibling 77 and the entry `b` → `xyz` has *count* 1, *free* `0x3FB6`, at 44 the bytes
`bf 3f 01 00 be 3f 01 00`, at 64 `b6 3f`, and at `0x3FB6` the bytes `01 00 03 00 62 78 79 7a 63 61`.
