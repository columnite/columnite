# S4 second follow-up, lens B, at 0ce279b

# S4 second follow-up, WAL format and reader, lens B, commit 0ce279b

## Verdict: **approve with findings**

There is no blocking defect. N1 to N6 are closed. The N7 rewording introduced one false sentence in the specification (R1), which is harmless to the reader.

## N1 to N7

- **N1 closed.** R now lies between groups, and a filler may start there. This matches P1-D6. `s4_a_filler_at_redo` covers it.
- **N2 closed.** Flag bit 1 is refused at any length (`record.rs:355`). The raising rule now covers other resource managers, kinds and bodies, and the format changes only at a segment start. Recovery's duty to refuse unknown resource managers is recorded in P1-A15.
- **N3 closed.** Non-normal R and M give `BadAnchor`.
- **N4 closed.** The manifest's cluster ID, segment size and timeline are named as inputs, and timeline 0 is recorded as the decoder's duty.
- **N5 closed.** R's own segment must exist.
- **N6 closed.** The memory cost is documented.
- **N7 partly closed.** The "nothing is written" wording is fixed, but see R1. `s4_open_record_in_the_last_32_bytes` is unchanged, and other tests guard the 32-byte rule.

## New findings

**R1 (low): `wal.md:30` is false.** It says the unused bytes are "zero since the segment was created".
- **Scenario:** run 1 writes a record up to the segment's last byte. A crash tears the start of its block, but the tail survives. Run 2 opens there and ends 24 bytes before the segment's end.
- **Result:** the gap still holds run 1's bytes. I reproduced this with `testlog`: 24 bytes of `7`, not zero. The log still reads correctly, because readers ignore the gap.
- **Fix:** write "may hold bytes of an earlier run; ignored by readers", or require the writer to zero them. Otherwise a checker or a 3b assertion could trust the sentence and refuse a healthy log.

**R2 (trivial, Phase 7): `wal.md:165-166` against the header table.** "Every segment header must match" the manifest's timeline, but the table says the timeline changes at a segment boundary. After a promotion, segments from R on could be on the old timeline. Add "until Phase 7 defines promotion".

I found no other contradiction in the new text or code.

## Evidence

- **Independent writer and reader.** I updated my reader for the two new rules: bit 1 is corruption, and R's segment must exist. It then agreed with the scanner over 24,000 openings and 215,976 damaged logs (83,293 accepted, 132,683 refused, 38 redo positions at a filler).
- **Earlier failing tests.** The N2 and N3 tests now pass unchanged. The N5 test passes with the updated reader.
- **Multi-loss simulation.** The `must` condition agrees with the specification: a later batch has an intact record, or a byte from R to M changed. I ran 10,000 seeds in release mode: 185,036 multi-block losses, 77,192 of which had to be reported, and no failure. The default fell from 500 to 200 seeds, which still reaches the 32-byte case, but only 3 times.
- **Mutations, all exit 101:**
  - no look-ahead: `many_crashes_in_sequence` fails (in the single-loss probe, not the new multi-loss check)
  - no normal-position check: `anchor_must_name_a_record` fails
  - bit 1 accepted: `record_layout`, `rules_for_intact_records`, `round_trip` and my comparison fail
- **Existing suites.** All existing `columnite-wal` and `columnitectl` tests pass.

## Limits

- I ran on macOS only. I did not run Docker, the fuzz target or the full 100,000 seeds.
- I did not isolate a mutation that only the multi-loss check catches.
- I did not read the review reports or commit messages.
- The checkout is clean at 0ce279b.
