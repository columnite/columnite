# S4 cross-examination: Q7 and Q12

- **Examiner:** Claude Opus 5.5, fresh agent session with both reports and the code
- **Code:** `da789bc` (reviewed commit `052de3d`)
- **Questions:** Q7 (lifetime) and Q12 (generations). Lens A answered Q7 with "no, except F1"
  and lens B with "yes, except F1". On Q12, lens A was unsure and lens B said yes.

## Result

**Neither question is a real disagreement.** Both questions ask whether something bad can
happen. Lens A answered that question; lens B answered "is it safe?". Both reports mean
"safe". On Q12 the only difference was confidence.

### Q7: no path frees memory early (settled by trace)

All references are to `ring.rs`. Each way a slot's memory is released is safe:

- **`poll_op` on a `Done` slot (412-419):** `Done` is set only when the CQE arrives (323).
- **`release`:** it runs when the CQE arrives (329-331) or after it (450-453), and in `drain`
  only after `in_flight == 0` (508-519).
- **The `submit` error path (380-381):** the entry was never queued.
- **`drain` when `enter` fails (499-503):** the slots are leaked, not freed.
- **`Drop for Ring` (548-564):** the drain is retried until it completes. Later panic payloads
  are leaked, and the first is re-raised only after the drain is done.

At `052de3d` the exception was the lens A/B F1 finding, which `2194ee9` fixed. Reverting that
fix makes `a_panicking_panic_payload_does_not_escape_the_drain` fail (exit 100). With the fix
restored it passes.

### Q12: safe (settled by trace and a test)

- **Stale CQE:** each use of a slot posts exactly one CQE, and the slot is freed only after that
  CQE is processed.
- **Stale `Op` key:** `done` stops a resolved `Op` from abandoning its slot (`mod.rs:398-412`).
  The generation filter (`ring.rs:407,438`) turns any stale key into `ECANCELED` or a no-op.
- **Stale `ASYNC_CANCEL`:** the cancel reaches the kernel before the slot can be reused, because
  `enter` and `poll` submit before they process completions. A wrap would need 2^32 reuses
  while that cancel is unresolved. Even then the only effect is `-ECANCELED` on a live
  operation, which is a logic error and not memory unsafety.
- **Sentinel collision:** `CANCEL` would need 2^32 slots.

Test `a_stale_key_never_reaches_a_reused_slot` is kept in the repository. It is caught by two
mutations, each removing the generation filter: in `poll_op` the test fails with exit 100, and
in `abandon` it fails with "the stale key reached the later use". A temporary experiment with a
test-only generation setter showed that the wrap from `u32::MAX` to 0 is safe. With
`wrapping_add` replaced by `+`, it panics on overflow.

## New findings (none affects soundness)

- **N1:** after `EBUSY` from `enter`, a queued cancel can outlive the slot it targets. It
  matches nothing, because the next key is `g+1`.
- **N2:** a permanent wrap test needs a `#[cfg(test)]` generation setter in `ring.rs`.
- **N3:** `Op::poll` does not check `done`, so a finished `Op` that is polled again is caught
  only by the generation filter. This cannot happen today, because `Op` is crate-private and
  only awaited.
