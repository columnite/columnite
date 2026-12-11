# Changelog

All notable changes to Columnite are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/) as described in
[ADR 0016](docs/adr/0016-repository-and-organization.md): before 1.0, a minor version may
break compatibility, and the entry says how.

## [Unreleased]

### Added

- Phase 0 foundation: the workspace and its rule checks, `columnite-base`, the OS boundary
  `columnite-sys` with its deterministic simulation and `io_uring` backends, and the
  simulation runner. See the [Phase 0 gate report](docs/gates/phase-0.md).
