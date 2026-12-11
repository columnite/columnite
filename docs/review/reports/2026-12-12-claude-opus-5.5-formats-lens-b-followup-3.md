# Final lens B check of 212e921..a65801a

Third follow-up by the same Claude Opus 5.5 reviewer session (agent, own checkout). Saved unchanged.

**Verdict: approve with findings.** N1 to N4 are resolved. Two new sentences in `page.md` are false, but neither blocks: one is too pessimistic, the other misses an edge case.

**Findings**

1. **`page.md`, "Damage in place":** "Damage to both the checksum field and the bytes after it has no such guarantee, **however short**" is false. I computed the syndromes for the three crossing four-byte windows (starting at bytes 1, 2 and 3): all have full rank, so all such damage is detected. Escapes need five bytes; the shortest spans 30 bits, counting from the least significant bit.
   - **Fix:** "All damage confined to four consecutive bytes is detected, anywhere in the page. Longer damage escapes with a probability of about 2^-32."
2. **`page.md`, "Inspecting a file":** the checksum is "always" reported as not checked when slot 0 is intact but unsupported. An all-zero slot instead prints `note: unknown page file format 2…` and `status: page was never written`. The behaviour is sensible.
   - **Fix:** add "(an all-zero slot is reported as never written, with a note)".

**Correction to my last report:** I called the old sentence on 32-bit bursts true. That holds only when bits are counted from the least significant one. The new byte-based wording and `damage_across_five_bytes_can_escape` correctly fix this.

**Changed answers:** none. Q10 stays yes: every guarantee the specification states holds, and finding 1 only understates one.

**Evidence**

- `cargo test -p columnite-base -p columnite-buffer -p columnitectl`: 47, 37 and 16 unit tests plus doctests passed, exit 0.
- **Mutation:** I disabled the new `note:` branch in `dump_page` (`lib.rs:228`). `empty_slot_of_a_newer_file_names_the_format` failed (15 passed, 1 failed), exit 101. After the revert, 16 passed, exit 0.
- **Finding 1:** `/private/tmp/claude-501/s/926675888846/scratchpad/b4cross.py`, an independent Python CRC.

The checkout is clean at 5bcbf19; nothing was committed. I ran on macOS only.
