# S4 follow-up review, Lens A (durability and corruption): `ce45d03..fc11a90`

# S4 follow-up, page file format, lens A, reserved bytes, at fc11a90

## 1. Verdict: `approve with findings`

I found no defect in the brief's blocking class. One of my tests fails on the unchanged code: a low-severity gap in `dump-page` diagnosis (F1). F2 is a test gap and F3 is a wording issue.

**Rule 1 deviation.** My first shell command ran `git log --oneline | head -5` together with printing the prompt, so I saw five commit subject lines before I had read rule 1. I did not read commit bodies, `docs/review/reports/` or `docs/review/audits/`. The subjects did not inform any finding. The coordinator should decide whether this matters for independence.

## 2. Findings

**F1 (low, not blocking): `dump-page` silently drops a reserved-byte violation when the checksum cannot be checked.**
- **Location:** `tools/columnitectl/src/lib.rs:289-293`, compared with `:282-284`.
- **Scenario:** slot 0 is damaged, no `--cluster-id` is given, and the page has byte 16383 set. The tool prints a clean header and `status: checksum not checked: file header unusable (…)`. The `check_reserved` result is discarded by the `(Err(e), _) => e` arm. In the same situation a bad type, format or owner does get a `header: …` line.
- **Impact:** the page is never called `ok`, so this is lost evidence and not a false "valid". It matters when someone is diagnosing a file with a broken slot 0.
- **Evidence:** `reserved_bytes_are_mentioned_when_the_checksum_is_unchecked` fails on the unchanged code. It encodes my expectation, by analogy with the `header:` line. No specification sentence requires it.
- **Suggested fix:** before computing the status, add `if codec.is_err() && let Err(e) = check_reserved(bytes) { writeln!(out, "note: {e}") }`. With this line all 22 `columnitectl` lib tests pass. For an intact file of a newer format the bytes may be legitimate, so the note should say it applies format 1 rules, or be left out in that case.

**F2 (low, test gap): the author's tests do not pin `seal`'s reserved check beyond the last byte.**
- **Location:** `crates/buffer/src/page.rs:356-362`. The only dedicated test, `a_page_with_reserved_bytes_set_is_not_sealed`, sets only byte 16383.
- **Evidence:** replacing the condition with `page[PAGE_SIZE - 1] == 0` leaves all the author's tests in the crate green (41 passed). Only my new test fails.
- **Why it matters:** P1-A16 calls this assertion the last line of defence. A body that overruns by a few bytes touches byte 16320, not 16383. The code itself is correct today.
- **Suggested fix:** keep `seal_refuses_every_reserved_bit_and_leaves_the_page_alone`.

**F3 (nit, specification wording): "can only come from a defect in the writer" is too strong.**
- **Location:** `docs/format/page.md:106-107`.
- **Reason:** the same document says damage escapes the checksum with probability of about 2^-32. Such damage can also set a reserved byte. The required action, refusing with `XX001`, is right either way.
- **Suggested fix:** "in practice only from a defect in the writer".

## 3. Answers (for the changed files)

Line numbers are in `crates/buffer/src/page.rs` unless another file is named.

- **Q1: yes** — `write_to` and `read_from` use the offsets, sizes and little-endian order of the table (221-262). `BODY` is 32..16320 (46), as `page.md` states.
- **Q2: yes** — header 0..32, body 32..16320 (left to the page type), reserve 16320..16384 zero and checked (271-279). Slot 0 is specified to byte 16384 and its padding is checked (489). The body layouts are explicitly deferred.
- **Q3: yes** — `verify` runs checksum, then type, format and owner, then reserve, then page ID (408-416, 243-251), which is the order in `page.md`. Every entry point checks the length before indexing (240, 272, 374, 467), so I found no panic path in the decoder. `seal` refuses a wrong size or a set reserved byte with `assert!`, so also in release builds (355-362), and does so before writing the checksum (363-364). `seal` does still seal a bad type, format or owner; the question does not cover that.
- **Q4: yes** — the checksum covers every byte from 4 on, including the reserve (333-338), and the stored value is compared whole (386). Single-bit flips are always rejected; the existing exhaustive one- and two-bit test passes. Two `Slot`s are below 2^32 (`crates/base/src/id.rs:141-151`), so they differ in a burst of at most 32 bits, which the CRC always detects, whatever the `page_id`.
- **Q5: yes, rejected, within the stated probability** — an all-zero slot is caught before the CRC comparison (382). Another cluster ID changes the seed (322); the documented escape is 2^-32 for a page landing in a given slot. Another page size in slot 0 is refused (485-488).
- **Q6: yes** — the convention in `page.md` ("LSN convention") is consistent. The code stores and reads `page_lsn` as a `u64` at 8..16 (226, 256). Nothing in scope applies redo or enforces WAL-before-data yet.
- **Q7: yes** — the page format is checked before the owner and the reserve (244-247), so a newer type format gives `0A000`. The file format is checked after the header checksum (476-484). The specification requires a file format bump before the reserve gets a meaning.
- **Q8: yes** — the encryption reserve exists and is enforced (46, 271-279). Types 2 and 6 are refused (81-90).
- **Q9: yes, with F1** — it reads only the requested slot and slot 0 (`tools/columnitectl/src/lib.rs:379`, `:388`) and has no write path to the file (`:457-467`). `ok` requires checksum, header and reserve (`:289-290`).
- **Q10: yes** — the checksum input is stated exactly and matches 333-338; the `checksum_test_vector` test passes. I checked the "four consecutive bytes, anywhere" guarantee separately where it is least obvious: windows that straddle the stored checksum are not ordinary CRC bursts. I tried all 2^8, 2^16 and 2^24 data error patterns, and none escapes at this page length.

**Lens A cases**

| Case | Result |
| --- | --- |
| Torn write, including a tear inside the reserve | `Checksum` |
| Tail from a page with a nonzero reserve | `Checksum` |
| Misdirected write | `Checksum` |
| Slot never written | `NeverWritten` |
| Writer overrun into the reserve | panic in `seal`, page buffer unchanged |
| Overrun page already on disk with a valid checksum | `ReservedBytes` |
| Lost write | not detected; `page.md` says so and defers it to the mapping's expected LSN |

I also checked the arithmetic in P1-A16: (16320 − 32) / 16 = 1,018 exactly, and 1,018³ = 1,054,977,832, below 2^32.

## 4. Tests

**Baseline:** `cargo test -p columnite-buffer -p columnitectl --no-fail-fast`
```
columnite-buffer: test result: ok. 42 passed; 0 failed
test dump_tests::reserved_bytes_are_mentioned_when_the_checksum_is_unchecked ... FAILED
columnitectl:     test result: FAILED. 21 passed; 1 failed
exit 101   (only the F1 test)
```
`cargo test --release -p columnite-buffer --lib`: 42 passed, exit 0. Clippy on both crates finished without warnings.

**Mutations.** Each was one edit, run with `--lib --no-fail-fast`, then reverted. "Baseline" is the result on the unchanged code.

| Test | What it tries | Baseline | Mutation | Mutated run |
| --- | --- | --- | --- | --- |
| `seal_refuses_every_reserved_bit_and_leaves_the_page_alone` | All 512 reserved bits; page unchanged on panic; every body byte is free | ok | `check_reserved(page).is_ok()` → `page[PAGE_SIZE - 1] == 0` | `FAILED. 41 passed; 1 failed`, exit 101 |
| same | same | ok | `BODY` end `- 64` → `- 63` | `FAILED. 40 passed; 2 failed`, exit 101 |
| `damage_across_the_checksum_boundary_is_always_detected` | Every data pattern in the straddling 4-byte windows | ok | checksum over `&page[5..]` instead of `&page[4..]` | `FAILED. 33 passed; 9 failed` (this test included), exit 101 |
| `a_tail_from_another_write_is_refused` | Tears at every sector and at every reserved byte, with a foreign tail | ok | checksum over `&page[4..BODY.end]` | `FAILED. 33 passed; 9 failed` (this test included), exit 101 |
| `dump_page_agrees_with_the_engine_on_every_fault_combination` | Tool status equals the `verify` result for 128 fault combinations | ok | `header.and_then(\|_\| check_reserved(bytes))` → `header.map(\|_\| ())` | `FAILED. 19 passed; 3 failed` (this test and the F1 test included), exit 101 |
| `reserved_bytes_are_mentioned_when_the_checksum_is_unchecked` | F1 | **FAILED** | none needed; the F1 fix makes it pass | with the fix: `ok. 22 passed; 0 failed`, exit 0 |

I also removed `check_reserved(page)?` from `verify`. That fails 3 of the author's tests in `columnite-buffer`, so `verify` itself is well covered.

**State of the checkout:** `/private/tmp/claude-501/s/926675888846/scratchpad/review-page-a` has only the two test additions below, uncommitted. All mutations are reverted (checked by comparing the diff). I deleted a `proptest-regressions` directory that a mutation run had created.

```diff
diff --git a/crates/buffer/src/page.rs b/crates/buffer/src/page.rs
index f02427b..06bf459 100644
--- a/crates/buffer/src/page.rs
+++ b/crates/buffer/src/page.rs
@@ -1618,4 +1618,77 @@ mod tests {
             assert!(codec().verify(SLOT, &p, sample().page_id).is_ok());
         }
     }
+
+    // ---- From the S4 lens A follow-up review (reserved bytes) ----
+
+    /// `seal` refuses every single reserved bit, before it touches the page,
+    /// and nothing below the reserve: each body byte may hold any value.
+    #[test]
+    fn seal_refuses_every_reserved_bit_and_leaves_the_page_alone() {
+        let good = sealed(&sample());
+        for bit in 16_320 * 8..PAGE_SIZE * 8 {
+            let mut p = good.clone();
+            p[..4].fill(0xEE);
+            p[bit / 8] ^= 1 << (bit % 8);
+            let before = p.clone();
+            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
+                codec().seal(SLOT, &mut p);
+            }));
+            assert!(r.is_err(), "bit {bit} sealed");
+            assert!(p == before, "bit {bit}: page changed before the panic");
+        }
+        for at in 32..16_320 {
+            let mut p = good.clone();
+            p[at] ^= 0xFF;
+            codec().seal(SLOT, &mut p);
+            let r = codec().verify(SLOT, &p, sample().page_id);
+            assert_eq!(r, Ok(sample()), "body byte {at}");
+        }
+    }
+
+    /// `page.md`, "Damage in place": all damage confined to four consecutive
+    /// bytes. Windows inside the data are ordinary bursts; those that straddle
+    /// the stored checksum (bytes 1..5, 2..6, 3..7) are not, so every error
+    /// pattern of their data bytes is tried. CRC differences are linear.
+    #[test]
+    fn damage_across_the_checksum_boundary_is_always_detected() {
+        let good = sealed(&sample());
+        let base = codec().checksum(SLOT, &good);
+        for data_bytes in 1..=3usize {
+            let delta: Vec<u32> = (0..8 * data_bytes)
+                .map(|bit| {
+                    let mut p = good.clone();
+                    p[4 + bit / 8] ^= 1 << (bit % 8);
+                    codec().checksum(SLOT, &p) ^ base
+                })
+                .collect();
+            // The window covers the last `4 - data_bytes` stored bytes; a miss
+            // needs a difference confined to them.
+            let outside = (1u32 << (8 * data_bytes)) - 1;
+            let mut d = 0;
+            for i in 1u32..1 << (8 * data_bytes) {
+                d ^= delta[i.trailing_zeros() as usize]; // Gray code order
+                assert_ne!(d & outside, 0, "{data_bytes} data bytes, step {i}");
+            }
+        }
+    }
+
+    /// A write torn at any byte, old over new or new over old, where the tail
+    /// that did not arrive includes the reserve, or a foreign tail (nonzero
+    /// reserve, as an encrypted page of a later format has) replaces it.
+    #[test]
+    fn a_tail_from_another_write_is_refused() {
+        let new = sealed(&sample());
+        let mut foreign = new.clone();
+        foreign[32..].iter_mut().for_each(|b| *b ^= 0xA7);
+        force_seal(&mut foreign);
+        for cut in (512..PAGE_SIZE).step_by(512).chain(16_320..PAGE_SIZE) {
+            for (a, b) in [(&new, &foreign), (&foreign, &new)] {
+                let mut p = a.clone();
+                p[cut..].copy_from_slice(&b[cut..]);
+                let r = codec().verify(SLOT, &p, sample().page_id);
+                assert!(matches!(r, Err(PageError::Checksum { .. })), "{cut}: {r:?}");
+            }
+        }
+    }
 }
diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
index 98d9c9e..b979609 100644
--- a/tools/columnitectl/src/lib.rs
+++ b/tools/columnitectl/src/lib.rs
@@ -981,4 +981,69 @@ mod dump_tests {
         assert!(out.contains("file format 2"), "{out}");
         assert!(out.contains("never written"), "{out}");
     }
+
+    // ---- From the S4 lens A follow-up review (reserved bytes) ----
+
+    /// A page with a checksum that holds, also where `seal` would panic.
+    fn force_seal(page: &mut [u8]) {
+        let mut msg = ID.to_vec();
+        msg.extend_from_slice(&1u64.to_le_bytes());
+        msg.extend_from_slice(&page[4..]);
+        let crc = columnite_base::crc32c::crc32c(&msg);
+        page[..4].copy_from_slice(&crc.to_le_bytes());
+    }
+
+    /// `dump-page` says `ok` exactly when the engine accepts the page, and
+    /// names the same failure, for every combination of single faults.
+    #[test]
+    fn dump_page_agrees_with_the_engine_on_every_fault_combination() {
+        let codec = PageCodec::new(ID);
+        let faults: [fn(&mut [u8]); 6] = [
+            |p| p[4] = 6,
+            |p| p[6] = 2,
+            |p| p[24..28].copy_from_slice(&0x8000_0000u32.to_le_bytes()),
+            |p| p[16_320] = 1,
+            |p| p[16_383] = 0x80,
+            |p| p[16_319] = 1, // the last body byte: not a fault
+        ];
+        for mask in 0u32..1 << faults.len() {
+            for damage in [false, true] {
+                let mut p = file()[PAGE_SIZE..].to_vec();
+                for (i, f) in faults.iter().enumerate() {
+                    if mask >> i & 1 == 1 {
+                        f(&mut p);
+                    }
+                }
+                force_seal(&mut p);
+                if damage {
+                    p[200] ^= 4;
+                }
+                let want = match codec.verify(Slot::MIN, &p, PageId::new(9)) {
+                    Ok(_) => "ok".to_owned(),
+                    Err(e) => e.to_string(),
+                };
+                let out = dump_page(Some(Slot::MIN), &p, &Ok(codec));
+                let status = out.lines().last().unwrap();
+                assert!(
+                    status.starts_with(&format!("status: {want}")),
+                    "mask {mask:#b}, damage {damage}: engine {want}, tool {out}"
+                );
+                assert_eq!(status == "status: ok", want == "ok", "{out}");
+            }
+        }
+    }
+
+    /// Slot 0 damaged, no ID: the checksum cannot be checked, but the tool
+    /// still reports a bad type (`header: ...`). A set reserved byte is the
+    /// same kind of evidence and should not be dropped without a word.
+    #[test]
+    fn reserved_bytes_are_mentioned_when_the_checksum_is_unchecked() {
+        let mut f = file();
+        f[2 * PAGE_SIZE - 1] = 1;
+        force_seal(&mut f[PAGE_SIZE..]);
+        f[0] = 0;
+        let (out, _, _) = exec_bytes(&["dump-page", "f", "1"], &f);
+        assert!(out.contains("checksum not checked"), "{out}");
+        assert!(out.contains("reserved bytes"), "{out}");
+    }
 }
```

## 5. Limits

- **Not run:** the Linux/Docker command, `cargo xtask ci` and the coverage gate. I tested on macOS only, in debug for both crates and in release for `columnite-buffer`.
- **Duties that have no code yet:** the rules P1-A16 puts on steps 3b, 5, 6 and 7 and on Phase 7 (flusher ordering, `PageMut`, full page image checks in redo) are promises I could not check. The specification's rule that no full page image with a set reserved byte reaches the WAL is therefore unenforced today as far as this scope shows. I did not review the WAL code or `wal.md`, which the brief does not name; one unrelated line of `wal.md` appeared in a search.
- **CRC implementation:** I relied on `crc32c` in `columnite-base` being correct and did not review it.
- **Rule 1:** followed, except for the five commit subject lines described in section 1 and that one `wal.md` line. Reading the `ce45d03..fc11a90` diff was allowed by the prompt.
