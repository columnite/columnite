# Index keys

Status: implemented in `columnite_types::key`, used by the indexes of tables. Independent review pending (ADR 0021).
Design: P1-D9 and P1-D11 of [`05-phase-1-decisions.md`](../design/05-phase-1-decisions.md).

The encoding of a key compares byte by byte (`memcmp`, the shorter one first) as the key does in SQL. It is the
encodings of its columns, one after the other. Equal keys have equal bytes, and a decoder refuses any other
encoding of a value.

## A column

| First byte | Meaning |
| --- | --- |
| `01` | a value follows |
| `02` | null; nothing follows |

| Type | Value, big-endian |
| --- | --- |
| boolean | 1 byte: `00` or `01` |
| smallint, integer, bigint | 2, 4 or 8 bytes, the sign bit flipped |
| date | 4 bytes like integer: days since 2000-01-01 |
| timestamp, with or without time zone | 8 bytes like bigint: microseconds since 2000-01-01 00:00 (UTC) |
| real, double precision | the 4 or 8 bytes of IEEE 754: all bits flipped if negative, otherwise the sign bit |
| text, bytea | the bytes, each `00` followed by `FF`; at the end `00 00`. Text is UTF-8, in the order of its bytes |
| uuid | 16 bytes |

- Minus zero is encoded as zero, and every NaN as the one with the bits `7FC00000` or `7FF8000000000000`, which
  sorts above infinity. Decoding does not bring back the difference.
- The smallest and largest date and timestamp are minus and plus infinity.
- **Descending columns** have every byte flipped, the first one included. Nulls are last in ascending and first
  in descending columns, as in Postgres. There is no `NULLS FIRST` or `NULLS LAST` against that.

No encoding of a column is the beginning of another one. So a later column never changes the order of an earlier
one, and the first columns of a key are a prefix to search for.

## The row ID

Entries of an index end with the row ID, 8 bytes, big-endian, not flipped.

## Examples

| Value | Bytes |
| --- | --- |
| smallint −2 | `01 7FFE` |
| bigint 258 | `01 8000000000000102` |
| real 1.0, −1.0 | `01 BF800000`, `01 407FFFFF` |
| text `a`, zero byte, `b` | `01 61 00FF 62 0000` |
| text `a`, descending | `FE 9E FFFF` |
| null, ascending and descending | `02`, `FD` |
