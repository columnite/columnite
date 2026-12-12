# S4 follow-up review, lens B: WAL format and reader at f472cfe

# S4 follow-up, WAL format and reader, lens B, commit f472cfe

## 1. Verdict: **approve with findings**

I found no defect in the brief's blocking class. F1, F2, F3, F4, F5, F7 and F8 are closed. F6 is closed except for a harmless remainder (N3).

A writer and a reader that I wrote from `wal.md`, before opening the code, agree with `LogScanner`. That held over 24,000 openings after crashes and about 216,000 damaged logs. The four follow-ups that matter (N1 to N4) are gaps in the specification or the design notes. N1 and N2 should be settled before step 3b and step 4 build on them.

### Status of F1 to F8

| | Status | Evidence |
|---|---|---|
| F1 | closed | `is_unsupported` is only `UnknownFormat` (`segment.rs:318`). A foreign size, a truncated file or a short header gives XX001. Format 2 of any length, with any other fields, gives 0A000. The order in `wal.md` now equals `decode`/`verify` (`segment.rs:214-283`). |
| F2 | closed | With the 32-byte rule (`segment.rs:30,117`) an open record fits at every normal position. Padding after it is specified in step 7. |
| F3 | closed | `txn` and `prev` have their own rows. `space` ≠ 0, unknown flags and bit 1 with `len` < 40 are corruption in both text and code (`record.rs:349-361`). See N2 for `len` ≥ 40. |
| F4 | closed | Claims are normalized at `scan.rs:242`. The raw comparison in `decode_claiming_above` is equivalent, because `end` is normal and so never lies in the gap. |
| F5 | closed | Segment 0 is refused in `segment_start` (`segment.rs:92`) and `parse_file_name` (`:140`). Timeline 0 is judged below and in N4. |
| F6 | closed, with a remainder | Unaligned positions, R ≥ M and positions below segment 1 are refused, except inside the gap (N3). No wrong result is possible any more. |
| F7 | closed | The proof is the record with the highest claim (`scan.rs:242-245`). |
| F8 | closed | `tools/columnitectl/src/wal.rs:28-31` now states O(file · record). |

### The two deliberate deviations

- **Check order: right.** The new order is better than the old one. Magic, checksum and format are exactly the frozen fields, so a later format may change the length, the size and the padding and is still reported as 0A000. I tested this with a 5,000-byte format 2 file with garbage in every other field.
- **Timeline 0 left to the manifest decoder: acceptable, but not written down.** The scanner only needs equality with the expected timeline (`verify`), so a 0 cannot be mistaken for another log. However, no document records the obligation (N4).

### Judgement of what is new

- **32-byte rule: right and consistent.** The limit is the same in the text, the code, `testlog` and `crashsim`. It composes with the 4 KiB padding rule: where 24 bytes or fewer remain before a segment's end, nothing needs padding.
- **C in the manifest: sound.** Each `crc` covers the `prev_crc` before it, so C verifies the chain from R to M. The text defines C unambiguously (the record's own CRC, M normalized, C = 0 only if R = M). A C that happens to be 0 is harmless, because R < M marks it as a real checkpoint.
- **The rule for raising the format number: right in principle, incomplete** (N2).

## 2. Findings

**N1 (medium, specification against design; fix before 3b): R need not be "the start of a group".**
- `wal.md:155` says R is the start of a group and "anything else is a corrupt manifest". P1-D6 (`05-phase-1-decisions.md:250`) defines R as "the WAL insert position now".
- Those differ whenever the next thing appended is a filler. That happens if the flusher pads the batch after R was taken, or if the next record does not fit in the segment.
- My simulated checkpoints hit this 15 times in 1,500 seeds. `LogScanner` accepts it correctly, but an independent opener that enforces the sentence would refuse a healthy database. An opener that does not enforce it contradicts the specification.
- The scanner also cannot detect an R in the middle of a group. It would then report a partial group.
- Fix: write "R is a position between groups: the start of a group or of a filler between groups", and say that a reader cannot check it.

**N2 (medium, compatibility): the format-raising rule leaves cases open.** (`wal.md:85-91`)
- *Other resource managers.* It covers only new kinds of `rm` 0. A new resource manager, a new kind of `rm` ≠ 0 or a changed body layout is just as unreplayable for an older release. The scanner accepts any `rm` ≠ 0 (`record.rs:361`). Nothing says whether that raises the format or who must refuse it.
- *Where the format may change.* The header is fixed per segment, yet the text does not say that the format changes only at a segment boundary, as it does for the timeline. Nor does it say what an upgrading release does with a format 1 segment that holds E, or with intact format 1 segments left after E.
- *Flag bit 1 with `len` ≥ 40.* "No release that writes format 1 sets flag bit 1" is stated, but a reader is not told what to do with such a record. The code accepts it and reports it to the visitor (test `lensb_reserved_transaction_flag_in_format_1`). Under the rule's own aim it should be refused in format 1.
- Fix: one sentence for each case. Refuse bit 1 in `Record::check`, as is already done for `space`.

**N3 (low, remainder of F6): positions are normalized before they are checked.** (`scan.rs:102-110`)
- R = start of segment 1 minus 1, 5, 8 or 24 bytes is accepted, although it is below segment 1 and in two of the cases is not a multiple of 8. This contradicts `wal.md:153-155` and the function's own `# Errors` text.
- The result is the correct one for the normalized position, so this is not blocking.
- The existing test avoids the case by using `start - 40`.
- Fix: also refuse when `anchor.redo != redo || anchor.end != end`. I tried it and my test passes. `other_geometries` and `a_batch_that_ends_just_before_a_segment_end` pass such positions on purpose and would have to change.

**N4 (low): the expected timeline has no specified source.**
- The code says the log's identity comes "from the manifest" (`scan.rs`, `LogScanner::new`).
- The manifest field list in P1-D5 has no timeline, and the inputs under "Opening" name neither the timeline nor the cluster ID nor S. "Timeline ≥ 1" appears nowhere as a duty of the manifest decoder, while the duty for M does (`:452`).
- Fix: add all three to the input list and record the check in P1-A15 next to the one for M.

**N5 (low): a new database whose first segment is missing.**
- Step 3 says to stop "at a segment that does not exist". With R = M, a literal reader therefore returns an empty, healthy log. The code returns `MissingSegment(1)` (`scan.rs:302`).
- The code is right, because P1-D5 creates segment 1 before the manifest.
- Fix: state in `wal.md` that R's own segment must exist.

**N6 (low): memory for an incomplete group is unbounded.**
- `scan.rs:259` copies every record of a group until it ends. A hostile log, or a defective writer that never sets bit 0, makes the scanner buffer the whole log. The specification gives no largest group.
- Fix: document the memory cost next to the time cost, or bound it once step 8 fixes the largest group.

**N7 (trivial):**
- `s4_open_record_in_the_last_32_bytes` still passes with `MIN_ROOM` set back to 24. The rule is guarded by `many_crashes_in_sequence` and by the unit tests for positions, not by that test.
- `wal.md:30` says the unused bytes are "written as zero", while `:137` says "nothing is written". Say which bytes of the last block are zeroed.

## 3. Answers

- Q1: **yes** — headers are byte-identical with my writer's, every record field was read back correctly, and the published vector was reproduced from the text (`segment.rs:195`, `record.rs:148-200`).
- Q2: **no panic, overflow or endless loop found.** `framed` bounds lengths (`record.rs:375`), `normalize` saturates and the loops advance by at least 8. Worst-case time is as documented: 394 ms measured for 1 MiB, against a documented 0.4 s. Memory: N6.
- Q3: **yes** — tested with lost 512-byte sectors and lost segment tails; trace `scan.rs:189-226, 273-318`.
- Q4: **yes** — up to six runs in sequence, including torn open records.
- Q5: **yes** — the look-ahead tries every position (`scan.rs:281`). I found no unnamed undetected case.
- Q6: **yes** — `scan.rs:102,198,219,242,274` all use `normalize`. N3 concerns input validation only.
- Q7: **yes** — `scan.rs:248-270`. My reader reported the same records in every comparison.
- Q8: **yes** — `end` and `prev_crc` were identical to my reader's, and `durable` was never above what my reader derived (`scan.rs:276,318`).
- Q9: **yes** — `segment.rs:214-283,318`, `scan.rs:162-185`.
- Q10: **yes for format 1, with one contradiction** — I wrote a working writer and reader without the code, and the vector follows from the text. The exceptions are N1, N2, N4 and N5.
- Q11: **yes** — I found no sequence that follows the rules and loses an acknowledged group or makes `LogScanner` refuse a healthy log. N1 is about a reader that enforces the R rule.

## 4. Tests

Full source as an applicable diff (473 lines, checked with `git apply --check` on f472cfe):
`/private/tmp/claude-501/s/926675888846/scratchpad/lensb/lensb-tests.diff`
It adds `crates/wal/src/indep.rs` (writer and reader from the specification, with their own CRC32C), `crates/wal/src/lensb_tests.rs` and two `mod` lines.

**Passing on the unchanged code** (`test result: ok. 4 passed; 0 failed`, exit 0):

| Test | Tries | Mutation, then result (exit 101) |
|---|---|---|
| `lensb_independent_writer_and_reader` | runs, crashes, checkpoints, damage, resealed fields; both readers compared | `MIN_ROOM` = 24: `seed 22 run 2 hurt` FAILED. No `crc` check at M: `spec reader Err("before M"), scanner Ok(..)` FAILED. `Ok(Some(offset))` changed to `Ok(None)`: `spec reader Err("claim after"), scanner Ok(..)` FAILED |
| `lensb_bytes_and_vector` | header bytes, published vector | timeline written big-endian: FAILED |
| `lensb_later_format_is_unsupported` | 0A000 against XX001 | `SegmentSize` counted as unsupported: FAILED (so did `s4_foreign_segment_of_another_size`) |
| `lensb_worst_case_time` | time, positions near 2^64 | measurement only, no mutation; not proof of absence |

The largest run was 4,000 seeds: `24000 openings, 117 at 32..64 bytes before a segment's end, damaged: 83446 accepted, 132530 refused; 38 redo LSNs at a filler ... ok`. "Accepted" means that both readers accepted the log with the same result, for example after damage in the last batch.

My reader differed from the scanner once, on a resealed claim inside the gap. It had not normalized the claim. I corrected my reader, not the code.

**Failing on the unchanged code** (exit 101, the findings):
- `lensb_manifest_positions_are_checked_before_normalizing` (N3): `accepted redo LSNs below segment 1 (bytes below): [(8, ..), (24, ..), (5, ..), (1, ..)]`. Passes with the suggested fix.
- `lensb_reserved_transaction_flag_in_format_1` (N2): `accepted: Ok((LogEnd { end: Lsn(131072), .. }, [126976, 127008]))`. Passes when `check` refuses bit 1.
- `lensb_new_database_without_segments` (N5): `spec Ok(End { e: 126976, .. }) scanner Err(MissingSegment(1))`.

**The authors' regression tests, mutated:**
- Claim not normalized: `s4_claims_are_normalized` FAILED.
- Proof set to the log's end: `s4_lost_names_the_proving_record` FAILED.
- No `crc` check at M: all three `s4_lost_write_*` FAILED.

The existing suite without my tests passes: 43 passed and 1 ignored in `columnite-wal`, and every `columnitectl` test binary passed.

## 5. Limits

- The writer, the opener and the manifest do not exist yet, so steps 1, 6 and 7 of Opening were reviewed only as text. My simulation does not model a page cache that differs from the disk after a failed fsync. I read that part of `crashsim` but did not test it independently.
- I ran on macOS only: no Docker or Linux run, no fuzz target and not the ignored 100,000-seed test. I read the fuzz target but did not compile it.
- My logs use 128 KiB segments. The 64 MiB size was checked only through the test vector.
- Rule 1: I did not read `docs/review/reports/`, `docs/review/audits/` or commit messages. The only diff I read was the one allowed. I wrote `indep.rs` from `wal.md` before opening the code.
- All changes are reverted. The checkout is clean at f472cfe, and nothing was committed or pushed.
