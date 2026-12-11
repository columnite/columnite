# ADR 0018: Measurement rig and baseline machines

- **Status:** Accepted
- **Date:** 2026-12-11
- **Source:** Phase 0 work item 9 and gate item 4 (amendment A1); benchmark strategy and
  reporting rules in [Research](../design/01-research.md); rules P2, P3, P4 and S1

## Context

Phase 0 asks for PostgreSQL 19 and ClickHouse measurements on two machines, one like
ClickBench's standard instance and one small machine, published in the repository. The
reporting rules (P3 and the research document) require one machine and one metric per claim,
the baseline measured by the project in the same run, the same durability on both sides,
default configuration, memory and CPU of each system in its own cgroup, and missed targets
published in the same detail (P4).

The maintainer pays for the machines, wants the cost low, and chose Google Cloud over AWS
(quotas and account rules) and Arm machines for price. The development machine (macOS)
cannot give reproducible numbers: Docker runs in a shared virtual machine and thermal and
background load vary.

## Decision

### 1. What the Phase 0 round is for

Every published Columnite claim re-measures PostgreSQL and ClickHouse in the same comparison
group (section 4), as P3 requires. The Phase 0 numbers are therefore **not the baseline behind
later claims**. The Phase 0 round:

- shows the rig works end to end on both machines;
- fixes the method: drivers, settings files, metrics, data sizes;
- publishes one reference round, including its measured noise.

That is what closes gate item 4.

### 2. Benchmarks and drivers

Drivers must run unchanged against Columnite later, which will speak the PostgreSQL protocol
but will not run PL/pgSQL. HammerDB was considered and rejected: its PostgreSQL TPC-C builds
`NEWORD`, `PAYMENT` and the other transactions as server-side PL/pgSQL procedures or functions
(`src/postgresql/pgoltp.tcl`).

| Benchmark | Driver (pinned) | Systems | Headline metric | Secondary |
| --- | --- | --- | --- | --- |
| TPC-C | go-tpc (`pingcap/go-tpc`, pinned commit), client-side SQL over the PostgreSQL protocol | PostgreSQL | tpmC (new-order transactions per minute) at a fixed warehouse count and connection count | p99 latency of new-order; CPU and memory |
| ClickBench (43 queries, `hits` table) | the ClickBench repository at a pinned commit: its queries and table definitions | ClickHouse, PostgreSQL | hot total: the sum over queries of the best of runs 2 and 3 | cold total; load time; data size; CPU and memory |

- **TPC-C correctness:** go-tpc's `check` command runs the TPC-C consistency conditions after
  every run, and a run that fails them is published as failed. Phase 2 uses the same check for
  its gate.
- **ClickHouse is not measured on TPC-C:** it is not a transactional system, and the
  transactional comparison the project claims is with PostgreSQL. PostgreSQL runs ClickBench
  because the research goal is two to three orders of magnitude over it on analytics.
- **Load time is not compared with ClickHouse:** ClickHouse does not fsync inserted parts by
  default, and Columnite will. Load time is reported, marked with each system's durability.
- **Left out for now, each with its first user:**
  - **YCSB and pgbench:** no gate uses them before Phase 2. They join the Phase 2 rig.
  - **CH-benCHmark:** go-tpc's `ch` workload, from Phase 3.
  - **DuckDB:** a ClickBench reference in the research table, added with Phase 3.

### 3. Configuration profiles

Each system runs in two profiles, and both are published:

- **`default`:** untouched, apart from what the driver needs. Every such change is listed in
  `testing/bench/systems/<system>/default.conf`. Examples: the connection limit, and
  `--shm-size` for PostgreSQL parallel query.
- **`tuned`:** a fixed tuning written by someone else, so the project does not tune its
  opponents by hand. For PostgreSQL that is ClickBench's own PostgreSQL settings, sized from
  the machine's memory and threads (`systems/postgresql/tuned.sh`, taken from the pinned
  ClickBench commit), used for both benchmarks.
- **ClickHouse:** sizes itself to the machine and has only `default`. Its one change is
  ClickBench's eager loading, which moves start-up work out of the cold-run timer.

Columnite is measured only in `default`, since its claim is that it needs no tuning. A
headline compares Columnite with the **better** of the competitor's two profiles.

### 4. Method

- **Comparison group.** All systems and profiles of one benchmark on one machine role,
  measured on **one VM**. TPC-C runs of the two profiles are interleaved (A, B, B, A, A, B),
  so slow drift affects both sides equally. ClickBench systems run one after the other, and
  the A/A step measures the drift. If the VM is lost, the whole group runs again. Every result records the
  VM's instance ID. The summary refuses to compare results from different instances.
- **Fresh state for every run.** The database is restored from a copy made after loading
  and quiescing before each TPC-C run:
  - **PostgreSQL quiescing:** `CHECKPOINT`, then `VACUUM ANALYZE`;
  - **ClickHouse quiescing:** wait until `system.merges` is empty.
- **Runs.** TPC-C: three runs of a fixed duration after a fixed ramp-up. The duration covers
  several of PostgreSQL's checkpoint cycles. ClickBench: its own rule, three runs per query.
- **Cold runs.** Before every cold run: `sync`, drop the page cache, and restart the server
  container. Restarting clears the buffers inside every system, not only the kernel's.
- **Memory.**
  - **Process memory:** the peak of `anon + shmem + kernel` from the container's
    `memory.stat`, sampled once a second over the measured window only.
  - **File cache:** reported separately, because it grows with the data read, not with the
    system.
  - **Load and measurement:** run in separate windows.
- **CPU.** The change in the container's `cpu.stat` over the measured window.
- **Noise.**
  - **A/A step:** each round ends by repeating its first step. Its difference is published as
    the round's noise floor.
  - **Measured differences:** a difference smaller than twice the noise floor is reported as
    "no measurable difference".
- **Driver placement.** The TPC-C driver runs on a separate VM in the same zone, one driver per
  database VM, so it never takes the database's CPU. The round trip between the VMs is
  measured and recorded. The ClickBench client (`clickhouse-client`, `psql`) is light and runs
  next to the server.
- **Failures are results.** Out-of-memory kills, query timeouts (a fixed per-query limit) and
  errors are recorded and published, never retried until they pass (P4).
- **Pinned and recorded with every result:**
  - the image digests, the driver commit, the ClickBench commit and the OS image;
  - the Docker version and the full `docker run` arguments;
  - the kernel, the CPU model, the zone and the instance ID;
  - the disk type with its provisioned IOPS and throughput;
  - a calibration taken at VM start: `fio` fsync latency and throughput, and a CPU loop.

### 5. Machines and cost

| Role | Machine | Notes |
| --- | --- | --- |
| Large | `n4a-highcpu-16`: 16 vCPU (Google Axion, Arm), 32 GB | the size of ClickBench's `c6a.4xlarge`; Hyperdisk Balanced data disk sized for ClickBench (500 GB) |
| Small | `n4a-highcpu-2` (2 vCPU, 4 GB), each system container capped at 2 GB (`memory.max`, which also bounds its file cache) | 2 GB follows the phase plan; the 1 GB category in the research document belongs to the Phase 5 mixed workload |
| Driver | `n4a-highcpu-4` | TPC-C driver only |

- **On-demand VMs.** A round is about 8 hours. Its estimated cost is **under $10**: about
  $4–5 for the large VM, under $1 each for the small and driver VMs, and about $1 for disks.
  Spot would save a few dollars a round, at the price of lost groups. Each group's results are
  stored in a bucket as soon as the group completes and completed groups are skipped, so a
  round can also run on spot with a flag. Rounds are few, so on-demand is the default.
- **Nothing outlives the round.**
  - **VMs:** every VM is created with `--max-run-duration=12h` and
    `--instance-termination-action=DELETE`.
  - **Disks:** they are deleted with the VM. No snapshots, images or static IPs are created.
  - **Final check:** the round's last step lists instances and disks and reports anything
    left.
  - **Budget:** a billing budget of $25 a month, with alerts.
- **One zone for the project,** recorded in the results; a change of zone is a recorded
  event.
- **Security.**
  - **Access:** VMs have no inbound firewall rules and no published ports; SSH goes through
    IAP.
  - **Service account:** a dedicated account may only write to the results bucket.
  - **Credentials:** none are stored in the repository or in CI.

### 6. How a round runs

The rig lives in `testing/bench/`:

- **`bench.py`:** runs the comparison groups on a VM and writes the summary. Python with the
  standard library only, so a fresh VM needs nothing else; its parsers and summary have unit
  tests (`test_bench.py`).
- **`gcp/startup.sh`:** runs on each VM at boot.
- **`gcp/launch.sh`:** runs on the maintainer's machine. It sets up the project once, creates
  the VMs of a round, and downloads the results.

The VMs run on their own. Results go to a Cloud Storage bucket in the same region, and a
generated summary is committed to `testing/bench/results/<round>/`.

The same scripts run on the development machine against local Docker, with small data. They
read the cgroup files from inside each container, which works on Docker Desktop too. Local
numbers are labelled "development machine, indicative" and never published as baselines.

A Rust tool, with tests and a stable result schema, comes with the Phase 2 nightly ADR, when
unattended nightly runs make it worth building.

### 7. Later decisions

- **Phase 2 ADR:** the nightly benchmark and P2's 5% rule. Its starting point:
  - paired runs of `main` against the last passing commit on the same VM;
  - a threshold set from the noise these rounds measure;
  - hardware instruction counts as a second, low-noise signal.
- **ADR 0014 point 5** tied P2 to the Phase 0 machines and is amended accordingly.
- **Columnite in the rig:**
  - its container gets the project's seccomp profile (`docker/seccomp-columnite.json`) and a
    raised memlock limit, so the `uring` backend can run;
  - the rig fails if Columnite reports any other backend.

## Options considered

- **HammerDB for TPC-C:** rejected; needs PL/pgSQL (section 2).
- **A Rust orchestrator now:** deferred to Phase 2. A standard-library Python script is enough
  for a few rounds a year, and unlike shell it can be unit tested.
- **Spot by default:** rejected for now; saves a few dollars a round and loses groups.
- **Local SSD instead of network disk:** network disk is what ClickBench's reference machine
  uses. For TPC-C it makes commit latency the disk's. Revisited with Columnite's first TPC-C
  numbers.
- **Sole-tenant nodes:** far too expensive for this use.
- **x86 machines (`c2d-highcpu-16`):** close in price on spot and dearer on demand. Arm is a
  first-class target of the project (CI runs on both architectures).
- **AWS:** ruled out by the maintainer.

## Consequences

- The maintainer creates a GCP project with billing, the budget and a bucket, and checks the
  N4A CPU quota of the region.
- Results are not comparable with ClickBench's published AWS x86 numbers. The project compares
  against PostgreSQL and ClickHouse measured in the same group.
- Every number can be reproduced from the repository and the recorded environment.

## EGM review

`egm-design`, `egm-zoom-out` and `egm-inventive-catalyst` reviewed the first draft (x86,
spot, a Rust tool, three benchmarks). Folded in:

- **design:**
  - the comparison group on one VM with instance IDs;
  - the defined memory metric (`anon + shmem + kernel`, file cache apart);
  - HammerDB replaced after confirming its PL/pgSQL dependency;
  - the driver on its own VM;
  - real cold runs (restart);
  - fresh state and quiescing;
  - metrics named per benchmark;
  - durability of load times;
  - the ClickBench settings made explicit as the `tuned` profile;
  - an options section;
  - pinned environment and calibration;
  - failures as results;
  - security and cost controls;
  - the ADR 0014 amendment.
- **zoom-out:**
  - the purpose of the Phase 0 round;
  - a small script instead of a Rust tool (Python rather than shell, for its tests);
  - YCSB deferred;
  - on-demand by default;
  - a stated cost per round and budget amount.
- **inventive:**
  - A/A noise measurement and the "twice the noise" rule;
  - interleaved systems;
  - `default` and `tuned` profiles with "better of the two" headlines;
  - the Phase 2 nightly design (paired commits, instruction counts).

Not adopted:

- a multi-VM calibration campaign now; the A/A data comes first;
- a GCP-to-AWS transfer function and a ClickBench leaderboard submission; the claims are
  in-round;
- a 1 GB tier in Phase 0 (Phase 5).

The maintainer chose Google Cloud and Arm (N4A) machines.
