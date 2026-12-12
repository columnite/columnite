# S4 follow-up review 2: page file format, lens A, fixes in 212e921

Second follow-up by the same Claude Opus 5.5 reviewer session (agent, own checkout). Saved unchanged.

Reviewed in checkout e0439ef. The code and `docs/format` there are identical to 212e921.

## Verdict: **approve with findings**

All six of my earlier findings are resolved, and I found no blocking defect. There are two new low-severity findings, both in newly added text or code. One of them comes with a test that fails on the unchanged code.

## Earlier findings

| Finding | State | Evidence |
| --- | --- | --- |
| F1: burst across the checksum field | Resolved; the new wording needs one more word (N1) | `page.md` "Damage in place" |
| F2: `+a` accepted as hexadecimal | Resolved | Restoring the old check makes `cluster_id_takes_only_hex_digits` fail |
| F3: empty slot with an unusable slot 0 | Resolved for a damaged slot 0; see N2 for a newer one | Disabling the all-zero test makes `empty_slot_is_never_written_without_a_codec` fail |
| F4: slot 0 ignores `--cluster-id` | Resolved | Disabling the comparison makes `slot_zero_is_compared_with_the_given_cluster_id` fail |
| F5: identity limits missing | Resolved | `page.md` now says the opener refuses a cluster ID that differs from the manifest's, and lists diverged copies under "What no checksum catches" |
| F6: documentation, `seal` length | Resolved | `cargo doc` gives no warning for the two crates; removing the assertion makes `a_partial_page_is_not_sealed` fail. The ADR 0019 citation stays; I did not check that ADR again. |

## New findings

**N1 (low, specification): the new burst guarantee is true only for one bit order, which `page.md` does not state.**
- **Where:** `docs/format/page.md`, "Damage in place": "every burst of at most 32 bits within bytes 4..16384" is detected.
- **Cause:** this holds when bits are numbered from the least significant bit of each byte, the order the reflected CRC uses. My own suggested wording for F1 left this out too.
- **Scenario:** with the most significant bit first, XOR with `01 03 83 6B F2` or `62 95 E3 FD 80` also spans exactly 32 bits. Both pass `verify` at every body offset I tried (32, 1000 and 16379). They are multiples of the CRC polynomial, so they pass on any page.
- **Evidence:** `a3_body_bursts_depend_on_the_bit_order`. It passes, which demonstrates the escape.
- **Not affected:** the wrong-slot guarantee. Slot differences lie within four bytes and were proved by rank.
- **Fix:** add "(bits numbered from the least significant bit of each byte)". Or promise only "any damage confined to 4 consecutive bytes", which holds in either order.

**N2 (low, tool): an all-zero slot of a newer file is judged by this release's rules without a mention of the format.**
- **Where:** `tools/columnitectl/src/lib.rs:224-228`.
- **Cause:** the all-zero shortcut returns before the codec's "unknown page file format" reason is printed.
- **Scenario:** slot 0 is intact with format 2, and the user runs `dump-page f 1`. The output is only `status: page was never written (all zero)`. A newer format may use another page size, so this range may not be a slot at all. `lib.rs:372-373` says this release's rules "say nothing about its pages".
- **Evidence:** `a3_empty_slot_of_a_newer_file_names_the_format` **fails on the unchanged code**.
- **Fix:** when the codec is `Err`, print its reason on an extra line before the never-written status.

**Observation, no change required:** with `--cluster-id`, a slot 0 that is damaged or belongs to another database is no longer mentioned, although the tool now reads it. The page verdict is still correct for the ID given. A line such as `note: file header unusable (…)` would help, above all when the damaged header belonged to a newer file. The help text also still says only that `--cluster-id` replaces the header's ID. It does not mention the newer-format exception or the comparison for slot 0.

## Checks of the other new text

- **"Every error of one or two bits is detected":** true. The syndrome test covers all 131,072 bits.
- **"Escapes with probability 2^-32" for bursts crossing byte 4:** true for bursts of at most 32 bits, least significant bit first. I counted them exactly by linear algebra: 10 of 64,424,509,441 escape, about 2^-32.6. That is before the type and format checks, which reject some of the ten.
- **Format-raise rule** (new slot 0 durable first, and a torn rewrite must be recoverable) and **the checksum rule belonging to the file format:** both agree with the frozen fields. How a torn rewrite is recovered is explicitly left to the first such format.
- **P1-D2 on `0A000`:** now agrees with `page.md` and with `PageError::sqlstate`.

## Changed answers

- **Q9: still yes, with a different trace.** With `--cluster-id`, the tool now also reads slot 0 (`lib.rs:365`), which the brief allows. I tested 7 states of slot 0 × 5 states of the page × 3 ID options. `ok` appears only for an intact page sealed for the ID in force, in a file that is not newer. N2 is an incomplete diagnosis, not damage reported as valid.
- **Q10: yes**, reading "burst" in the CRC's own bit order. With the most significant bit first, the new body-burst sentence is false (N1). The test vector and the slot and database guarantees are unchanged.
- All other answers are unchanged.

## Test evidence

- **Baseline:** `cargo test -p columnite-buffer -p columnitectl`: 35 and 14 unit tests passed, exit 0.
- **With my three tests:** `columnite-buffer` `ok. 36 passed; 0 failed`; `columnitectl` `FAILED. 15 passed; 1 failed` (N2); exit 101. Clippy reported no warnings.

| Mutation | Test that failed | Exit |
| --- | --- | --- |
| Newer header ignored when an ID is given | `a3_ok_only_when_the_page_is_readable_and_intact` | 101 |
| Header's ID wins over the given ID | same | 101 |
| Checksum covers only `page[40..]` | `a3_body_bursts_depend_on_the_bit_order` | 101 |
| Slot 0 ID comparison off | `slot_zero_is_compared_with_the_given_cluster_id` | 101 |
| All-zero test off | `empty_slot_is_never_written_without_a_codec` | 101 |
| `seal` assertion off | `a_partial_page_is_not_sealed` | 101 |
| Old hexadecimal check | `cluster_id_takes_only_hex_digits` | 101 |

The last four mutations were run against the author's tests only, with mine skipped.

All mutations and tests are reverted, the checkout is clean, and nothing was committed. The full test diff is at `/private/tmp/claude-501/s/926675888846/scratchpad/fmt-a2-work/tests3.diff`. The two tests to keep if you fix N1 and N2:

```rust
// crates/buffer/src/page.rs, mod tests
#[test]
fn a3_body_bursts_depend_on_the_bit_order() {
    for (err, passes) in [
        ([0x01u8, 0x03, 0x83, 0x6B, 0xF2], true),
        ([0x62, 0x95, 0xE3, 0xFD, 0x80], true),
        ([0x80, 0xFF, 0xFF, 0xFF, 0x7F], false), // 32 bits, LSB first
    ] {
        for at in [HEADER_SIZE, 1000, PAGE_SIZE - 5] {
            let mut p = sealed(&sample());
            for (b, e) in p[at..].iter_mut().zip(err) {
                *b ^= e;
            }
            let r = codec().verify(SLOT, &p, sample().page_id);
            assert_eq!(r.is_ok(), passes, "{err:x?} at {at}");
        }
    }
}

// tools/columnitectl/src/lib.rs, mod dump_tests
#[test]
fn a3_empty_slot_of_a_newer_file_names_the_format() {
    let mut f = FileHeader { cluster_id: ID }.encode();
    f[8..12].copy_from_slice(&2u32.to_le_bytes());
    let crc = columnite_base::crc32c::crc32c(&f[..32]);
    f[32..36].copy_from_slice(&crc.to_le_bytes());
    f.extend_from_slice(&[0; PAGE_SIZE]);
    let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &f);
    assert!(out.contains("file format 2"), "{out}");
}
```

The second test is shown with its small header helper written inline. The version I ran is in the diff file.

## Limits

- I ran on macOS only, not the Linux Docker command.
- The opener's cluster ID comparison and the format-upgrade procedure are specification text with no code in this diff, so I checked them only for consistency.
- I excluded `docs/review/reports/` and `docs/review/audits/` from the diff command and read no commit messages. Comments in the diff did show me that some tests came from the lens B follow-up.
