# S4 follow-up review: page file format, lens A (durability and corruption), commit b573b3b

Follow-up review by Claude Opus 5.5 (agent, fresh session, own checkout). Saved unchanged.

## 1. Verdict: **approve with findings**

I found no defect in the brief's blocking class. The wrong-slot guarantee now holds for every pair of valid slots, proved by linear algebra rather than sampled. The wrong-database statement is exact. Three of my tests fail on the unchanged code. All three are low-severity `dump-page` diagnosis errors, and none of them reports a damaged page as valid.

## 2. Findings

**F1 (low, specification): a burst of at most 32 bits across the end of the checksum field can pass verification.**
- **Where:** `crates/buffer/src/page.rs:308-313`, `docs/format/page.md` "Checksum".
- **Cause:** the checksum is first in the page but last in the CRC codeword. Adjacent bits on either side of byte 4 are therefore not adjacent in the codeword, and the usual CRC burst guarantee does not apply there.
- **Scenario:** XOR bytes 0..5 of any sealed B+tree leaf with `18 48 DC 65 07`, which spans page bits 3..=34 (32 bits). `verify` returns `Ok` with type B+tree inner. This works for every cluster ID, slot and content, because the CRC is affine. The same pattern turns an inner node into a leaf.
- **Scope:** I enumerated every burst of at most 32 bits that straddles offset 4 and changes only the type and flags bytes. This is the only one that leaves a valid type.
- **Why it does not block:** `page.md` claims guaranteed burst detection only for slot numbers. Its "2^-32" figure for damaged pages is an average over random damage, and stays true. Single-bit flips are always caught.
- **Evidence:** `a2_burst_across_the_checksum_field_escapes`. It passes, which demonstrates the escape.
- **Fix:** state in `page.md` that detection is certain for all 1- and 2-bit errors (tested) and for bursts of at most 32 bits inside bytes 4..16384, but not for bursts that cross offset 4. The comment at `page.rs:850` ("every 32-bit burst at a 4-byte stride") is accurate, but its 4-byte alignment means it can never reach this case.

**F2 (low): `--cluster-id` accepts strings that are not hexadecimal.**
- **Where:** `tools/columnitectl/src/lib.rs:72-77`.
- **Cause:** `u8::from_str_radix` accepts a leading `+`, so `+a` parses as 10.
- **Scenario:** a mistyped ID such as `+a+a…` is accepted. Every intact page is then reported as "checksum mismatch … (damaged, or written by another database…)". The usage text promises "32 hex digits".
- **Evidence:** `a2_cluster_id_takes_only_hex_digits` **fails on the unchanged code**.
- **Fix:** require `hex.bytes().all(|b| b.is_ascii_hexdigit())`. I tried this and the test passes.

**F3 (low): an empty slot is described as a bad page when slot 0 is unusable.**
- **Where:** `tools/columnitectl/src/lib.rs:216-250`.
- **Scenario:** slot 0 is damaged and the user dumps a never-written slot without `--cluster-id`. The output is `header: invalid page type 0` and `status: checksum not checked…`. `page.md` tests "never written" first, and that test needs no cluster ID. In the disaster case this tool exists for, every unused slot of the 64 MiB growth step looks damaged.
- **Evidence:** `a2_empty_slot_is_never_written_without_a_codec` **fails on the unchanged code**.
- **Fix:** test for all-zero before using the codec.

**F4 (low): `dump-page FILE 0 --cluster-id X` ignores X.**
- **Where:** `tools/columnitectl/src/lib.rs:204-214`.
- **Scenario:** slot 0 belongs to another database (a mixed-up restore). The user passes the expected ID and reads `status: ok`. The header's own ID is printed, so a careful user can still notice.
- **Evidence:** `a2_slot_zero_is_compared_with_the_given_cluster_id` **fails on the unchanged code**.
- **Fix:** compare the IDs, or refuse the option for slot 0.

**F5 (low, specification): two identity limits are missing from `page.md`.**
- **Slot 0 of another database:** it decodes as valid (`page.rs:428-457`), which is unavoidable in this function. The field table says the ID is "equal in the manifest", but the rejection list never says that the opener must refuse a mismatch, or which copy of the ID seeds the codec. The design document records this for step 4. The format specification should state it too.
- **Copies that share a cluster ID and then diverge:** the document says the ID "names a lineage, not a copy". The consequence is not listed under "What no checksum catches": a page from a diverged copy in the same slot with the same `page_id` is accepted.

**F6 (trivial, documentation):**
- `page.rs:209`: the link [`seal`] is broken now that `seal` is a method. `cargo doc` warns about it. Use [`PageCodec::seal`].
- `page.rs:492`: `WrongPage` is documented as "a misdirected or lost write". A misdirected write now fails the checksum, so `WrongPage` means the mapping points at the wrong page, as `page.md` says.
- `page.rs:325` cites ADR 0019, which is not in this checkout.
- `page.rs:326`: `seal` accepts a buffer of any length of at least 4 bytes and seals it without complaint. The mistake surfaces only as `WrongSize` on a later read. A length assertion would catch it before the write.

## 3. Answers

- **Q1: yes.** Page fields are written at `page.rs:213-223` and read at `:230-253`, and the file header at `:409-456`. They match the tables. `slot_offset` (`:47`) is *n* × 16384 and cannot overflow.
- **Q2: yes**, reading "specified" as "has a stated meaning, or is explicitly left to the page type". Slot 0 bytes 36..16384 must be zero and are checked (`page.rs:451`). `flags`, `count`, `free` and bytes 32.. are delegated to the type layouts, and no reader interprets them yet.
- **Q3: yes.**
  - Order in the code: all-zero (`page.rs:346`), checksum (`:350`), type (`:234`), format (`:236`), owner (`:240`), `page_id` (`:374`).
  - Slot 0 follows its stated order (`:432-453`).
  - No panic: the length is checked first (`:231`, `:338`, `:429`), and every index after that is constant.
- **Q4: yes.**
  - Single-bit flips: all 131,072 syndromes are distinct and non-zero, so every 1- and 2-bit error is caught.
  - Wrong slot: the 32 slot-bit contributions are linearly independent, so no two valid slots share a checksum for any page, including a copy of the same logical page. The `Slot` bound (`id.rs`, `Slot::new`) cannot be bypassed through truncation.
  - This covers an otherwise intact page. One that is both misplaced and damaged escapes with probability 2^-32, as the specification says.
- **Q5: no, they cannot be mistaken**, with the stated 2^-32 exception.
  - All-zero slots are refused even where their checksum would be 0 (`page.rs:346`).
  - A foreign page passes only in slot *s* XOR *x*, where *x* = crc(A) XOR crc(B).
  - Another page size is refused (`:448`).
  - A foreign *slot 0* is valid by itself and needs the opener's comparison (F5).
- **Q6: yes.** `page.md` "LSN convention" is consistent with P1-D2. The code stores and returns the raw `u64` (`page.rs:218`, `:247`). Applying and flushing are not in this code.
- **Q7: yes.** Page format at `page.rs:236`, file format at `:444`. The file format is checked after the frozen checksum and before any version-specific byte. Both map to `0A000` (`:549`).
- **Q8: yes.** None of the P1-D14 fields belongs to the common page header. Reserved types 2 and 6 are refused (`page.rs:73-81`).
- **Q9: yes.** It reads the requested slot, then slot 0 only if needed (`lib.rs:343-353`), and opens the file read-only (`:399`). `ok` requires both the checksum and the header to pass (`:253-257`). F2 to F4 are misleading diagnoses, not damage reported as valid.
- **Q10: yes.** A separate Python implementation, written from the specification, gives `0x2C4CB751`. The stated guarantees hold:
  - Wrong slot: proved.
  - Wrong database: the exact XOR relation is confirmed.
  - Slot 0: every whole or torn overwrite at a 512-byte boundary is refused.
  - F1 is a limit the specification does not state, not a false statement.

## 4. Tests

**Runs on the final tree**
- Before my tests: `cargo test -p columnite-buffer -p columnitectl` gave exit 0.
- With my tests: `columnite-buffer` `test result: ok. 32 passed; 0 failed`; `columnitectl` `test result: FAILED. 10 passed; 3 failed`; exit 101. The three failures are F2, F3 and F4.

**New tests that pass, with the mutation that breaks each.** Every mutated run ended `test result: FAILED. 0 passed; 1 failed`, exit 101.

| Test | Tries | Mutation |
| --- | --- | --- |
| `a2_slot_to_checksum_is_injective_on_all_valid_slots` | every slot pair, by rank | `slot.get() >> 1` in `checksum` |
| `a2_all_one_and_two_bit_errors_are_detected` | all 1- and 2-bit errors | checksum covers `page[5..]` |
| `a2_foreign_page_passes_in_exactly_one_slot` | the XOR relation; "nowhere else" is sampled | `seed: 0` |
| `a2_burst_across_the_checksum_field_escapes` | F1 | checksum covers `page[8..]` |
| `a2_slot_zero_and_page_slots_do_not_mix` | whole and torn overwrites of slot 0 | padding check always false |
| `a2_torn_subset_of_sectors_is_refused` | mixes of new sectors with old, zero or foreign ones | checksum covers `page[4..8192]` |

My first version of the torn-sector test did not fail under its mutation. I added masks with exactly one sector new or exactly one sector old, and it then failed as required.

**New tests that fail on the unchanged code:** the three named in F2, F3 and F4. Only the F2 fix was tried.

**Mutations against the author's own tests** (mine skipped). Each of these was caught, exit 101:
- `NeverWritten` check off
- owner check off
- `Slot` bound removed
- all-zero test reduced to bytes 0..36
- tool verifying with the wrong slot
- tool ignoring header errors

Raising the `Slot` bound by one is an equivalent mutation, because 2^32 truncates to 0 and is still refused.

All mutations were reverted. The tests remain uncommitted in the checkout. `cargo clippy --all-targets` gave no warnings; I ran it before the final edit to the mask strategy.

```diff
diff --git a/crates/buffer/src/page.rs b/crates/buffer/src/page.rs
--- a/crates/buffer/src/page.rs
+++ b/crates/buffer/src/page.rs
@@ -1288,4 +1288,150 @@ mod tests {
         slot0[FILE_HEADER_LEN..].fill(0xFF);
         assert_eq!(FileHeader::decode(&slot0), Err(PageError::BadMagic));
     }
+
+    // ---- S4 lens A follow-up (b573b3b) ----
+
+    /// Proof, not a sample, for every pair of valid slots: the checksum is
+    /// affine in the slot's 32 bits, so no pair collides if and only if the 32
+    /// per-bit differences are linearly independent over GF(2).
+    #[test]
+    fn a2_slot_to_checksum_is_injective_on_all_valid_slots() {
+        for page in [sealed(&sample()), vec![0xFF; PAGE_SIZE]] {
+            let crc = |s: u64| codec().checksum(slot(s), &page);
+            let base = crc(1) ^ crc(3) ^ crc(2); // the value at "slot 0"
+            let mut basis: Vec<u32> = Vec::new();
+            for bit in 0..32 {
+                let mut v = crc(1 << bit) ^ base;
+                for b in &basis {
+                    v = v.min(v ^ b);
+                }
+                assert_ne!(v, 0, "slot bit {bit} depends on lower bits");
+                basis.push(v);
+            }
+            // Affinity itself, on far slots.
+            for s in [0x8000_0001u64, 0xDEAD_BEEF, u64::from(u32::MAX)] {
+                let sum = (0..32).filter(|b| s >> b & 1 == 1);
+                let want = sum.fold(base, |c, b| c ^ crc(1 << b) ^ base);
+                assert_eq!(crc(s), want);
+            }
+        }
+    }
+
+    /// All one- and two-bit errors, through the distinctness of the 131,072
+    /// single-bit syndromes.
+    #[test]
+    fn a2_all_one_and_two_bit_errors_are_detected() {
+        let p = sealed(&sample());
+        let good = codec().checksum(SLOT, &p);
+        let mut syn: Vec<u32> = (0..32).map(|b| 1 << b).collect();
+        let mut q = p.clone();
+        for bit in 32..PAGE_SIZE * 8 {
+            q[bit / 8] ^= 1 << (bit % 8);
+            syn.push(codec().checksum(SLOT, &q) ^ good);
+            q[bit / 8] ^= 1 << (bit % 8);
+        }
+        syn.sort_unstable();
+        assert_ne!(syn[0], 0);
+        assert!(syn.windows(2).all(|w| w[0] != w[1]));
+    }
+
+    /// `page.md`, "Another database": a foreign page passes in slot `s ^ x`,
+    /// `x = crc(a) ^ crc(b)`, whatever the page, and nowhere else.
+    #[test]
+    fn a2_foreign_page_passes_in_exactly_one_slot() {
+        let (a, b) = (*b"another-databas!", CLUSTER);
+        let x = u64::from(crc32c(&a) ^ crc32c(&b));
+        assert_ne!(x, 0);
+        for s in [1u64, 9, 0x1234_5678] {
+            let mut p = sealed(&sample());
+            p[500] = s.to_le_bytes()[0];
+            PageCodec::new(a).seal(slot(s), &mut p);
+            assert_eq!(codec().verify_checksum(slot(s ^ x), &p), Ok(()));
+            for d in (0..32).map(|b| 1u64 << b).chain(1..512) {
+                if let Some(t) = Slot::new(s ^ x ^ d) {
+                    assert!(codec().verify_checksum(t, &p).is_err());
+                }
+            }
+        }
+    }
+
+    /// A burst of 32 bits across the end of the checksum field is NOT always
+    /// detected: the field is first in the page but last in the CRC codeword.
+    /// This one turns every sealed leaf into an accepted inner node.
+    #[test]
+    fn a2_burst_across_the_checksum_field_escapes() {
+        for (cluster, s) in [(CLUSTER, 9u64), ([0x5A; 16], 3), ([0; 16], 77)] {
+            let c = PageCodec::new(cluster);
+            let mut h = sample();
+            h.page_type = PageType::BtreeLeaf;
+            let mut p = sealed(&h);
+            c.seal(slot(s), &mut p);
+            // Bits 3..=34 of the page: a span of 32 bits.
+            for (b, e) in p.iter_mut().zip([0x18, 0x48, 0xDC, 0x65, 0x07]) {
+                *b ^= e;
+            }
+            let got = c.verify(slot(s), &p, h.page_id).unwrap();
+            assert_eq!(got.page_type, PageType::BtreeInner);
+        }
+    }
+
+    /// Slot 0 overwritten, wholly or from any sector on or up to any sector,
+    /// by a sealed page of any type; and the file header written over a page.
+    #[test]
+    fn a2_slot_zero_and_page_slots_do_not_mix() {
+        let fh = FileHeader {
+            cluster_id: CLUSTER,
+        }
+        .encode();
+        for t in [1u8, 3, 4, 5, 7] {
+            let mut h = sample();
+            h.page_type = PageType::from_u8(t).unwrap();
+            let p = sealed(&h);
+            for cut in (0..=PAGE_SIZE).step_by(512) {
+                let mut head = fh.clone();
+                head[..cut].copy_from_slice(&p[..cut]);
+                assert_eq!(FileHeader::decode(&head).is_ok(), cut == 0);
+                let mut tail = fh.clone();
+                tail[cut..].copy_from_slice(&p[cut..]);
+                assert_eq!(FileHeader::decode(&tail).is_ok(), cut == PAGE_SIZE);
+            }
+        }
+        assert!(codec().verify(SLOT, &fh, PageId::new(0)).is_err());
+        // Even if the checksum happened to hold, the type byte refuses it.
+        assert_eq!(PageHeader::read_from(&fh), Err(PageError::BadType(0x50)));
+    }
+
+    proptest! {
+        /// A crash leaves any subset of 512-byte sectors new and the rest old,
+        /// never written (zero) or from a foreign page in the same slot.
+        #[test]
+        fn a2_torn_subset_of_sectors_is_refused(
+            new in prop::collection::vec(any::<u8>(), PAGE_SIZE - HEADER_SIZE),
+            old in prop::collection::vec(any::<u8>(), PAGE_SIZE - HEADER_SIZE),
+            mask in prop_oneof![any::<u32>(), (0..32u32).prop_map(|b| 1 << b), (0..32u32).prop_map(|b| !(1 << b))],
+            base in 0u8..3,
+        ) {
+            let build = |body: &[u8], lsn, cluster| {
+                let mut p = vec![0u8; PAGE_SIZE];
+                let mut h = sample();
+                h.page_lsn = Lsn::new(lsn);
+                h.write_to(&mut p);
+                p[HEADER_SIZE..].copy_from_slice(body);
+                PageCodec::new(cluster).seal(SLOT, &mut p);
+                p
+            };
+            let new = build(&new, 900, CLUSTER);
+            let old = match base {
+                0 => build(&old, 100, CLUSTER),
+                1 => vec![0u8; PAGE_SIZE],
+                _ => build(&old, 100, *b"another-databas!"),
+            };
+            let mut torn = old.clone();
+            for s in (0..32).filter(|s| mask >> s & 1 == 1) {
+                torn[s * 512..(s + 1) * 512].copy_from_slice(&new[s * 512..(s + 1) * 512]);
+            }
+            let ok = codec().verify(SLOT, &torn, sample().page_id).is_ok();
+            prop_assert_eq!(ok, torn == new || (base == 0 && torn == old));
+        }
+    }
 }
diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
index 0f43d99..92a74c9 100644
--- a/tools/columnitectl/src/lib.rs
+++ b/tools/columnitectl/src/lib.rs
@@ -789,4 +789,29 @@ mod dump_tests {
             );
         }
     }
+
+    // ---- S4 lens A follow-up (b573b3b) ----
+
+    /// `+a` is not two hexadecimal digits.
+    #[test]
+    fn a2_cluster_id_takes_only_hex_digits() {
+        assert_eq!(parse_cluster_id(&"0a".repeat(16)), Some([10; 16]));
+        assert_eq!(parse_cluster_id(&"+a".repeat(16)), None);
+    }
+
+    /// "Never written" needs no cluster ID, so an unusable file header must
+    /// not turn an empty slot into one with a damaged type.
+    #[test]
+    fn a2_empty_slot_is_never_written_without_a_codec() {
+        let out = dump_page(Some(Slot::MIN), &[0; PAGE_SIZE], &Err("x".into()));
+        assert!(out.contains("never written"), "{out}");
+    }
+
+    /// Slot 0 of another database is not `ok` for the ID the user gave.
+    #[test]
+    fn a2_slot_zero_is_compared_with_the_given_cluster_id() {
+        let other = "cd".repeat(16);
+        let (out, _, _) = exec_bytes(&["dump-page", "f", "0", "--cluster-id", &other], &file());
+        assert!(!out.ends_with("status: ok\n"), "{out}");
+    }
 }
```

The exact `git diff` output is in `/private/tmp/claude-501/s/926675888846/scratchpad/fmt-a2-work/tests.diff`.

## 5. Limits

- **Platform:** I ran on macOS only, not the Linux Docker command. The codec is pure byte code and the tool uses plain `std::fs`.
- **Not in this code:** the opener, the mapping, recovery and the buffer manager. I could not check the comparison with the manifest's cluster ID, the "new file" rule, resealing at write-back, or that callers pass the right `Slot`.
- **2^-32 for random IDs:** this follows from the confirmed XOR relation and CRC linearity. I did not measure it by sampling.
- **Torn writes:** modelled at 512-byte granularity. Finer tearing relies on the general CRC argument.
- **Rule 1:** I read no commit messages, and nothing in `docs/review/reports/` or `docs/review/audits/`, before or after writing the findings. The only range diff I read was the permitted one, in full or through filters and a path subset of the same command. I did read more than the brief names:
  - Parts of `docs/design/05-phase-1-decisions.md` beyond the four listed sections: P1-D3, P1-D13, part of the amendments table, and the P1-A13 and P1-A14 rows, which a search printed. Those two rows summarise the author's response to earlier reviews. I had already chosen and written my tests when I saw them, but the "step 4" remark in F5 comes from there.
  - `crates/base/src/crc32c.rs`, which the codec depends on.
