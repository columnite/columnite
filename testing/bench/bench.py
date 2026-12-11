#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Columnite measurement rig (ADR 0018).

Runs comparison groups of TPC-C (go-tpc) and ClickBench against PostgreSQL and
ClickHouse in Docker, samples each system's cgroup, and writes one JSON file
per step. Standard library only, so it runs on a fresh VM and on a laptop.

Usage:
    bench.py round --role local|small|large --results DIR [--work DIR]
                   [--bucket gs://...] [--driver-host ssh://user@host]
    bench.py summary --results DIR
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import threading
import time
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve().parent
PG_PASSWORDLESS = ["-e", "POSTGRES_HOST_AUTH_METHOD=trust"]
QUERY_TIMEOUT_S = 600


# --------------------------------------------------------------------------
# Plans: what a round measures on each machine role.


@dataclass(frozen=True)
class TpccPlan:
    warehouses: int
    threads: int
    warmup: str
    duration: str
    runs_per_profile: int = 3


@dataclass(frozen=True)
class ClickBenchPlan:
    rows: int | None  # None: the full dataset (about 100 million rows)


@dataclass(frozen=True)
class RolePlan:
    clickbench: ClickBenchPlan
    tpcc: TpccPlan
    memory_limit_kb: int | None = None  # cgroup memory.max of each system container


PLANS = {
    "local": RolePlan(ClickBenchPlan(rows=1_000_000), TpccPlan(2, 4, "10s", "30s")),
    # n4a-highcpu-2 has 4 GB; the systems get 2 GB, the small-machine size.
    "small": RolePlan(ClickBenchPlan(rows=10_000_000), TpccPlan(10, 8, "2m", "10m"),
                      memory_limit_kb=2 * 1024 * 1024),
    "large": RolePlan(ClickBenchPlan(rows=None), TpccPlan(100, 64, "2m", "10m")),
}

PG_PROFILES = ("default", "tuned")

# Set by `round` from the role's plan; applied to every system container.
MEMORY_LIMIT_KB: int | None = None


def limit_args() -> list[str]:
    return [f"--memory={MEMORY_LIMIT_KB}k"] if MEMORY_LIMIT_KB else []


def interleaved(profiles: tuple[str, str], runs: int) -> list[str]:
    """Return an A B B A A B ... order with `runs` runs of each profile.

    Interleaving makes slow drift (neighbours, disk state) affect both sides
    equally (ADR 0018, section 4).
    """
    a, b = profiles
    order: list[str] = []
    pattern = [a, b, b, a]
    i = 0
    while order.count(a) < runs or order.count(b) < runs:
        p = pattern[i % 4]
        if order.count(p) < runs:
            order.append(p)
        i += 1
    return order


# --------------------------------------------------------------------------
# Parsers (unit-tested in test_bench.py).


def parse_pins(text: str) -> dict[str, str]:
    """Parse `KEY=value` lines, ignoring comments and blank lines."""
    pins = {}
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        key, _, value = line.partition("=")
        pins[key.strip()] = value.strip()
    return pins


def parse_memory_stat(text: str) -> dict[str, int]:
    """Parse cgroup v2 `memory.stat` into a dict of byte counts."""
    out = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[1].isdigit():
            out[parts[0]] = int(parts[1])
    return out


def process_memory(stat: dict[str, int]) -> int:
    """Memory that belongs to the system itself: anon + shmem + kernel.

    File cache is excluded: it grows with the data read, not with the system
    (ADR 0018, section 4). Older kernels lack `kernel`; then the kernel stack
    and slab entries are summed instead.
    """
    kernel = stat.get("kernel")
    if kernel is None:
        kernel = stat.get("kernel_stack", 0) + stat.get("slab", 0)
    return stat.get("anon", 0) + stat.get("shmem", 0) + kernel


def parse_cpu_usage_usec(text: str) -> int:
    """Return `usage_usec` from cgroup v2 `cpu.stat`."""
    for line in text.splitlines():
        if line.startswith("usage_usec"):
            return int(line.split()[1])
    raise ValueError("cpu.stat has no usage_usec")


def parse_go_tpc(output: str) -> dict:
    """Extract tpmC and per-transaction latencies from go-tpc `--output json`.

    go-tpc prints JSON arrays on their own lines: one with per-operation
    summaries and one with `tpmC`. The last summary block wins.
    """
    ops: dict[str, dict] = {}
    tpmc = None
    for line in output.splitlines():
        line = line.strip()
        if not line.startswith("[{"):
            continue
        try:
            rows = json.loads(line)
        except json.JSONDecodeError:
            continue
        for row in rows:
            if "tpmC" in row:
                tpmc = float(row["tpmC"])
            elif "Operation" in row and row.get("Prefix", "").startswith("[Summary]"):
                ops[row["Operation"]] = {
                    "count": int(row["Count"]),
                    "tpm": float(row["TPM"]),
                    "p50_ms": float(row["50th(ms)"]),
                    "p99_ms": float(row["99th(ms)"]),
                }
    if tpmc is None:
        raise ValueError("go-tpc output has no tpmC")
    errors = sum(v["count"] for k, v in ops.items() if k.endswith("_ERR"))
    return {"tpmC": tpmc, "operations": ops, "errors": errors}


def parse_psql_timing(output: str) -> float:
    """Return seconds from the last `Time: N ms` line of psql `\\timing`."""
    times = re.findall(r"Time:\s+([0-9]+(?:\.[0-9]+)?) ms", output)
    if not times:
        raise ValueError("no timing in psql output")
    return float(times[-1]) / 1000.0


def parse_clickhouse_time(stderr: str) -> float:
    """Return seconds from clickhouse-client `--time` (last number on stderr)."""
    nums = re.findall(r"^\s*([0-9]+(?:\.[0-9]+)?)\s*$", stderr, re.MULTILINE)
    if not nums:
        raise ValueError("no timing in clickhouse-client output")
    return float(nums[-1])


def split_queries(text: str) -> list[str]:
    """ClickBench `queries.sql`: one query per line."""
    return [q.strip() for q in text.splitlines() if q.strip()]


def hot_total(queries: list[list[float | None]]) -> float | None:
    """ClickBench hot total: sum over queries of the best of runs 2 and 3.

    None when any query failed: a failed query is published, never dropped.
    """
    total = 0.0
    for runs in queries:
        hot = [t for t in runs[1:] if t is not None]
        if len(hot) != len(runs[1:]) or not hot:
            return None
        total += min(hot)
    return total


def cold_total(queries: list[list[float | None]]) -> float | None:
    """Sum of the cold (first) run of every query; None if any failed."""
    if any(r[0] is None for r in queries):
        return None
    return sum(r[0] for r in queries)


class CpuCounter:
    """CPU time across container restarts.

    A restart (cold runs) starts a new cgroup whose `usage_usec` begins at
    zero. A reading lower than the previous one therefore means a restart: the
    time up to the last reading is kept and counting continues from zero.
    Time between the last reading before a restart and the restart is lost,
    which is at most one sampling interval per restart.
    """

    def __init__(self, first: int):
        self.base = 0
        self.last = first
        self.first = first

    def update(self, usage: int) -> None:
        if usage < self.last:
            self.base += self.last
        self.last = usage

    def total_usec(self) -> int:
        return self.base + self.last - self.first


def noise(a: float, b: float) -> float:
    """Relative difference of an A/A pair: |a - b| / mean."""
    mean = (a + b) / 2
    return abs(a - b) / mean if mean else 0.0


# --------------------------------------------------------------------------
# Processes and Docker.


def sh(cmd: list[str], *, input: str | None = None, timeout: float | None = None,
       check: bool = True) -> subprocess.CompletedProcess:
    log("$ " + " ".join(cmd))
    return subprocess.run(cmd, input=input, text=True, capture_output=True,
                          timeout=timeout, check=check)


def log(msg: str) -> None:
    print(time.strftime("%H:%M:%S ") + msg, file=sys.stderr, flush=True)


class Docker:
    """Runs Docker commands, locally or on a remote host (`ssh://...`)."""

    def __init__(self, host: str | None = None):
        self.prefix = ["docker"] + (["--host", host] if host else [])

    def __call__(self, *args: str, **kw) -> subprocess.CompletedProcess:
        return sh(self.prefix + list(args), **kw)


def cgroup_read(docker: Docker, container: str, name: str) -> str:
    """Read a cgroup v2 file of a container.

    On a Linux host the file is read directly; elsewhere (Docker Desktop) from
    inside the container, whose /sys/fs/cgroup is its own cgroup namespace.
    """
    cid = docker("inspect", "-f", "{{.Id}}", container).stdout.strip()
    host_path = Path(f"/sys/fs/cgroup/system.slice/docker-{cid}.scope/{name}")
    if host_path.exists():
        return host_path.read_text()
    return docker("exec", container, "cat", f"/sys/fs/cgroup/{name}").stdout


class Sampler:
    """Samples a container's cgroup once a second over a measured window."""

    def __init__(self, docker: Docker, container: str, interval: float = 1.0):
        self.docker, self.container, self.interval = docker, container, interval
        self.peak_process = 0
        self.peak_file = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def _sample(self) -> None:
        self.cpu.update(parse_cpu_usage_usec(cgroup_read(self.docker, self.container,
                                                         "cpu.stat")))
        stat = parse_memory_stat(cgroup_read(self.docker, self.container, "memory.stat"))
        self.peak_process = max(self.peak_process, process_memory(stat))
        self.peak_file = max(self.peak_file, stat.get("file", 0))

    def _run(self) -> None:
        while not self._stop.wait(self.interval):
            try:
                self._sample()
            except subprocess.CalledProcessError:
                pass  # the container is restarting (cold runs)

    def __enter__(self) -> "Sampler":
        self.cpu = CpuCounter(parse_cpu_usage_usec(
            cgroup_read(self.docker, self.container, "cpu.stat")))
        self.t0 = time.monotonic()
        self._sample()
        self._thread.start()
        return self

    def __exit__(self, *exc) -> None:
        self._stop.set()
        self._thread.join()
        self.seconds = time.monotonic() - self.t0
        try:
            self._sample()
        except subprocess.CalledProcessError:
            pass
        self.cpu_seconds = self.cpu.total_usec() / 1e6

    def result(self) -> dict:
        return {
            "seconds": round(self.seconds, 3),
            "cpu_seconds": None if self.cpu_seconds is None else round(self.cpu_seconds, 3),
            "process_memory_peak_bytes": self.peak_process,
            "file_cache_peak_bytes": self.peak_file,
        }


def drop_caches(docker: Docker, pins: dict) -> None:
    docker("run", "--rm", "--privileged", pins["ALPINE_IMAGE"], "sh", "-c",
           "sync; echo 3 > /proc/sys/vm/drop_caches")


def wait_until(fn, what: str, timeout: float = 300, every: float = 1.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if fn():
                return
        except subprocess.CalledProcessError:
            pass
        time.sleep(every)
    raise TimeoutError(f"timed out waiting for {what}")


# --------------------------------------------------------------------------
# Systems.


@dataclass
class Postgres:
    docker: Docker
    pins: dict
    data_dir: Path
    profile: str
    name: str = "bench-postgres"
    network: str = "bench"
    publish: str | None = None  # "ip:port" for a driver on another VM
    mounts: list[str] = field(default_factory=list)

    def settings(self) -> list[str]:
        if self.profile == "default":
            text = (HERE / "systems/postgresql/default.conf").read_text()
        else:
            mem_kb, threads = machine_memory_kb(), os.cpu_count() or 1
            text = sh([str(HERE / "systems/postgresql/tuned.sh"), str(mem_kb),
                       str(threads)]).stdout
        args = []
        for line in text.splitlines():
            line = line.split("#", 1)[0].strip()
            if line:
                key, _, value = line.partition("=")
                args += ["-c", f"{key.strip()}={value.strip()}"]
        return args

    def start(self) -> None:
        self.docker("rm", "-f", self.name, check=False)
        cmd = ["run", "-d", "--name", self.name, "--network", self.network,
               "--shm-size=1g", *limit_args(), *PG_PASSWORDLESS,
               "-v", f"{self.data_dir}:/var/lib/postgresql"]
        for m in self.mounts:
            cmd += ["-v", m]
        if self.publish:
            cmd += ["-p", self.publish]
        self.docker(*cmd, self.pins["POSTGRES_IMAGE"], "postgres", *self.settings())
        wait_until(lambda: self.docker("exec", self.name, "pg_isready", "-U", "postgres",
                                       check=False).returncode == 0, "postgres")
        # pg_isready answers during the init script's temporary server; wait for
        # the real one to accept a query.
        wait_until(lambda: self.psql("postgres", "SELECT 1", check=False).returncode == 0,
                   "postgres query")

    def restart(self) -> None:
        self.docker("restart", self.name)
        wait_until(lambda: self.psql("postgres", "SELECT 1", check=False).returncode == 0,
                   "postgres restart")

    def stop(self) -> None:
        self.docker("rm", "-f", self.name, check=False)

    def psql(self, db: str, sql: str, check: bool = True, timeout: float | None = None):
        return self.docker("exec", "-i", self.name, "psql", "-U", "postgres", "-v",
                           "ON_ERROR_STOP=1", "-At", db, input=sql, check=check,
                           timeout=timeout)

    def version(self) -> str:
        # "19.0 (Debian 19.0-2.pgdg13+1)" -> "19.0"
        return self.psql("postgres", "SHOW server_version").stdout.split()[0]


@dataclass
class ClickHouse:
    docker: Docker
    pins: dict
    data_dir: Path
    name: str = "bench-clickhouse"
    network: str = "bench"
    mounts: list[str] = field(default_factory=list)
    profile: str = "default"

    def start(self) -> None:
        self.docker("rm", "-f", self.name, check=False)
        cmd = ["run", "-d", "--name", self.name, "--network", self.network,
               "--ulimit", "nofile=262144:262144", *limit_args(),
               "-e", "CLICKHOUSE_SKIP_USER_SETUP=1",
               "-v", f"{self.data_dir}:/var/lib/clickhouse",
               "-v", f"{HERE / 'systems/clickhouse/default.yaml'}:"
                     "/etc/clickhouse-server/config.d/columnite-bench.yaml:ro"]
        for m in self.mounts:
            cmd += ["-v", m]
        self.docker(*cmd, self.pins["CLICKHOUSE_IMAGE"])
        self._wait()

    def _wait(self) -> None:
        wait_until(lambda: self.query("SELECT 1", check=False).returncode == 0,
                   "clickhouse")

    def restart(self) -> None:
        self.docker("restart", self.name)
        self._wait()

    def stop(self) -> None:
        self.docker("rm", "-f", self.name, check=False)

    def query(self, sql: str, check: bool = True, timeout: float | None = None,
              extra: tuple[str, ...] = ()):
        return self.docker("exec", "-i", self.name, "clickhouse-client", *extra,
                           input=sql, check=check, timeout=timeout)

    def version(self) -> str:
        return self.query("SELECT version()").stdout.strip()


def machine_memory_kb() -> int:
    """Memory available to the systems: the role's cap, else the machine's."""
    if MEMORY_LIMIT_KB:
        return MEMORY_LIMIT_KB
    try:
        for line in Path("/proc/meminfo").read_text().splitlines():
            if line.startswith("MemTotal:"):
                return int(line.split()[1])
    except OSError:
        pass
    # Docker Desktop: ask the VM.
    out = sh(["docker", "info", "--format", "{{.MemTotal}}"]).stdout.strip()
    return int(out) // 1024


# --------------------------------------------------------------------------
# Environment recorded with every result.


def gce_metadata(path: str) -> str | None:
    req = urllib.request.Request(
        f"http://metadata.google.internal/computeMetadata/v1/{path}",
        headers={"Metadata-Flavor": "Google"})
    try:
        with urllib.request.urlopen(req, timeout=1) as r:
            return r.read().decode()
    except OSError:
        return None


def environment(docker: Docker, pins: dict) -> dict:
    cpu = ""
    try:
        cpu = sh(["sh", "-c", "lscpu | grep -E '^(Model name|Vendor ID)' | head -2"],
                 check=False).stdout.strip()
    except FileNotFoundError:
        pass
    return {
        "host": platform.node(),
        "kernel": platform.release(),
        "arch": platform.machine(),
        "cpu": cpu or platform.processor(),
        "cpus": os.cpu_count(),
        "memory_kb": machine_memory_kb(),
        "docker": docker("version", "--format", "{{.Server.Version}}").stdout.strip(),
        "gce": {
            "instance_id": gce_metadata("instance/id"),
            "machine_type": (gce_metadata("instance/machine-type") or "").rsplit("/", 1)[-1] or None,
            "zone": (gce_metadata("instance/zone") or "").rsplit("/", 1)[-1] or None,
        },
        "pins": pins,
        "columnite_commit": sh(["git", "-C", str(HERE), "rev-parse", "HEAD"],
                               check=False).stdout.strip() or None,
    }


def calibration(docker: Docker, pins: dict, work: Path) -> dict:
    """A short disk and CPU fingerprint of the VM, taken before measuring."""
    probe = work / "calibration"
    probe.mkdir(parents=True, exist_ok=True)
    script = (
        "apk add -q fio >/dev/null && "
        "fio --name=fsync --directory=/probe --rw=write --bs=8k --size=64m "
        "--fsync=1 --output-format=json && "
        "fio --name=seq --directory=/probe --rw=read --bs=1m --size=1g --direct=1 "
        "--output-format=json"
    )
    out = docker("run", "--rm", "-v", f"{probe}:/probe", pins["ALPINE_IMAGE"], "sh", "-c",
                 script, timeout=900, check=False)
    result: dict = {"ok": out.returncode == 0}
    docs = re.findall(r"^\{.*?^\}", out.stdout, re.MULTILINE | re.DOTALL)
    try:
        fsync, seq = (json.loads(d)["jobs"][0] for d in docs[:2])
        result["fsync_p99_us"] = fsync["sync"]["lat_ns"]["percentile"].get(
            "99.000000", 0) / 1000
        result["seq_read_mib_s"] = seq["read"]["bw"] / 1024
    except (ValueError, KeyError, IndexError):
        result["ok"] = False
    t0 = time.monotonic()
    docker("run", "--rm", pins["ALPINE_IMAGE"], "sh", "-c",
           "i=0; while [ $i -lt 2000000 ]; do i=$((i+1)); done")
    result["cpu_loop_s"] = round(time.monotonic() - t0, 3)
    shutil.rmtree(probe, ignore_errors=True)
    return result


# --------------------------------------------------------------------------
# ClickBench.


def clickbench_file(pins: dict, work: Path, system_dir: str, name: str) -> str:
    cache = work / "clickbench" / system_dir / name
    if not cache.exists():
        cache.parent.mkdir(parents=True, exist_ok=True)
        url = (f"https://raw.githubusercontent.com/ClickHouse/ClickBench/"
               f"{pins['CLICKBENCH_COMMIT']}/{system_dir}/{name}")
        with urllib.request.urlopen(url, timeout=60) as r:
            cache.write_bytes(r.read())
    return cache.read_text()


def clickbench_data(pins: dict, work: Path, rows: int | None) -> Path:
    """The first `rows` rows of ClickBench's hits.tsv (all rows when None)."""
    name = "hits.tsv" if rows is None else f"hits_{rows}.tsv"
    path = work / "data" / name
    if path.exists():
        return path
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".part")
    head = "" if rows is None else f" | head -n {rows}"
    sh(["sh", "-c", f"curl -fsSL --retry 5 '{pins['CLICKBENCH_DATA_URL']}' | gzip -dc"
                    f"{head} > '{tmp}'"], timeout=6 * 3600)
    tmp.rename(path)
    return path


def run_clickbench_queries(system, queries: list[str], run_one, docker: Docker,
                           pins: dict) -> tuple[list[list[float | None]], list[str]]:
    """Three runs per query; the first is cold (restart + drop caches)."""
    times: list[list[float | None]] = []
    errors: list[str] = []
    for i, q in enumerate(queries):
        system.restart()
        drop_caches(docker, pins)
        runs: list[float | None] = []
        for _ in range(3):
            try:
                runs.append(run_one(q))
            except (subprocess.CalledProcessError, subprocess.TimeoutExpired,
                    ValueError) as e:
                runs.append(None)
                errors.append(f"Q{i}: {type(e).__name__}: {str(e)[:200]}")
        times.append(runs)
        log(f"Q{i}: {runs}")
    return times, errors


def clickbench_postgres(ctx: "Ctx", plan: ClickBenchPlan) -> list[dict]:
    """Load once, then measure each PostgreSQL profile on the same data."""
    data = clickbench_data(ctx.pins, ctx.work, plan.rows)
    pg = Postgres(ctx.docker, ctx.pins, ctx.work / "pg-clickbench", "default",
                  mounts=[f"{data.parent}:/data:ro"])
    reset_dir(ctx.docker, ctx.pins, pg.data_dir)
    create = clickbench_file(ctx.pins, ctx.work, "postgresql", "create.sql")
    queries = split_queries(clickbench_file(ctx.pins, ctx.work, "postgresql", "queries.sql"))
    pg.start()
    pg.psql("postgres", "CREATE DATABASE test")
    pg.psql("test", create)
    with Sampler(ctx.docker, pg.name) as load:
        pg.psql("test", f"BEGIN; TRUNCATE hits; COPY hits FROM '/data/{data.name}' "
                        "WITH (FREEZE); COMMIT;", timeout=8 * 3600)
        pg.psql("test", "VACUUM ANALYZE hits", timeout=4 * 3600)
    size = int(pg.psql("test", "SELECT pg_total_relation_size('hits')").stdout)
    rows = int(pg.psql("test", "SELECT count(*) FROM hits").stdout)
    pg.psql("postgres", "CHECKPOINT")
    results = []
    for profile in PG_PROFILES:
        pg.profile = profile
        pg.start()

        def one(q: str) -> float:
            out = pg.psql("test", "\\timing on\n" + q, timeout=QUERY_TIMEOUT_S)
            return parse_psql_timing(out.stdout)

        with Sampler(ctx.docker, pg.name) as window:
            times, errors = run_clickbench_queries(pg, queries, one, ctx.docker, ctx.pins)
        results.append({
            "benchmark": "clickbench", "system": "postgresql", "profile": profile,
            "version": pg.version(), "rows": rows, "data_size_bytes": size,
            "load": load.result() | {"durability": "fsync on (PostgreSQL default)"},
            "queries": times, "hot_total_s": hot_total(times),
            "cold_total_s": cold_total(times), "window": window.result(),
            "errors": errors,
        })
    pg.stop()
    return results


def clickbench_clickhouse(ctx: "Ctx", plan: ClickBenchPlan) -> list[dict]:
    data = clickbench_data(ctx.pins, ctx.work, plan.rows)
    ch = ClickHouse(ctx.docker, ctx.pins, ctx.work / "ch-clickbench",
                    mounts=[f"{data.parent}:/data:ro"])
    reset_dir(ctx.docker, ctx.pins, ch.data_dir)
    create = clickbench_file(ctx.pins, ctx.work, "clickhouse", "create.sql")
    queries = split_queries(clickbench_file(ctx.pins, ctx.work, "clickhouse", "queries.sql"))
    ch.start()
    ch.query(create)
    with Sampler(ctx.docker, ch.name) as load:
        ch.query(f"INSERT INTO hits FROM INFILE '/data/{data.name}' FORMAT TSV",
                 timeout=4 * 3600)
    merges = quiesce_clickhouse(ch)
    size = int(ch.query("SELECT total_bytes FROM system.tables WHERE name = 'hits'"
                        ).stdout.strip())
    rows = int(ch.query("SELECT count() FROM hits").stdout.strip())

    def one(q: str) -> float:
        out = ch.query(q, timeout=QUERY_TIMEOUT_S, extra=("--time", "--format=Null"))
        return parse_clickhouse_time(out.stderr)

    with Sampler(ctx.docker, ch.name) as window:
        times, errors = run_clickbench_queries(ch, queries, one, ctx.docker, ctx.pins)
    result = {
        "benchmark": "clickbench", "system": "clickhouse", "profile": "default",
        "version": ch.version(), "rows": rows, "data_size_bytes": size,
        "load": load.result() | {"durability": "no fsync of inserted parts (ClickHouse default)"},
        "merges_settled": merges, "queries": times, "hot_total_s": hot_total(times),
        "cold_total_s": cold_total(times), "window": window.result(), "errors": errors,
    }
    ch.stop()
    return [result]


def quiesce_clickhouse(ch: ClickHouse, timeout: float = 600) -> bool:
    try:
        wait_until(lambda: ch.query("SELECT count() FROM system.merges").stdout.strip() == "0",
                   "clickhouse merges", timeout=timeout, every=5)
        return True
    except TimeoutError:
        return False


# --------------------------------------------------------------------------
# TPC-C.


def go_tpc(ctx: "Ctx", plan: TpccPlan, host: str, *args: str, timeout: float | None = None):
    driver = ctx.driver
    net = ["--network", "host"] if ctx.driver_host else ["--network", "bench"]
    return driver("run", "--rm", *net, "columnite-bench/go-tpc", "tpcc", "-d", "postgres",
                  "-H", host, "-P", "5432", "-U", "postgres", "-D", "tpcc",
                  "--conn-params", "sslmode=disable", "--warehouses", str(plan.warehouses),
                  *args, timeout=timeout, check=False)


def tpcc_postgres(ctx: "Ctx", plan: TpccPlan) -> list[dict]:
    publish = f"{ctx.db_ip}:5432:5432" if ctx.driver_host else None
    host = ctx.db_ip if ctx.driver_host else "bench-postgres"
    pg = Postgres(ctx.docker, ctx.pins, ctx.work / "pg-tpcc", "default", publish=publish)
    snap = ctx.work / "pg-tpcc.snapshot"
    reset_dir(ctx.docker, ctx.pins, pg.data_dir)
    pg.start()
    pg.psql("postgres", "CREATE DATABASE tpcc")
    prep = go_tpc(ctx, plan, host, "prepare", "-T", str(min(plan.threads, 16)),
                  timeout=6 * 3600)
    if prep.returncode != 0:
        raise RuntimeError("go-tpc prepare failed: " + prep.stderr[-2000:])
    pg.psql("tpcc", "CHECKPOINT")
    pg.psql("tpcc", "VACUUM ANALYZE", timeout=3600)
    pg.psql("tpcc", "CHECKPOINT")
    pg.stop()
    copy_dir(ctx.docker, ctx.pins, pg.data_dir, snap)

    results = []
    for n, profile in enumerate(interleaved(PG_PROFILES, plan.runs_per_profile)):
        copy_dir(ctx.docker, ctx.pins, snap, pg.data_dir)
        pg.profile = profile
        pg.start()
        go_tpc(ctx, plan, host, "run", "-T", str(plan.threads), "--time", plan.warmup,
               "--output", "json")
        with Sampler(ctx.docker, pg.name) as window:
            run = go_tpc(ctx, plan, host, "run", "-T", str(plan.threads), "--time",
                         plan.duration, "--output", "json")
        check = go_tpc(ctx, plan, host, "check", timeout=3600)
        try:
            parsed = parse_go_tpc(run.stdout)
        except ValueError as e:
            parsed = {"tpmC": None, "error": str(e), "stderr": run.stderr[-2000:]}
        results.append({
            "benchmark": "tpcc", "system": "postgresql", "profile": profile, "run": n,
            "version": pg.version(), "warehouses": plan.warehouses,
            "threads": plan.threads, "warmup": plan.warmup, "duration": plan.duration,
            "isolation": pg.psql("tpcc", "SHOW default_transaction_isolation").stdout.strip(),
            **parsed, "consistency_check": check.returncode == 0,
            "window": window.result(),
        })
        log(f"tpcc {profile} run {n}: tpmC {parsed.get('tpmC')}")
        pg.stop()
    return results


# --------------------------------------------------------------------------
# Data directories (owned by container users, so handled in a container).


def reset_dir(docker: Docker, pins: dict, path: Path) -> None:
    path.mkdir(parents=True, exist_ok=True)
    docker("run", "--rm", "-v", f"{path}:/d", pins["ALPINE_IMAGE"], "sh", "-c",
           "rm -rf /d/* /d/.[!.]* 2>/dev/null; true")


def copy_dir(docker: Docker, pins: dict, src: Path, dst: Path) -> None:
    dst.mkdir(parents=True, exist_ok=True)
    docker("run", "--rm", "-v", f"{src}:/src:ro", "-v", f"{dst}:/dst", pins["ALPINE_IMAGE"],
           "sh", "-c", "rm -rf /dst/* /dst/.[!.]* 2>/dev/null; cp -a /src/. /dst/",
           timeout=3600)


# --------------------------------------------------------------------------
# Rounds.


@dataclass
class Ctx:
    docker: Docker
    driver: Docker
    driver_host: str | None
    db_ip: str | None
    pins: dict
    work: Path
    results: Path
    bucket: str | None
    env: dict


GROUPS = {
    "clickbench-postgresql": lambda ctx, plan: clickbench_postgres(ctx, plan.clickbench),
    "clickbench-clickhouse": lambda ctx, plan: clickbench_clickhouse(ctx, plan.clickbench),
    "tpcc-postgresql": lambda ctx, plan: tpcc_postgres(ctx, plan.tpcc),
}


def write_result(ctx: Ctx, name: str, steps: list[dict], extra: dict | None = None) -> None:
    doc = {"group": name, "environment": ctx.env, "steps": steps, **(extra or {})}
    path = ctx.results / f"{name}.json"
    path.write_text(json.dumps(doc, indent=2) + "\n")
    if ctx.bucket:
        sh(["gcloud", "storage", "cp", str(path), f"{ctx.bucket}/{path.name}"])


def group_done(ctx: Ctx, name: str) -> bool:
    if (ctx.results / f"{name}.json").exists():
        return True
    if ctx.bucket:
        r = sh(["gcloud", "storage", "cp", f"{ctx.bucket}/{name}.json",
                str(ctx.results / f"{name}.json")], check=False)
        return r.returncode == 0
    return False


def cmd_round(args) -> int:
    pins = parse_pins((HERE / "pins.env").read_text())
    docker = Docker()
    driver = Docker(args.driver_host) if args.driver_host else docker
    work = Path(args.work).resolve()
    results = Path(args.results).resolve()
    work.mkdir(parents=True, exist_ok=True)
    results.mkdir(parents=True, exist_ok=True)
    docker("network", "create", "bench", check=False)
    driver("build", "-q", "-t", "columnite-bench/go-tpc",
           *[f"--build-arg={k}={pins[k]}" for k in ("GO_TPC_COMMIT", "GOLANG_IMAGE",
                                                     "DEBIAN_IMAGE")],
           str(HERE / "tpcc"), timeout=1800)
    env = environment(docker, pins) | {"role": args.role}
    if not group_done_named(results, args.bucket, "calibration"):
        env_cal = calibration(docker, pins, work)
        (results / "calibration.json").write_text(json.dumps(env_cal, indent=2) + "\n")
    env["calibration"] = json.loads((results / "calibration.json").read_text())
    ctx = Ctx(docker, driver, args.driver_host, args.db_ip, pins, work, results,
              args.bucket, env)
    plan = PLANS[args.role]
    global MEMORY_LIMIT_KB
    MEMORY_LIMIT_KB = plan.memory_limit_kb
    ctx.env["memory_limit_kb"] = MEMORY_LIMIT_KB
    names = args.groups or list(GROUPS)
    for name in names:
        if group_done(ctx, name):
            log(f"{name}: done, skipped")
            continue
        log(f"{name}: start")
        try:
            steps = GROUPS[name](ctx, plan)
            write_result(ctx, name, steps)
        except Exception as e:  # a failed group is a published result (P4)
            write_result(ctx, name, [], {"failed": f"{type(e).__name__}: {e}"})
            log(f"{name}: FAILED {e}")
    # A/A: repeat the first group to measure the round's noise.
    aa = f"{names[0]}.aa"
    if not group_done(ctx, aa):
        try:
            write_result(ctx, aa, GROUPS[names[0]](ctx, plan), {"aa_of": names[0]})
        except Exception as e:
            write_result(ctx, aa, [], {"aa_of": names[0], "failed": str(e)})
    return 0


def group_done_named(results: Path, bucket: str | None, name: str) -> bool:
    return (results / f"{name}.json").exists()


# --------------------------------------------------------------------------
# Summary.


def fmt_bytes(n: int | None) -> str:
    if n is None:
        return "-"
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if n < 1024:
            return f"{n:.0f} {unit}" if unit == "B" else f"{n:.1f} {unit}"
        n /= 1024
    return f"{n:.1f} PiB"


def fmt_s(x: float | None) -> str:
    return "failed" if x is None else f"{x:.2f} s"


def summarize(docs: list[dict]) -> str:
    """Markdown summary of one machine role's results."""
    lines: list[str] = []
    ids = {d["environment"].get("gce", {}).get("instance_id") for d in docs}
    env = docs[0]["environment"] if docs else {}
    lines.append(f"# Round results: {env.get('role', '?')}\n")
    lines.append(f"- Machine: {env.get('gce', {}).get('machine_type') or env.get('host')}, "
                 f"{env.get('cpus')} vCPU, {fmt_bytes((env.get('memory_kb') or 0) * 1024)}, "
                 f"{env.get('arch')}, kernel {env.get('kernel')}")
    lines.append(f"- CPU: {env.get('cpu', '').replace(chr(10), '; ')}")
    cal = env.get("calibration", {})
    lines.append(f"- Calibration: fsync p99 {cal.get('fsync_p99_us', '-')} µs, sequential read "
                 f"{cal.get('seq_read_mib_s', '-')} MiB/s, CPU loop {cal.get('cpu_loop_s', '-')} s")
    if len(ids) > 1:
        lines.append("- **Warning: results come from different VMs; groups are not comparable "
                     "with each other.**")
    lines.append("")

    by_name = {d["group"]: d for d in docs}
    cb = [s for d in docs if not d["group"].endswith(".aa") for s in d["steps"]
          if s.get("benchmark") == "clickbench"]
    if cb:
        lines += ["## ClickBench\n",
                  "| System | Profile | Rows | Hot total | Cold total | Load | Data size | "
                  "Process memory (queries) | CPU (queries) | Errors |",
                  "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |"]
        for s in cb:
            w = s["window"]
            lines.append(
                f"| {s['system']} {s['version']} | {s['profile']} | {s['rows']:,} | "
                f"{fmt_s(s['hot_total_s'])} | {fmt_s(s['cold_total_s'])} | "
                f"{s['load']['seconds']:.0f} s | {fmt_bytes(s['data_size_bytes'])} | "
                f"{fmt_bytes(w['process_memory_peak_bytes'])} | "
                f"{w['cpu_seconds']} s | {len(s['errors'])} |")
        lines.append("\nHot total: sum over the 43 queries of the best of runs 2 and 3. Load "
                     "times differ in durability and are not compared.\n")

    tp = [s for d in docs if not d["group"].endswith(".aa") for s in d["steps"]
          if s.get("benchmark") == "tpcc"]
    if tp:
        lines += ["## TPC-C (go-tpc)\n",
                  "| System | Profile | Warehouses | Threads | tpmC (median) | Runs | "
                  "Spread | New-order p99 | Process memory | Consistency |",
                  "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |"]
        for profile in PG_PROFILES:
            runs = [s for s in tp if s["profile"] == profile]
            vals = [s["tpmC"] for s in runs if s.get("tpmC") is not None]
            if not runs:
                continue
            med = statistics.median(vals) if vals else None
            spread = f"{(max(vals) - min(vals)) / med * 100:.1f}%" if vals and med else "-"
            p99 = statistics.median([s["operations"]["NEW_ORDER"]["p99_ms"] for s in runs
                                     if s.get("operations", {}).get("NEW_ORDER")] or [0])
            mem = max(s["window"]["process_memory_peak_bytes"] for s in runs)
            ok = all(s["consistency_check"] for s in runs)
            s0 = runs[0]
            lines.append(
                f"| postgresql {s0['version']} | {profile} | {s0['warehouses']} | "
                f"{s0['threads']} | {med:,.0f} | {len(vals)}/{len(runs)} | {spread} | "
                f"{p99:.1f} ms | {fmt_bytes(mem)} | {'pass' if ok else 'FAIL'} |"
                if med is not None else f"| postgresql | {profile} | - | - | failed | 0 | - | - | - | - |")
        lines.append("")

    aa = [d for d in docs if d["group"].endswith(".aa")]
    if aa:
        lines += ["## Noise (A/A)\n"]
        for d in aa:
            first = by_name.get(d.get("aa_of"))
            if not first or not d["steps"] or not first["steps"]:
                lines.append(f"- {d['group']}: not available")
                continue
            for a, b in zip(first["steps"], d["steps"]):
                key = "hot_total_s" if a.get("benchmark") == "clickbench" else "tpmC"
                if a.get(key) and b.get(key):
                    lines.append(f"- {a['system']} {a['profile']} {key}: {a[key]:.2f} vs "
                                 f"{b[key]:.2f}, noise {noise(a[key], b[key]) * 100:.1f}%")
        lines.append("\nDifferences smaller than twice the noise are reported as no "
                     "measurable difference (ADR 0018).\n")

    failed = [d for d in docs if d.get("failed")]
    for d in failed:
        lines.append(f"- **{d['group']} failed:** {d['failed']}")
    return "\n".join(lines) + "\n"


def cmd_summary(args) -> int:
    docs = [json.loads(p.read_text()) for p in sorted(Path(args.results).glob("*.json"))
            if p.name != "calibration.json"]
    out = summarize(docs)
    (Path(args.results) / "summary.md").write_text(out)
    print(out)
    return 0


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("round", help="run a round's comparison groups on this machine")
    r.add_argument("--role", choices=sorted(PLANS), required=True)
    r.add_argument("--results", required=True)
    r.add_argument("--work", default="/var/tmp/columnite-bench")
    r.add_argument("--bucket", help="gs://bucket/prefix to store results in")
    r.add_argument("--driver-host", help="Docker host for the TPC-C driver (ssh://...)")
    r.add_argument("--db-ip", help="this VM's internal IP, for a remote driver")
    r.add_argument("--groups", nargs="*", choices=sorted(GROUPS))
    s = sub.add_parser("summary", help="write summary.md for a results directory")
    s.add_argument("--results", required=True)
    args = p.parse_args(argv)
    if args.cmd == "round" and args.driver_host and not args.db_ip:
        p.error("--driver-host needs --db-ip")
    return {"round": cmd_round, "summary": cmd_summary}[args.cmd](args)


if __name__ == "__main__":
    sys.exit(main())
