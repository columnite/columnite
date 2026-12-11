# ADR 0014: Continuous integration and the scope of rules C2 and P2 in Phase 0

- **Status:** Accepted
- **Date:** 2026-12-11
- **Source:** Phase 0 item 3 and exit gate in the [phase plan](../design/03-phase-plan.md);
  EGM review of the first CI draft

## Context

The Phase 0 gate requires a PR pipeline and a nightly pipeline on x86-64 and aarch64. It also
requires these checks in CI:

- byte-identical simulation traces;
- one million crash-durability seeds;
- `uring` round trips on both architectures;
- mandatory layer and forbidden-API checks;
- SPDX and CLA checks.

Some rules cannot be met literally on shared CI runners:

- **C2** requires a Miri test for every `unsafe` block, but Miri cannot execute system calls.
- **P2** freezes `main` on a nightly regression above 5%, but shared runners are too noisy to
  measure that.

Rule text says a rule is never bypassed silently, so both limits are recorded here.

## Decision

1. **Pipelines.** All three files are in `.github/workflows/`. Actions are pinned to commit SHAs,
   and Dependabot keeps those SHAs and the lockfiles current.
   - **`pr.yml`** runs `cargo xtask ci` natively on `ubuntu-24.04` and `ubuntu-24.04-arm`. Its
     steps:
     - lockfile check, fmt, clippy and doctests;
     - fuzz workspace build;
     - 10k-seed simulation gates;
     - layer and SPDX checks;
     - the 95% coverage gate on all code, then a second report over portable code alone.

     A macOS job runs the portable tests, and a `deny` job checks bans, licenses and sources for
     both lockfiles.
   - **`nightly.yml`** runs:
     - one million seeds of each scenario on both architectures;
     - Miri, loom and 10 minutes of fuzzing with a persistent corpus;
     - advisories and benchmarks.

     Failing seeds and fuzz inputs are uploaded, and a failed scheduled run opens an issue.
   - **`cla.yml`** runs the CLA bot. It never checks out pull request code, and only its job
     holds write permissions.
2. **Required checks.** The branch ruleset on `main` requires the aggregate `required` job and
   `cla`, and it enables the merge queue (both workflows listen to `merge_group`). Requiring one
   aggregate job means that renaming a matrix entry cannot silently drop a requirement. `main` is
   protected; the CLA bot writes only to the unprotected `cla-signatures` branch. The ruleset
   lives in the repository settings, so the maintainer applies it when the GitHub repository is
   created.
3. **Cross-machine determinism (D4).** A test pins one digest over the traces of seeds 0..1000.
   Every CI runner and every developer machine checks it, which turns "traces match across
   macOS, Linux, arm64 and x86-64" into a test on each machine. Comparing results between jobs
   is not needed. Verified on macOS arm64 and Linux arm64 when the digest was pinned.
4. **C2 scope.** Miri runs on every module that contains `unsafe` and can run under Miri: today
   `buf` (and `task`, which has none but is the waker core). A module that adds `unsafe` must be
   added to the Miri step, and the step fails if its filter matches no test. The `uring`
   backend's substitute is recorded in D6 ("C2 substitute"): the shared contract suite on both
   backends, drop and cancellation tests, and descriptor-leak checks. Since the S4 reviews,
   kernel-shared memory lives only in `AlignedBuf` and `Vec`, and one `uring` test that makes
   no system calls runs under Miri (D6).
5. **P2 scope.** P2's 5% regression gate applies on the fixed measurement machines of Phase 0
   item 9, which are still open (amendment A1). Until they exist, nightly criterion results on
   one shared runner are a trend that no one gates on. A Phase 1 item decides whether to gate on
   instruction counts (for example a Callgrind-based harness, which needs its own dependency
   ADR).
   *Amended by [ADR 0018](0018-measurement-rig.md):* Phase 0 item 9 uses short-lived cloud
   VMs, not fixed machines. The machine and method for P2's nightly gate are decided by a
   Phase 2 ADR, starting from paired runs on one VM and the noise the baseline rounds measure.
6. **Toolchains.** Stable is pinned in `rust-toolchain.toml`. Nightly (Miri, cargo-fuzz) is
   pinned to a dated release in `nightly.yml`, and cargo-nextest, cargo-llvm-cov and cargo-fuzz
   to exact versions. The Docker test image is pinned by digest and SHA-256.
7. **Licenses.** `libfuzzer-sys` is allowed `NCSA` (LLVM's permissive license) by a
   crate-specific exception. The fuzz harness is a test tool and never ships.
8. **SPDX scope.** The SPDX check covers Rust sources. Configuration files (TOML, JSON, YAML)
   carry a header where the format allows comments, but the check does not require one.

## Consequences

- **Kernel 6.1 floor.** It is tested only through the failure hooks of the startup probe and the
  `ftruncate` fallback, because hosted runners boot newer kernels. A nightly job on a 6.1 kernel
  (virtme-ng or QEMU) is a Phase 1 item.
- **Seccomp profile.** `docker/seccomp-columnite.json` is exercised only by local Docker runs. CI
  runs on the host.
- **Runner availability.** GitHub's hosted aarch64 Linux runners were free only for public
  repositories when this was written; check the current terms. If the
  repository is private, they need a paid plan or a self-hosted runner.
- **Runtime.** The PR pipeline uses a Rust build cache that only `main` writes, so pull requests
  cannot poison it. The pipeline takes roughly 20 to 40 minutes per architecture.

## EGM review

All five reviewers read the first draft of the workflows, `columnitectl` and the fuzz workspace:
`egm-design`, `egm-inventive-catalyst`, `egm-zoom-out`, `egm-implementation-readiness` and
`egm-codebase-details`.

**Folded in:**

- **cargo-deny.** It would have failed on workspace path dependencies (`allow-wildcard-paths`).
  Advisories moved to the nightly run, and the fuzz lockfile is now checked too.
- **Config round trip.**
  - The fuzz target's round-trip invariant was false for valid inputs.
  - `columnitectl`'s output was not valid configuration syntax.

  The fix is `Config::to_toml`, checked by a unit test, a proptest and the fuzz target. With
  it, `set` takes strings literally and sizes use the full `u64` range.
- **Lint and log levels.** `clippy.toml` now also bans the rest of `std::fs`. `LogLevel::as_str`
  replaces formatting through `Debug`.
- **Pipeline safety.**
  - Runs on `main` are never cancelled.
  - The aggregate required job and the `merge_group` triggers are in place.
  - The CLA bot has job-level permissions.
  - Checkouts set `persist-credentials: false`.
  - The lockfile is verified first (`cargo fetch --locked` in `xtask ci`), and the
    other jobs pass `--locked`.
- **Nightly reproducibility.**
  - Nightly and tool versions are pinned.
  - Miri's `rust-src` is installed.
  - Filters fail when they match no test.
  - Failure artifacts and an issue on failure.
  - The fuzz corpus is kept between runs.
- **Scope gaps.**
  - Cross-architecture trace check (item 3 above).
  - Portable-code coverage gate and macOS job.
  - C2 and P2 scope (items 4 and 5).
  - `columnitectl` pulled forward from Phase 1 is recorded as amendment A7.
  - The fuzz workspace builds in every PR.

**Not adopted:**

- **Committing a golden trace file.** One pinned digest over 1000 seeds gives the same check
  with nothing to regenerate.
- **Sharing CLI code between `columnite` and `columnitectl`.** Sharing would need an L0 helper for about
  20 lines.
- **SPDX headers in every configuration file.** See item 8.
