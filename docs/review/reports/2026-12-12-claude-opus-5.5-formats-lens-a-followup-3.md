# S4 lens A, final fix diff (212e921..a65801a, checkout 5bcbf19)

Third follow-up by the same Claude Opus 5.5 reviewer session (agent, own checkout). Saved unchanged.

**Verdict: approve with findings.** N1 and N2 are resolved. There is one new non-blocking text finding.

**N1: resolved.** The promise is now in bytes, so bit order no longer matters. `all_damage_to_four_consecutive_bytes_is_detected` proves it by rank at every offset in bytes 4..16384.

**N2: resolved.** An empty slot of a newer file now prints `note: unknown page file format 2; …` before the status.

**Finding (low, `docs/format/page.md`, "Damage in place"): one sentence is false, on the safe side.** It says damage to both the checksum field and the bytes after it "has no such guarantee, however short". I checked the three four-byte windows that cross offset 4 by exact linear algebra (1, 2 and 3 data bytes). No error pattern escapes in any of them. With the rank test, this means damage confined to *any* four consecutive bytes of a page is always detected. The known escape (`18 48 DC 65 07`) needs five bytes.

Suggested text: "all damage confined to four consecutive bytes is detected, anywhere in the page; longer damage escapes with a probability of about 2^-32". The existing test could also cover the three crossing windows.

**Changed answers:** none. Q9 and Q10 remain **yes**; the false sentence understates the guarantee, so no stated guarantee fails.

**Evidence**
- `cargo test -p columnite-buffer -p columnitectl`: 37 and 16 unit tests and 3 doctests passed, exit 0. Clippy gave no warnings.
- Mutation, `note:` line removed: `empty_slot_of_a_newer_file_names_the_format` failed, exit 101.
- Mutation, newer header ignored when an ID is given: `unsupported_header_never_yields_a_page_verdict` and `newer_file_with_cluster_id_is_not_interpreted_silently` failed, exit 101.
- The window check is a Python calculation, not a Rust test: `/private/tmp/claude-501/s/926675888846/scratchpad/fmt-a2-work/c.py`.

Everything is reverted, the checkout is clean, and nothing was committed. I ran on macOS only.
