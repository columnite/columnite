# Review brief: Phase 1 step 9, `columnite-types` and the key encoding

Step 9 of the order of work in `docs/design/05-phase-1-decisions.md` adds the SQL types of Phase 1,
the value type `Datum`, and the order-preserving encoding of index keys. Keys are compared with
`memcmp`, so the encoding must sort exactly as SQL does, and every value must have exactly one
encoding: an index stores these bytes for ever, and uniqueness is a byte comparison. The step does
not touch storage, but step 10 builds every index entry from it. P1-D9 governs, and P1-D11 for the
row ID that ends an index entry. Reviewers get the [prompt](../s4-review-prompt.md) with this brief
and one lens below.

## Scope

- Design: `docs/design/05-phase-1-decisions.md`, P1-D9; P1-D11, the sentence on index keys
  (`encode(key) || RowId`).
- Specification: `docs/format/key.md`.
- Code: `crates/types/src/datum.rs` (`DataType`, `Datum`, `sql_cmp`), `crates/types/src/key.rs`
  (`encode`, `encode_value`, `order_f32`, `order_f64`, `escape`, `decode`, `Reader`,
  `encode_row_id`, `decode_row_id`).
- Tests: `crates/types/src/key/tests.rs` (golden bytes, damaged keys, three property tests) and the
  `tests` module of `datum.rs`.
- Used, read only for context: `Schema::key` in `crates/storage/src/table.rs`, which encodes the
  keys of an index; `World::key` in `testing/sim/src/table.rs`, which encodes them again for the
  model.

`key.md` still says "not used yet"; step 10 now uses the encoding. Out of scope: how a page of rows
stores values (`columnite-hot`, step 10); how indexes use keys and check uniqueness (step 10);
`numeric` and vectors (Phase 2).

## Questions

1. Does `memcmp` of two encodings order them as `Datum::sql_cmp` orders the values, for every type,
   for keys of several columns, mixed ascending and descending? Think of text of different lengths
   with and without zero bytes, a value that is a prefix of another, and an empty text against a
   null.
2. Is no encoding of a column a prefix of the encoding of another value of the same column, in both
   directions? `Table::conflict` relies on it: it treats an entry that starts with the encoded key as
   the same key. Can a key of one column ever be a prefix of a key with a longer first column?
3. Does every value have exactly one encoding, and does `decode` refuse every other byte string?
   Check the null marker, a boolean byte other than 0 and 1, an escape byte other than `FF` after a
   zero, a missing terminator, invalid UTF-8 in text, and every non-canonical float: `-0.0`, NaNs
   with a payload or a sign, in both directions.
4. Is the encoding stable across Rust versions and platforms? `order_f32` and `order_f64`
   canonicalise NaN to `f32::NAN.abs()` and `f64::NAN.abs()`, whose bit patterns the Rust
   documentation does not guarantee. `key.md` names `7FC00000` and `7FF8000000000000`. The golden
   test pins the `double precision` NaN but not the `real` one. If the constant changed, would
   existing keys decode as damaged, and would a new NaN sort as a different key than an old one?
5. Are nulls and descending columns as specified: nulls last ascending, first descending, the null
   marker flipped too, as in Postgres? Is `sql_cmp` right that all NaNs are equal and above
   infinity, and that `-0.0` equals `0.0`, so that a unique index refuses `-0.0` after `0.0`?
6. Do date and timestamp follow Postgres: days and microseconds since 2000-01-01, and the smallest
   and largest values meaning minus and plus infinity? Is `timestamptz` compared as UTC
   microseconds, and is `uuid` compared bytewise?
7. Does `decode` of descending text and bytes work for every input: a zero byte (`FF` flipped) at
   the very end, an escaped zero followed by the terminator, a key that ends in the middle of a
   column? Does `unescape` stay linear in the length of the key, or can a crafted key make it
   quadratic or allocate without bound?
8. Does `encode` change nothing on error, as its documentation says? It checks types first, then
   writes. Is a prefix (fewer values than columns) accepted on purpose, and is there a caller that
   could pass a prefix by mistake and store it as a full key?
9. Errors: `KeyError::Corrupt` maps to `XX001`, the others to `XX000`. The text names a column but
   no page or index. Is the caller expected to add those, and does any caller do so? Is `XX000`
   right for a value of the wrong type that reaches `encode`, or can a user cause it?
10. Do the property tests prove what they claim? `two_keys` draws columns and values; check that it
    reaches zero bytes inside text, NaNs of every kind, both zeros, the infinities of date and
    timestamp, nulls in every position, and keys that share a long prefix. Could a deliberate bug in
    `escape` or in the descending flip pass all of them?

**Blocking:** a "no" to 1, 2 or the first question of 3; any byte string other than the canonical
encoding that `decode` accepts; a "no" to the first question of 4 that the code does not pin with
explicit bits; a quadratic or unbounded case in 7; for 10, a deliberate bug of 1 to 3 that all tests
pass.

## How to try to break it

- Tests go in `crates/types/src/key/tests.rs` (see `two_keys`, `compare` and the `proptest!` block
  with 4,000 cases).
- Commands: `cargo test -p columnite-types` (10 tests with the doctest, about 3 seconds). The
  number of cases is fixed in the test file (`with_cases(4000)`), so the `PROPTEST_CASES`
  variable does not raise it; change the number locally for a longer run. Linux:
  `sh docker/test.sh cargo nextest run -p columnite-types`.
- Ideas:
  - A deliberate bug: in `escape`, write a zero byte as `00 01` instead of `00 FF`, or in `encode`
    flip all bytes of a descending column but the first. Some test should fail; if none does, that
    is a finding for question 10.
  - An exhaustive test over all 2^32 bit patterns of `real` (a few minutes in release): encode,
    compare with the neighbour, decode, and check that only the canonical patterns decode.
  - Your own model of the encoding in another language, compared on random keys of three columns
    with mixed directions.
  - Decode every byte string of up to 6 bytes for a descending `text` column and check that each
    accepted one re-encodes to itself.
  - Encode `f32::from_bits(0x7FC0_0001)`, `-f32::NAN` and `f32::NAN` and compare the bytes with
    `key.md`.

## Lenses

**Lens A, correctness of the format.** Questions 1 to 7: order, prefix freedom, one encoding per
value, stability across builds, Postgres semantics, decoding of every input.

**Lens B, tests, errors, interface, security and performance.** Questions 3, 4, 7 to 10: malformed
input, linear decoding, the error interface, misuse by callers, and what the property tests miss.
