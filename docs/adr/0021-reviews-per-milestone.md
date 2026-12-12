# ADR 0021: Independent reviews per milestone instead of per pull request

- **Status:** Accepted with the merge of the pull request that adds it
- **Date:** 2026-12-13
- **Source:** maintainer decision. Changes *when* the reviews of [ADR 0015](0015-s4-independent-agent-reviews.md)
  take place, not how.

## Context

Two reviews and their follow-ups for every small pull request make up most of the elapsed time of Phase 1.
Each of them sees only a fragment: the manifest without the recovery that uses it, the log without the
buffer manager. Nothing is released yet and no one has data in these formats, so a defect that is found
later costs a fix, not a database.

## Decision

1. The two independent reviews take place **per milestone**: a phase, or a large part of one that works end
   to end. They are broader than before and cover correctness and durability, security, and performance.
2. Pull requests are larger, about one per step of a phase, still made of finished and tested commits.
3. Until then, a change that falls under S4 can be merged if CI passes and the maintainer approves it. It is
   listed as **review pending** in the [record](../review/reports/README.md).
4. **No phase gate closes, no version is released and no format is declared stable** while a review is
   pending. Until then a format may change without an upgrade path.
5. Unchanged: EGM review of critical decisions before the code; tests, simulation and deliberate breakage
   with the code; at least one review by another model family; follow-ups after fixes; the maintainer's
   sign-off.

## Consequences

- Defects in lower layers are found later, when more is built on them. The simulator, the exhaustive models
  and the checks in CI have to carry the time in between.
- The reviews get large. Each milestone gets one brief, divided by component, and several sessions per lens
  if one cannot cover it.
