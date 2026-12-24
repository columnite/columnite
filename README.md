# Columnite

Columnite is a single-node HTAP database written in Rust: transactions and analytics on the same
data, one binary, speaking the PostgreSQL wire protocol.

- **Storage:** PAX hot pages for fresh rows, compressed column blocks for cold data, MVCC with
  delta chains, a write-ahead log.
- **I/O:** its own thin runtime on `io_uring` with `O_DIRECT` (Linux only).
- **Execution:** one vectorized engine for both OLTP and analytical queries.
- **Extensions:** *gems*, WebAssembly or native plugins behind a stable interface.
- **Testing:** deterministic simulation. One seed controls scheduling, time, disk and
  network faults, and crashes, so every failure can be replayed.

[![pr](https://github.com/columnite/columnite-db/actions/workflows/pr.yml/badge.svg)](https://github.com/columnite/columnite-db/actions/workflows/pr.yml)
[![nightly](https://github.com/columnite/columnite-db/actions/workflows/nightly.yml/badge.svg)](https://github.com/columnite/columnite-db/actions/workflows/nightly.yml)
[![license: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-blue.svg)](LICENSE)

> **Status: pre-alpha, not usable yet; no releases.** Phase 0 (foundation): there is no SQL yet. This phase builds the workspace,
> the rules and their tooling, `columnite-base`, the OS boundary `columnite-sys` with its simulation
> and `io_uring` backends, and the simulation runner. See the
> [phase plan](docs/design/03-phase-plan.md) and the [Phase 0 gate](docs/gates/phase-0.md).

## Repository layout

```mermaid
flowchart TD
    subgraph L4["L4 · front ends"]
        server["columnite-server (binary)"]
        pgwire["columnite-pgwire"] --- http["columnite-http"] --- embedded["columnite-embedded"]
    end
    subgraph L3["L3 · session and extensions"]
        session["columnite-session"] --- gemhost["columnite-gem-host"] --- gemapi["columnite-gem-api"]
    end
    subgraph L2["L2 · query"]
        parser["parser · binder · plan · optimizer · functions · exec"]
    end
    subgraph L1["L1 · storage"]
        storage["buffer · wal · btree · encoding · hot · cold · txn · storage · catalog"]
    end
    subgraph L0["L0 · foundation"]
        crc["columnite-crc32c"] --- base["columnite-base"] --- sys["columnite-sys (sim | uring)"] --- types["columnite-types"]
    end
    L4 --> L3 --> L2 --> L1 --> L0
```

| Path | Contents |
| --- | --- |
| `crates/` | The 26 crates of the server, in layers L0–L4 (checked by `cargo xtask check-layers`) |
| `testing/sim` | `columnite-sim`: simulation scenarios, seed runner, `regressions.txt` |
| `xtask/` | Build tooling: CI pipeline, layer and SPDX checks, coverage gate |
| `docker/` | Linux test environment for the `io_uring` backend |
| `docs/design/` | Research, architecture and rules, phase plan, Phase 0 decisions (Turkish originals in `tr/`) |
| `docs/adr/` | Architecture decision records |
| `docs/` | Everything else: see the [documentation index](docs/README.md) |

## Development

Requirements: Rust (the pinned toolchain installs itself from `rust-toolchain.toml`),
`cargo-nextest`, `cargo-llvm-cov`, and Docker for the Linux backend.

```sh
cargo xtask ci            # fmt, clippy, tests, layer and SPDX checks, simulation, coverage ≥ 95%
cargo xtask docker-test   # the same on Linux, including the io_uring backend
cargo run -p columnite-sim --profile sim -- crash-durability --seeds 1000000
```

On macOS everything except the `io_uring` backend is developed and tested through the
simulation backend ([ADR 0011](docs/adr/0011-development-platform.md)).

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md). The engineering rules are in
[Architecture and rules](docs/design/02-architecture-and-rules.md); how the project is run is in
[GOVERNANCE.md](GOVERNANCE.md). Questions and ideas go to
[Discussions](https://github.com/columnite/columnite-db/discussions). Security issues:
[SECURITY.md](SECURITY.md). Everyone follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## License

The server and the official gems are licensed under the
[GNU Affero General Public License v3.0](LICENSE). The gem interface (`columnite-gem-api`) is
licensed under [Apache-2.0](LICENSE-APACHE). Gems that use only the gem interface are not
covered by the AGPL; see [GEM-EXCEPTION.md](GEM-EXCEPTION.md). Contributions require the
[CLA](CLA.md).
