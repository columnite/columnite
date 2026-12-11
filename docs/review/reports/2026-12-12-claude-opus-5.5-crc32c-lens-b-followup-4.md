# Final S4 follow-up: hardware CRC32C, Lens B (fix fa0fe97, checkout 416b97d)

Fourth follow-up by the same Claude Opus 5.5 reviewer session (agent, own checkout). Saved unchanged.

## Verdict: `approve`

N1 to N3 are resolved, and I found nothing new wrong.

## Findings

None. I found no false sentence in the ADR changes.

- **N1, resolved.** The check now visits every `Cargo.toml` in the repository, including packages with their own workspace and that workspace's members.
- **N2, resolved.** ADR 0019 now names the gap for code behind a `cfg` that CI does not build. This matches what I measured last time.
- **N3, resolved.** A `target` link next to a `Cargo.toml` is skipped. Any other directory link still stops the check, as you intended.

## Changed answers

- **Q6: yes**, no longer dependent on how "Cargo manifests" is read.
- **Q1 to Q5, Q7:** unchanged; nothing under `crates/` changed.

## Evidence

| Case | Result | Exit |
| --- | --- | --- |
| Unchanged tree, full `cargo xtask ci` | 143 passed | 0 |
| N1 replay, full `cargo xtask ci` | stopped by check-unsafe | 1 |
| N1 without a lockfile | refused: Cargo needs a lockfile | 1 |
| N1 package with `forbid` and no `unsafe` | accepted | 0 |
| `unsafe` in a member of that separate workspace | caught | 1 |
| N3: `testing/fuzz/target` as a link | accepted | 0 |
| N3: link to another directory | stopped | 1 |

**Mutation:** when the check looks only at the root manifest, the N1 package passes again (exit 0). Reverted, it is caught (exit 1).

**Limits:** macOS only, so without the `uring` backend. I did not rerun Linux, x86-64 or Miri, because the CRC code is unchanged.

Everything is reverted, the checkout is clean at 416b97d, and nothing was committed.
