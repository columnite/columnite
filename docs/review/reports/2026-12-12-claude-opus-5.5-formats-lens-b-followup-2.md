# S4 follow-up review of the fixes in 212e921, page format, lens B

Second follow-up by the same Claude Opus 5.5 reviewer session (agent, own checkout). Saved unchanged.

Checkout: `review-fmt-b3` at e0439ef. Code, specification and P1 decisions there are identical to 212e921. The diff reviewed is `b573b3b..212e921`, without `docs/review/reports`.

## Verdict

**approve with findings.** There is no blocking defect. All eight of my earlier findings are resolved. The lens A fixes hold up as new code. What remains is four low or nit points, none of which needs another round.

## Earlier findings

| Finding | Status | Evidence |
| --- | --- | --- |
| F1 `--cluster-id` ignored the file format | resolved | Slot 0 is now always read; an intact but unreadable header wins over the given ID (`tools/columnitectl/src/lib.rs:367-376`). The output no longer says `ok` or gives a corruption *status*. |
| F2 raising the format of an existing file | resolved | `page.md:90-92`: the new slot 0 is durable first, and a torn rewrite must be recoverable. The mechanism is left to the first such format, which is acceptable. |
| F3 frozen page header implicit | resolved | `page.md:87-88`. The code agrees: type, then format, then owner. |
| F4 P1-D2 said only `XX001` | resolved | P1-D2 now gives `0A000` and points to `page.md`. |
| F5 rule missing from the code | resolved | Comments on `PageType` and `FILE_FORMAT`, plus a pinning test that my mutation M3 makes fail. |
| F6 empty slot called a bad type | resolved | `lib.rs:224-228`, before the codec is used. |
| F7 signs accepted as hex | resolved | `lib.rs:74-80`. |
| F8 broken link, WAL slot numbers | resolved | `cargo doc` gives 0 warnings; `page.md:25-27`. |

## Findings

**N1 (low): the `dump-page` text is narrower than the code.**
- `page.md:170` says the checksum is not checked when the header "says the file has a newer format". The code also skips it for a format 1 header with another page size, because `is_unsupported` includes `PageSize` (`lib.rs:367`).
- In that case slot *n* was read at *n* × 16384, which is not a page boundary in such a file, yet the tool says "fields shown as in page file format 1".
- **Fix:** write "a newer format or another page size". For a page-size mismatch, print no fields, or say the offset is a guess.

**N2 (low): comparing slot 0 with `--cluster-id` is undocumented.**
- `dump-page FILE 0 --cluster-id X` now reports `file header of another database` (`lib.rs:213`). Neither `page.md`, "Inspecting a file", nor `USAGE` mentions it. `USAGE` also does not mention the newer-format exception.
- **Fix:** one sentence in each.

**N3 (nit): "escapes with probability 2^-32" for a crossing burst is approximate.**
- I computed the rank of all 31 windows of 32 bits that cross from the checksum field into byte 4. Most have rank 32, so every burst there is detected. Ten have rank 31 (one escaping pattern) and two have rank 30 (three escaping patterns).
- The chance for a uniformly random pattern is therefore 0, 2^-32 or 3 × 2^-32, depending on position.
- **Fix:** "about 2^-32". The important part, that there is no guarantee, is true and is demonstrated by `burst_across_the_checksum_field_escapes`.

**N4 (nit): the new `WrongPage` comment drops "lost write".**
- It now says only that the mapping points at the wrong slot (`page.rs:497`). Once slots are reused in a later phase, a lost write can also leave the slot's previous, correctly sealed occupant, which this check catches.
- The same applies to "an older version of the right page" in `page.md`, "What no checksum catches". Both are true for Phase 1, where no slot is freed.

**Other new sentences in `page.md`.**
- **True:** detection of all one- and two-bit errors (existing test, sound method), detection of bursts inside bytes 4..16384 (my exhaustive test), the same for the checksum field alone, and two diverged copies with one cluster ID being indistinguishable.
- **Not testable yet:** the opener's cluster-ID comparison. It agrees with P1-A13.
- **Agreement:** `page.md`, P1-D2, P1-A14 and the code agree on the frozen part and the slot range.

**`seal` assertion.** It now panics unless the buffer is exactly one page. This is documented and tested, and all `columnite-buffer` and `columnitectl` tests pass with it.

## Changed answers

- **Q9: yes, still**, and the reservation is gone. Intact pages of a newer file no longer get a corruption status, and empty slots are recognised without an ID. `dump-page` still reads only the requested slot and slot 0.
  - One remnant: the informational line `header: invalid page type 6` still appears for a newer file, with the caveat about the format on the `status` line.
- **Q10: yes, still**, now including the new burst claim. N3 is about wording only.
- **Q3 and Q7: yes, unchanged.** Panic-freedom refers to verification; `seal` panics by contract.
- All other answers are unchanged.

## Test evidence

Baseline `cargo test -p columnite-base -p columnite-buffer -p columnitectl`: 47, 35 and 14 unit tests plus doctests passed, exit 0.

| Test | Unmutated | Mutation and result |
| --- | --- | --- |
| `b3_every_burst_inside_the_covered_bytes` (all bit offsets, all patterns, by rank) | ok, 4.26 s | M2, `page.rs:313`: `&page[4..]` → `&page[5..]`. `burst at bit 32, left: 24, right: 32`, FAILED, exit 101 |
| `b3_unsupported_header_never_yields_a_page_verdict` (format 2, format 2^32 − 1, page size 8192; types 4 and 6; with and without an ID; then a damaged header) | ok | M1, `lib.rs:374`: `(Err((true, e)), _)` → `(Err((true, e)), None)`. The page was checked with the given ID again; failed, exit 101 |
| the author's `newer_file_with_cluster_id_is_not_interpreted_silently` | ok | M1 also makes it fail, exit 101 |
| the author's `page_types_are_tied_to_the_file_format` | ok | M3, `page.rs:81`: `6 \| 7 => Self::SystemRoot`. `left: (1, [1, 3, 4, 5, 6, 7])`, FAILED, exit 101 |

Both `b3_` tests together, unmutated: exit 0.

```diff
diff --git a/crates/buffer/src/page.rs b/crates/buffer/src/page.rs
index c4f639e..9d93dd8 100644
--- a/crates/buffer/src/page.rs
+++ b/crates/buffer/src/page.rs
@@ -1480,4 +1480,42 @@ mod tests {
             prop_assert_eq!(ok, torn == new || (base == 0 && torn == old));
         }
     }
+
+    /// `page.md`, "Damage in place": every burst of at most 32 bits inside
+    /// bytes 4..16384, at every bit offset. A window's 2^32 - 1 patterns are
+    /// all detected iff its 32 syndromes are linearly independent.
+    #[test]
+    fn b3_every_burst_inside_the_covered_bytes() {
+        fn rank(v: &[u32]) -> usize {
+            let mut lead = [0u32; 32];
+            let mut n = 0;
+            for &x in v {
+                let mut x = x;
+                while x != 0 {
+                    let i = 31 - x.leading_zeros() as usize;
+                    if lead[i] == 0 {
+                        lead[i] = x;
+                        n += 1;
+                        break;
+                    }
+                    x ^= lead[i];
+                }
+            }
+            n
+        }
+        let p = sealed(&sample());
+        let good = codec().checksum(SLOT, &p);
+        let mut syn: Vec<u32> = (0..32).map(|b| 1 << b).collect();
+        let mut q = p.clone();
+        for bit in 32..PAGE_SIZE * 8 {
+            q[bit / 8] ^= 1 << (bit % 8);
+            syn.push(codec().checksum(SLOT, &q) ^ good);
+            q[bit / 8] ^= 1 << (bit % 8);
+        }
+        for at in 32..=PAGE_SIZE * 8 - 32 {
+            assert_eq!(rank(&syn[at..at + 32]), 32, "burst at bit {at}");
+        }
+        let crossing: Vec<usize> = (1..32).map(|at| rank(&syn[at..at + 32])).collect();
+        println!("crossing ranks {crossing:?}");
+    }
 }
diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
index b535631..4ed87c1 100644
--- a/tools/columnitectl/src/lib.rs
+++ b/tools/columnitectl/src/lib.rs
@@ -866,4 +866,31 @@ mod dump_tests {
         let (out, _, _) = exec_bytes(&["dump-page", "f", "0", "--cluster-id", &other], &file());
         assert!(!out.ends_with("status: ok\n"), "{out}");
     }
+
+    /// Any file whose slot 0 is intact but not readable by this release: no
+    /// page verdict, with or without an ID, for pages valid and invalid by the
+    /// rules of format 1. A damaged slot 0 still honours the given ID.
+    #[test]
+    fn b3_unsupported_header_never_yields_a_page_verdict() {
+        let id = "ab".repeat(16);
+        let with = ["dump-page", "f", "1", "--cluster-id", &id];
+        for (at, v) in [(8, 2u32), (8, u32::MAX), (12, 8192)] {
+            for t in [4u8, 6] {
+                let mut f = file();
+                f[at..at + 4].copy_from_slice(&v.to_le_bytes());
+                let crc = columnite_base::crc32c::crc32c(&f[..32]);
+                f[32..36].copy_from_slice(&crc.to_le_bytes());
+                f[PAGE_SIZE + 4] = t;
+                seal(&mut f[PAGE_SIZE..]);
+                for args in [&with[..], &with[..3]] {
+                    let (out, _, _) = exec_bytes(args, &f);
+                    println!("{out}");
+                    assert!(out.contains("status: checksum not checked: "), "{out}");
+                }
+                f[20] ^= 1; // now damaged, so the ID given counts again
+                let (out, _, _) = exec_bytes(&with, &f);
+                assert_eq!(out.ends_with("status: ok\n"), t == 4, "{out}");
+            }
+        }
+    }
 }
```

## Limits

- **macOS only.** I did not run the Linux Docker command, the full `cargo xtask ci` or the coverage gate.
- **Not implemented, so checked only as text:** the opener, raising a file's format, recovery of a torn slot 0, WAL and manifest slot decoding, and redo.
- **Rule 1:** I read no commit messages and nothing under `docs/review/reports/`. The stray read I reported last time (the other P1 amendment rows and "Order of work") still stands; nothing here rests on it. Code comments again showed which tests came from which lens.
- **State of the checkout:** all tests and mutations are reverted, `git status` is clean at e0439ef, and nothing was committed or pushed. The test diff is also at `/private/tmp/claude-501/s/926675888846/scratchpad/b3-tests.diff`.
