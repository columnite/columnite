# testing/bench

Benchmark drivers: TPC-C, ClickBench, CH-benCHmark and YCSB, each measuring a system's memory and
CPU in its own cgroup.

**Status:** not built yet. Phase 0 item 9 (the measurement harness and the PostgreSQL 19 and
ClickHouse baselines) needs two fixed measurement machines and is open; see amendment A1 in
[Phase 0 decisions](../../docs/design/04-phase-0-decisions.md) and the
[Phase 0 gate report](../../docs/gates/phase-0.md).

Micro-benchmarks of individual crates are separate: they live in each crate's `benches/`
directory and run with `cargo bench`.
