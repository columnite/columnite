# ADR 0016: Repository, organization and publication

- **Status:** Accepted
- **Date:** 2026-12-11
- **Source:** publication of the repository as `columnite/columnite`; Phase 0 gate items 3, 5,
  6 and 10

## Context

The project is published on GitHub under
the `columnite` organization, with the domain `columnite.com`. One maintainer leads it, with
AI agents doing much of the work (ADR 0015). Later it should take outside contributors, ship
releases and gems, and handle vulnerability reports without moving files or renaming things
people already link to. The decisions made at publication are the expensive ones to change:
names, the merge model, tag and version schemes, and what history becomes public.

## Decision

### 1. One repository

- **`columnite/columnite-db` is a monorepo** (named `columnite/columnite` until 2026-12-24,
  renamed by the maintainer's decision; GitHub redirects the old URLs): server crates, official
  gems (`gems/`), tools, testing and documentation, with one CI and one review process. Moving a
  directory out later is cheap; merging histories back is not.
- **A new repository is created only for contents with their own audience and release cycle
  and no build dependency on the engine** (a website, a packaging tap, published benchmark
  data). The Apache-2.0 gem interface stays here: its license is per crate.
- `columnite/.github` holds the organization profile.

### 2. Files

Root: `README.md` (with a status line: pre-alpha, not usable, no releases), `CONTRIBUTING.md`,
`CODE_OF_CONDUCT.md` (Contributor Covenant 2.1, unmodified, reports to
`conduct@columnite.com`), `SECURITY.md` (GitHub private reporting, fallback
`security@columnite.com`), `GOVERNANCE.md`, `CHANGELOG.md` (Keep a Changelog, an
`Unreleased` section), the license files, `.editorconfig`, `.gitattributes`.

`.github/`: an issue form for bugs, `ISSUE_TEMPLATE/config.yml` (blank issues off; questions
and ideas go to Discussions, vulnerabilities to private reporting), `PULL_REQUEST_TEMPLATE.md`,
`CODEOWNERS`, `rulesets/` (section 6), Dependabot and the workflows (ADR 0014).

`docs/README.md` indexes `design/`, `adr/`, `format/`, `sql/`, `gates/` and `review/`.

Left out until they are needed: `SUPPORT.md` (the issue chooser links to Discussions), a
feature-request form (ideas start in Discussions), `FUNDING.yml`.

### 3. Branches, merges and evidence

- **Trunk-based.** `main` is the only long-lived branch besides the bot branch
  `cla-signatures`. Changes land through pull requests and the merge queue.
- **Squash merge only.** The squash commit takes the pull request title and description, so
  the title is written like a commit subject (English, imperative). `CONTRIBUTING.md` asks for
  small pull requests instead of small commits. Head branches are deleted after merge.
- **Evidence cites `main`.** Reviews, sign-offs and measurements cite the commit on `main`, or
  the pull request number with its reviewed head commit. An S4 sign-off covers the reviewed
  diff; a merge-queue rebase that changes files in its scope voids it.
- **History is never rewritten after publication.** Before the first push it was rewritten
  once (author email to the GitHub noreply address), documents citing commits were mapped to
  the new hashes, and the full history was scanned for secrets (gitleaks) and personal data
  (paths, emails) with no findings.

### 4. Identities

- The maintainer's commits use the GitHub noreply address.
- **AI agents act through the maintainer's account** and never add themselves as authors or
  co-authors; this is the maintainer's standing rule. Accepted risk: the platform cannot tell an
  agent's pull request from the maintainer's, so "agents do not merge" (ADR 0015) rests on the
  rule that only the maintainer adds pull requests to the merge queue. This is revisited when a
  second maintainer joins or agents get their own machine identity; the ruleset then gets one
  required approval from a code owner, with the maintainer as a pull-request-only bypass.
- The CLA allowlist holds the maintainer and the bots. The project owner does not sign a CLA
  to themselves.

### 5. Versions, tags and releases

- **SemVer from `0.1.0`.** The public surface is the wire protocol behaviour, the SQL dialect,
  configuration and CLI, the gem interface and the data directory. Before 1.0 a minor version
  may break any of them, and moving data between pre-1.0 minor versions may require dump and
  restore; the changelog says which.
- **Independent version numbers** for the on-disk formats (`docs/format/`) and for the gem
  interface, which third-party gems depend on.
- **Tags:** `vX.Y.Z` for releases of the server; `<crate>-vX.Y.Z` (for example
  `columnite-gem-api-v0.1.0`) reserved for crates published on their own. Both are covered by the
  tag ruleset. A release workflow comes with the first release.
- **Crates are not published** (`publish = false`); publishing one is a later ADR.
- **Toolchain:** the pinned stable toolchain is the only supported one (MSRV = pinned version)
  until a crate is published.

### 6. GitHub settings, kept in the repository

Rulesets are stored as JSON in `.github/rulesets/` and applied with `gh api`, so a change to
them is reviewed like code; `GOVERNANCE.md` has the commands. A drift check that compares the
live settings with these files is a Phase 1 item.

- **`main`** (changed on 2026-12-22 by the maintainer's decision: only linear history, no force
  pushes and no deletion remain, and the maintainer pushes directly; the rest is history): pull
  request required (no required approvals while there is one maintainer),
  required checks `required` and `cla` from the GitHub Actions app only (a commit status with the
  same name cannot satisfy them), merge queue (squash, check timeout 120 minutes), linear
  history, no force pushes, no deletion, no bypass actors.
- **`cla-signatures`:** no deletion, no force pushes; the bot may still append. The branch is
  created before the first pull request.
- **Tags `v*` and `*-v*`:** no updates, no deletion.
- **Break glass.** If the rules block an urgent change (an Actions outage, a broken runner, an
  embargoed security fix whose private fork cannot run Actions), the maintainer disables the
  `main` ruleset, makes the change, re-enables it and records it in an issue labelled
  `break-glass`. Nothing is bypassed silently.

Repository: description, topics, homepage `https://columnite.com`; Issues and Discussions on;
Wiki and Projects off; squash merge only; auto-delete head branches. Actions: `GITHUB_TOKEN`
read-only by default and unable to approve pull requests; actions must be pinned to a full
commit SHA; workflows from forks need approval for all outside contributors. Security: private
vulnerability reporting, Dependabot alerts and security updates, secret scanning with push
protection, CodeQL default setup for the workflow files (whose `pull_request_target` CLA job
is the most sensitive code here). Rust is added when default setup supports it; it did not at
publication.

Organization: base permission read; only owners create repositories. Requiring two-factor
authentication is open: the maintainer decides (enabling it later removes members without
2FA).

### 7. Labels

GitHub's defaults (including `good first issue` and `help wanted`) plus `needs-triage` (set
by the issue form), `needs-design` (an ADR comes first), `breaking` (for the changelog) and
`break-glass`. Dependabot labels its pull requests `dependencies`. More labels come when there
are issues to sort.

### 8. Deferred

Signed commits (squash and merge-queue commits on `main` are signed by GitHub already; the
requirement is revisited at the first release), OpenSSF Scorecard, a path-tiered `required`
job that skips the full pipeline for documentation-only changes, the settings drift check,
and a public statement on how the CLA grant will be used (a legal commitment for the
maintainer to make).

## Consequences

- A contributor finds every standard file where GitHub looks for it; the issue form and the pull
  request template ask for what the rules require.
- Every change, the maintainer's included, runs the pipeline on the pull request and again in the
  merge queue: roughly 40 to 80 minutes before a change lands. The queue is kept because agents
  open several pull requests in parallel.
- A pull request can change the workflow that produces its own `required` check. With no
  required approval, the maintainer's review before queueing is the safeguard; `CODEOWNERS`
  lists the paths that define the gates so this is visible.

## EGM review

`egm-design`, `egm-zoom-out` and `egm-inventive-catalyst` reviewed the first draft. Folded in:

- **design:** the agent identity question (recorded as an accepted risk in section 4, with
  the trigger to revisit); the CLA allowlist, which did not contain the maintainer; protection
  of `cla-signatures`; a break-glass procedure, also for embargoed fixes; squash-merge
  evidence rules and the commit message default; merge queue method and timeout; required
  checks bound to the GitHub Actions app; per-crate tag namespace; what SemVer covers and the
  pre-1.0 data rule; CodeQL for the workflows; Actions policies; `Proposed` until reviewed.
- **zoom-out:** a pre-publication scan of the whole history; a smaller label set; no
  `SUPPORT.md` and no feature form yet; a plain `GOVERNANCE.md` without a promotion process;
  a README status line; the license criterion removed from the repository split rule.
- **inventive:** settings kept as files in the repository; provenance in `main`'s history
  (squash commit bodies, the bus factor stated in `GOVERNANCE.md`, a disclosure rule for
  AI-assisted contributions); the CLA usage statement recorded as deferred.

Not adopted: a separate agent identity now (it conflicts with the maintainer's rule that agents
never appear as contributors; recorded as accepted risk), 2FA enforcement by default (the
maintainer's decision), and a path-tiered pipeline (deferred until CI cost is measured).
