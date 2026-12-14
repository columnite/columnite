# testing/bench

The measurement rig for PostgreSQL, ClickHouse and, from Phase 2, Columnite: TPC-C (go-tpc) and
ClickBench, with each system's CPU and memory read from its own cgroup. Method, machines,
metrics and cost controls: [ADR 0018](../../docs/adr/0018-measurement-rig.md).

| File | Role |
| --- | --- |
| `bench.py` | Runs a round's comparison groups on one machine and writes `summary.md` |
| `test_bench.py` | Unit tests of its parsers and summary (`python3 -m unittest test_bench`) |
| `pins.env` | Image digests and the go-tpc and ClickBench commits every round uses |
| `systems/` | The `default` and `tuned` profiles of each system |
| `tpcc/Dockerfile` | Builds go-tpc from the pinned commit |
| `gcp/launch.sh` | Google Cloud: one-time setup, start a round, fetch results, check drift |
| `gcp/startup.sh` | Runs on each measurement VM at boot |

## On the development machine

Needs Docker and Python 3. Small data (1 million ClickBench rows, 2 TPC-C warehouses); the
numbers are indicative and never published as baselines.

```sh
cd testing/bench
python3 bench.py round --role local --results /tmp/bench-results --work /tmp/bench-work
python3 bench.py summary --results /tmp/bench-results
```

A round skips groups whose result file exists, so an interrupted round continues where it
stopped; `--groups` runs only the named groups.

## On Google Cloud

```sh
export BENCH_PROJECT=<project id>          # BENCH_ZONE defaults to us-central1-a
testing/bench/gcp/launch.sh setup          # once
testing/bench/gcp/launch.sh check          # the project matches what setup creates
testing/bench/gcp/launch.sh round          # large and small, at the current main commit
testing/bench/gcp/launch.sh status <round>
testing/bench/gcp/launch.sh fetch <round>  # into results/<round>/, then commit
```

Each VM deletes itself and its driver when its round ends, and Google Cloud deletes it after
12 hours at the latest. Results are kept in a versioned bucket the VMs can add to but not
change, and the committed copy in `results/` is the record.

## The storage engine alone

`engine/` is `columnite-bench`, which works on a data directory without a server, on Linux: it
loads rows in key order, verifies them, and measures commits and the memory of an empty
database (P1-D13).

```sh
cargo run --release -p columnite-bench -- load <dir> --rows 10000000
cargo run --release -p columnite-bench -- verify <dir> --rows 10000000
cargo run --release -p columnitectl -- check <dir>
```

Micro-benchmarks of individual crates are separate: they live in each crate's `benches/`
directory and run with `cargo bench`.
