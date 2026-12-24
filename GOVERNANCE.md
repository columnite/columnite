# Governance

## Who decides

Columnite has one maintainer, [@hasan-muzak](https://github.com/hasan-muzak), who decides
what is merged and owns the `columnite` GitHub organization and the `columnite.com` domain.
The bus factor is one; this page changes when a second maintainer joins.

## How decisions are made and recorded

- **Hard-to-reverse decisions** (persistent formats, durability, `unsafe`, security,
  performance trade-offs, project process) are written as an architecture decision record in
  [`docs/adr/`](docs/adr/). Each ADR lists the reviews it went through and what changed
  because of them.
- **Design reviews.** Before an ADR is accepted, independent AI reviewers critique it from
  separate angles (design, scope, alternatives, and code accuracy once code exists). Their
  findings and what was done with each are recorded in the ADR.
- **`unsafe` code** needs two independent reviews with different focus areas, at least one from
  a model family other than the one that wrote the code, before the maintainer signs it off
  ([ADR 0015](docs/adr/0015-s4-independent-agent-reviews.md)). Reports and sign-offs are in
  [`docs/review/reports/`](docs/review/reports/).

## AI-assisted development

Much of Columnite is written by AI agents working for the maintainer. They work through the
maintainer's account and never appear as authors; the maintainer reviews and merges every
change and is responsible for it. Pull requests from anyone, human or agent-assisted, go
through the same pipeline and rules. Contributors who use AI tools say so in the pull request
([CONTRIBUTING.md](CONTRIBUTING.md#ai-assisted-contributions)).

## Repository rules

The maintainer pushes to `main` directly. `main` keeps a linear history and cannot be deleted or
force-pushed; nobody bypasses that, the maintainer included. The `pr` workflow runs after each push,
so a failure shows on `main` and is fixed there. Changes of others come as pull requests, which the
maintainer merges once the `required` and `cla` checks pass; GitHub does not enforce that. The
rulesets are stored in
[`.github/rulesets/`](.github/rulesets/) and applied with:

```sh
gh api -X POST repos/columnite/columnite-db/rulesets --input .github/rulesets/main.json
gh api -X POST repos/columnite/columnite-db/rulesets --input .github/rulesets/cla-signatures.json
gh api -X POST repos/columnite/columnite-db/rulesets --input .github/rulesets/tags.json
```

(`PUT repos/columnite/columnite-db/rulesets/<id>` updates an existing one.) The Actions policy
that lets the CLA workflow use `pull_request_target` ([ADR 0017](docs/adr/0017-cla-check-on-public-repository.md))
is stored next to them and applied the same way:

```sh
gh api -X POST repos/columnite/columnite-db/actions/policies \
  --input .github/actions-policies/cla-pull-request-target.json
```

**Break glass.** If the rules block an urgent change (an Actions outage, a broken runner, an
embargoed security fix), the maintainer disables the `main` ruleset, makes the change,
re-enables it, and records what happened and why in an issue labelled `break-glass`.

## Code of conduct

Everyone in the project's spaces follows the [Code of Conduct](CODE_OF_CONDUCT.md).
