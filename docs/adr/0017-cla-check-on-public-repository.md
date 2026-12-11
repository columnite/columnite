# ADR 0017: Running the CLA check on a public repository

- **Status:** Accepted
- **Date:** 2026-12-11
- **Source:** the first pull request on the published repository (#1); ADR 0014 item 4 (the
  CLA check), ADR 0016

## Context

On pull request #1 the `cla` workflow ended in `startup_failure` before any job started (runs
48773483277 and 48775635613), so the required `cla` check could not pass and nothing could be
merged. The run page gave the reason:

> GitHub restricts `pull_request_target` on public repositories by default. To allow the event
> trigger, configure an Actions policy.

Since 2 December 2026 GitHub enforces a default Actions policy that blocks
`pull_request_target` on public repositories without a policy of their own. The workflow uses
that event because it must comment on, and record signatures for, pull requests from forks,
which needs a write token.

The first hypothesis, recorded in an earlier draft of this ADR, was that the action's retired
`node20` runtime was at fault and that the action had to be forked to run on Node 24. A test
in a private sandbox repository disproved it: GitHub runs `node20` actions on Node 24 with a
warning, and both the upstream action and the fork worked there (private repositories are not
covered by the default policy). The fork and the sandbox were dropped.

## Decision

1. **A narrow Actions policy.** The repository policy in
   `.github/actions-policies/cla-pull-request-target.json` targets only
   `.github/workflows/cla.yml` and allows the events that workflow uses
   (`pull_request_target`, `issue_comment`, `merge_group`). Every other workflow stays under
   GitHub's default policy, so a new `pull_request_target` workflow is still blocked. The file is
   applied with `gh api` like the rulesets (`GOVERNANCE.md`).
2. **The upstream action stays,** pinned to `ca4a40a` (v2.6.1). It is archived, so it gets no
   fixes; nothing in it needs Node 20.
3. **Why this use of `pull_request_target` is acceptable.** The danger GitHub guards against
   is a privileged workflow that checks out or runs pull request code. This one does neither:
   the action only calls the GitHub API (commits, comments, the contents API and the Actions
   runs API), and `cla.yml` has no checkout step. Its header comment says so, so a later edit
   that adds a checkout is visibly against the rule.
4. **Least privilege.** The job keeps `contents: write` (the signature file),
   `pull-requests: write` (comments, locking closed pull requests) and `actions: write` (it
   re-runs the failed check after a signature arrives). `statuses: write`, which nothing in
   the action uses, is removed.
5. **The signature file is created up front.** `signatures/cla.json` on `cla-signatures`
   starts as `{"signedContributors": []}`. The action compares the 404 status as a string and
   never matches, so it cannot create a missing file and would fail every check.
6. **Verified** on pull request #1 after the policy was applied: `cla` passed (run
   48778983107), the maintainer being on the allowlist.

## Alternatives considered

- **Fork the action to Node 24:** based on a wrong diagnosis; it would not have helped.
- **Disable `pull_request_target` and drop the `cla` check until outside contributors
  arrive:** saves nothing now that the policy is one file, and risks contributions landing
  without a CLA when the switch is forgotten.
- **A small workflow of our own without `pull_request_target`:** a read-only `pull_request`
  check that reads the signature file, and a recorder on `issue_comment`. Less privilege
  and no unmaintained code, but new privileged code to write and review. It is the planned
  replacement (see below).
- **A hosted CLA service** (CLA Assistant, EasyCLA): signatures would live outside the
  repository, and the required check would come from another app.

## Accepted limits of the action

Found by the code review of the bundle; accepted while the project has no outside
contributors, and the reasons to replace the action:

- The allowlist matches the committer's GitHub login, or the raw git author name when the
  commit email is linked to no account. A commit with the author name `hasan-muzak` and an
  unlinked email is treated as the maintainer's. The maintainer's review before queueing is the
  safeguard.
- Only the first 100 commits and the first 30 comments of a pull request are read.
- Two signatures written at the same time conflict; the second fails and the contributor
  comments again.
- The bundle carries old dependencies (`@actions/github` 4, `@octokit/core` 3,
  `node-fetch` 2) that Dependabot cannot see, and logs deprecation warnings on Node 24.

**Replace the action with our own workflow when the first of these happens:** an advisory
against a bundled dependency, GitHub stops running the action, or the first outside
contribution.

## Consequences

- The CLA model is unchanged for contributors.
- The repository has one Actions policy; a new workflow that needs `pull_request_target` needs
  its own entry in it, which is reviewed like any other change under `.github/`.

## EGM review

`egm-design`, `egm-zoom-out`, `egm-inventive-catalyst` and `egm-codebase-details` reviewed the
fork draft. All four questioned the guessed cause (`startup_failure` points to a policy, not
a runtime) and asked for the real error before deciding; the sandbox test and the error text
confirmed this and replaced the decision. Folded in: the alternatives section; the missing
signature file (codebase, design); the unused `statuses: write` (codebase); the allowlist,
paging and concurrency limits recorded as accepted with a replacement trigger (codebase,
design, inventive); the replacement design, a read-only check plus a comment-triggered
recorder (inventive, zoom-out). No longer applicable after the change of decision: the fork's
protection, its shared fork network and its upkeep (design, inventive), and the break-glass
landing, since the fix needed no change on `main`.
