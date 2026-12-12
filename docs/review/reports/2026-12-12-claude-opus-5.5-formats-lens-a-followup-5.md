# S4 second follow-up review, Lens A: `fc11a90..91cc9ec`

# S4 second follow-up, page file format, lens A, reserved bytes, at 91cc9ec

## 1. Verdict: `approve with findings`

I found no blocking defect. F1 to F3 are closed, and every test passes on the unchanged code. Two new nits (F4, F5) concern specification wording and classification.

## 2. Findings

**Earlier findings**

- **F1: closed.** When the checksum cannot be checked, `dump-page` now prints `note: reserved bytes … are not zero; page file format 1 requires zeros` (`tools/columnitectl/src/lib.rs:287-291`). The note names format 1, so it does not mislead for an intact newer file. Disabling it makes two tests fail (mutation E).
- **F2: closed.** Weakening `seal`'s check to the last byte now fails two committed tests (mutation G).
- **F3: closed.** `docs/format/page.md:106-107` now also names damage that escaped the checksum.

**New findings**

**F4 (nit, specification): file format 0 is described in two ways.**
- **Location:** `docs/format/page.md`, "Inspecting a file", against "Verification" (`:170-171`).
- **Scenario:** slot 0 has format 0 and a valid CRC, and `--cluster-id` is given. "Inspecting a file" says the checksum is *always* reported as not checked when slot 0 "is intact but has an unknown format". The code treats format 0 as damage, uses the given ID and can print `status: ok`.
- **Assessment:** the code follows the new rule that format 0 is corruption, and I think it is right. Only the older paragraph is ambiguous.
- **Evidence:** `file_format_zero_is_treated_as_a_damaged_header`.
- **Suggested fix:** write "an unknown format other than 0".

**F5 (nit): an impossible page size still counts as a newer release.**
- **Location:** `PageError::is_unsupported` in `crates/buffer/src/page.rs` (`Self::PageSize(_)`).
- **Scenario:** a format 1 header with a valid CRC and page size 0 gives `0A000` and "open with a release that supports this format". Format 1 fixes the size at 16384, so no release issued that header. The reasoning now applied to format 0 applies here too.
- **Impact:** the file is refused either way; only the advice is wrong. The code matches the specification, which states `0A000` for page size. This behaviour predates the diff.
- **Evidence:** code trace only, no test.
- **Suggested fix:** either treat a wrong page size under format 1 as corruption, or leave it as a deliberate choice and say so.

## 3. Answers the diff could change

Line numbers are in `crates/buffer/src/page.rs` unless another file is named.

- **Q1: yes** — offsets and sizes are unchanged; `read_from` only reorders its checks (243-262).
- **Q3: yes** — the order is checksum, reserve, type, owner, format, page ID (409-417, 243-252), the same as `page.md:157-165`. The length is still checked before any indexing (240, 273, 375). `seal` is unchanged (355-366).
- **Q5: yes, still rejected** — the file header checks themselves did not change, only the classification of format 0.
- **Q7: yes** — page formats 2 to 65535 give `0A000`, but only when the reserve, type and owner are valid. Format 0 gives `XX001`. This rests on a rule the specification now states: checks 2 to 4 hold for every type format (`page.md:167-168`). A future type format therefore cannot relax them without raising the file format.
- **Q9: yes** — the status uses the engine's order (`tools/columnitectl/src/lib.rs:294-298`), and `ok` still needs checksum, reserve and header. Reads are unchanged.

Q2, Q4, Q6, Q8 and Q10 are not affected: the checksum, the layout and the LSN handling did not change.

**Lens A view of the reordering:** every fault that was refused before is still refused. Only the reported reason changes, when several faults coincide. The new order is safer, because a writer's defect is no longer presented as "use a newer release".

## 4. Tests

**Baseline:** `cargo test -p columnite-buffer -p columnitectl --no-fail-fast`
```
columnite-buffer: test result: ok. 45 passed; 0 failed
columnitectl:     test result: ok. 24 passed; 0 failed
exit 0
```
Clippy finished without warnings.

**New tests**
- **T1, `only_a_sound_page_is_ever_called_newer`:** all 65,536 page formats, each alone and with each single fault in reserve, type or owner. Formats 0, 1, 2, 256 and 65535 also get every fault combination. It checks the error, the SQLSTATE and the hint.
- **T2, `file_format_zero_is_treated_as_a_damaged_header`:** `dump-page` on a file with format 0, with and without `--cluster-id`, with and without a reserved byte set.

**Mutations.** Each was one edit, run with `--lib --no-fail-fast`, then reverted. All exited 101.

| Mutation | My new test that fails | Result line of that crate |
| --- | --- | --- |
| A: `format: 1..` → `0..` in `is_unsupported` | T1 | `FAILED. 42 passed; 3 failed` |
| B: `UnknownFileFormat(1..)` → `(_)` | T2 | `FAILED. 23 passed; 1 failed` |
| C: format checked before owner | T1 | `FAILED. 42 passed; 3 failed` |
| D: header checked before reserve in `verify` | T1 | `FAILED. 42 passed; 3 failed` |
| E: no note in `dump-page` | T2 | `FAILED. 22 passed; 2 failed` |
| F: header before reserve in `dump-page` | none; two committed tests fail | `FAILED. 22 passed; 2 failed` |
| G: `seal` checks only the last byte | none; two committed tests fail | `FAILED. 43 passed; 2 failed` |

The checkout holds only the diff below, uncommitted. I confirmed the mutations are reverted by comparing the diff before and after.

```diff
diff --git a/crates/buffer/src/page.rs b/crates/buffer/src/page.rs
index 2932650..24d9011 100644
--- a/crates/buffer/src/page.rs
+++ b/crates/buffer/src/page.rs
@@ -1878,4 +1878,54 @@ mod tests {
             assert_eq!(code_err.sqlstate(), spec_state);
         }
     }
+
+    // ---- From the second S4 lens A follow-up review (order, format 0) ----
+
+    /// Every format value under every combination of the file format's own
+    /// faults: a newer release is named only for an otherwise sound page, and
+    /// format 0 never.
+    #[test]
+    fn only_a_sound_page_is_ever_called_newer() {
+        let h = sample();
+        for format in 0..=u16::MAX {
+            for faults in 0u8..8 {
+                // All combinations at the edges, single faults elsewhere.
+                if faults.count_ones() > 1 && !matches!(format, 0..=2 | 256 | u16::MAX) {
+                    continue;
+                }
+                let mut p = vec![0u8; PAGE_SIZE];
+                h.write_to(&mut p);
+                p[6..8].copy_from_slice(&format.to_le_bytes());
+                if faults & 1 != 0 {
+                    p[16_320] = 0x80;
+                }
+                if faults & 2 != 0 {
+                    p[4] = 6;
+                }
+                if faults & 4 != 0 {
+                    p[24..28].copy_from_slice(&INDEX_BIT.to_le_bytes());
+                }
+                force_seal(&mut p);
+                let want = match (faults.trailing_zeros(), format) {
+                    (0, _) => Err(PageError::ReservedBytes),
+                    (1, _) => Err(PageError::BadType(6)),
+                    (2, _) => Err(PageError::BadOwner(INDEX_BIT)),
+                    (_, 1) => Ok(h),
+                    _ => Err(PageError::UnknownFormat {
+                        page_type: h.page_type,
+                        format,
+                    }),
+                };
+                let got = codec().verify(SLOT, &p, h.page_id);
+                assert_eq!(got, want, "format {format}, faults {faults:#b}");
+                if let Err(e) = got {
+                    let newer = faults == 0 && format >= 2;
+                    assert_eq!(e.is_unsupported(), newer, "{e}");
+                    let state = if newer { "0A000" } else { "XX001" };
+                    assert_eq!(e.sqlstate().to_string(), state);
+                    assert_eq!(e.hint().contains("backup"), !newer);
+                }
+            }
+        }
+    }
 }
diff --git a/tools/columnitectl/src/lib.rs b/tools/columnitectl/src/lib.rs
index 975fe9a..7c6299f 100644
--- a/tools/columnitectl/src/lib.rs
+++ b/tools/columnitectl/src/lib.rs
@@ -1140,4 +1140,33 @@ mod dump_tests {
             );
         }
     }
+
+    // ---- From the second S4 lens A follow-up review (format 0) ----
+
+    /// File format 0 is damage, not a newer release: like any damaged slot 0
+    /// it leaves the given cluster ID in force, and without one the page is
+    /// not judged but its reserved bytes are still mentioned, once.
+    #[test]
+    fn file_format_zero_is_treated_as_a_damaged_header() {
+        let id = "ab".repeat(16);
+        let with = ["dump-page", "f", "1", "--cluster-id", &id];
+        for reserved in [0u8, 1] {
+            let mut f = file();
+            f[8..12].fill(0);
+            let crc = columnite_base::crc32c::crc32c(&f[..32]);
+            f[32..36].copy_from_slice(&crc.to_le_bytes());
+            f[PAGE_SIZE + 16_350] = reserved;
+            force_seal(&mut f[PAGE_SIZE..]);
+            let (out, _, _) = exec_bytes(&with, &f);
+            assert!(!out.contains("checksum not checked"), "{out}");
+            assert_eq!(out.ends_with("status: ok\n"), reserved == 0, "{out}");
+            assert_eq!(out.matches("reserved bytes").count(), usize::from(reserved));
+            let (out, _, _) = exec_bytes(&with[..3], &f);
+            assert!(
+                out.contains("file header unusable (unknown page file format 0)"),
+                "{out}"
+            );
+            assert_eq!(out.matches("reserved bytes").count(), usize::from(reserved));
+        }
+    }
 }
```

## 5. Limits

- **Not run:** Linux/Docker, `cargo xtask ci` and the coverage gate. This round was macOS, debug builds only.
- **No code yet:** the amended step 6 duty in P1-A16 (stop the process on a bad image before it is logged, refuse it in redo) cannot be checked.
- **Rule 1:** followed in this round; I read no log, commit messages or reports. The diff itself contains the Lens B reviewer's tests and a design sentence crediting that review, so I have seen part of their work. The five commit subject lines I disclosed in the first round still apply.
