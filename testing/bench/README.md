# testing/bench

The measurement rig for PostgreSQL, ClickHouse and, from Phase 2, Columnite: TPC-C (go-tpc) and
ClickBench, run on Google Cloud machines with each system's CPU and memory read from its own
cgroup. Method, machines, metrics and cost controls: [ADR 0018](../../docs/adr/0018-measurement-rig.md).

**Status:** being built (Phase 0 item 9).

Micro-benchmarks of individual crates are separate: they live in each crate's `benches/`
directory and run with `cargo bench`.
