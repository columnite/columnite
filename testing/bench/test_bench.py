# SPDX-License-Identifier: AGPL-3.0-only
"""Unit tests for the measurement rig's pure logic: `python3 -m unittest`."""

import json
import unittest

import bench

GO_TPC_OUTPUT = """\
[2026-12-11 12:54:31] run worker 0 stopped due to timeout: exec SELECT ...
Finished
[{"Max(ms)":"71.3","Prefix":"[Summary] ","Operation":"DELIVERY","TPM":"7448.4","Sum(ms)":"9312.8","90th(ms)":"3.1","95th(ms)":"3.7","99.9th(ms)":"30.4","Takes(s)":"30.0","Count":"3718","Avg(ms)":"2.5","50th(ms)":"2.6","99th(ms)":"16.8"},{"50th(ms)":"1.6","90th(ms)":"2.1","95th(ms)":"2.1","Operation":"NEW_ORDER","Count":"41698","Sum(ms)":"64289.3","Avg(ms)":"1.5","99th(ms)":"5.8","99.9th(ms)":"27.3","Max(ms)":"67.1","Prefix":"[Summary] ","Takes(s)":"30.0","TPM":"83425.8"},{"50th(ms)":"3.1","99th(ms)":"3.7","Prefix":"[Summary] ","Takes(s)":"30.0","Count":"2","Sum(ms)":"6.6","90th(ms)":"3.7","95th(ms)":"3.7","99.9th(ms)":"3.7","Max(ms)":"3.7","Operation":"NEW_ORDER_ERR","TPM":"4.0","Avg(ms)":"3.1"}]
[{"tpmC":"83425.6","tpmTotal":"185196.0","efficiency":"324360.7%"}]
"""

MEMORY_STAT = """\
anon 104857600
file 524288000
kernel 8388608
kernel_stack 1048576
shmem 2097152
slab 4194304
"""


class Parsers(unittest.TestCase):
    def test_pins(self):
        pins = bench.parse_pins("# c\n\nA=1\nB = x@sha256:ab\n")
        self.assertEqual(pins, {"A": "1", "B": "x@sha256:ab"})

    def test_memory_stat_and_process_memory(self):
        stat = bench.parse_memory_stat(MEMORY_STAT)
        self.assertEqual(stat["file"], 524288000)
        self.assertEqual(bench.process_memory(stat), 104857600 + 2097152 + 8388608)

    def test_process_memory_without_kernel_entry(self):
        stat = {"anon": 10, "shmem": 1, "kernel_stack": 2, "slab": 3}
        self.assertEqual(bench.process_memory(stat), 16)

    def test_cpu_usage(self):
        self.assertEqual(bench.parse_cpu_usage_usec("usage_usec 1234\nuser_usec 1\n"), 1234)
        with self.assertRaises(ValueError):
            bench.parse_cpu_usage_usec("user_usec 1\n")

    def test_go_tpc(self):
        r = bench.parse_go_tpc(GO_TPC_OUTPUT)
        self.assertEqual(r["tpmC"], 83425.6)
        self.assertEqual(r["operations"]["NEW_ORDER"]["p99_ms"], 5.8)
        self.assertEqual(r["errors"], 2)

    def test_go_tpc_without_result(self):
        with self.assertRaises(ValueError):
            bench.parse_go_tpc("Finished\n[not json\n")

    def test_psql_timing(self):
        out = "Timing is on.\n42\nTime: 1234.500 ms (00:01.235)\n"
        self.assertAlmostEqual(bench.parse_psql_timing(out), 1.2345)
        with self.assertRaises(ValueError):
            bench.parse_psql_timing("42\n")

    def test_clickhouse_time(self):
        self.assertAlmostEqual(bench.parse_clickhouse_time("0.123\n"), 0.123)
        with self.assertRaises(ValueError):
            bench.parse_clickhouse_time("Code: 62. DB::Exception\n")

    def test_split_queries(self):
        self.assertEqual(bench.split_queries("SELECT 1;\n\nSELECT 2;\n"),
                         ["SELECT 1;", "SELECT 2;"])


class Metrics(unittest.TestCase):
    def test_hot_and_cold_totals(self):
        q = [[3.0, 1.0, 2.0], [5.0, 4.0, 3.0]]
        self.assertEqual(bench.hot_total(q), 4.0)
        self.assertEqual(bench.cold_total(q), 8.0)

    def test_failed_query_fails_the_total(self):
        self.assertIsNone(bench.hot_total([[1.0, None, 2.0]]))
        self.assertIsNone(bench.cold_total([[None, 1.0, 1.0]]))

    def test_cpu_counter_survives_restarts(self):
        c = bench.CpuCounter(100)
        for usage in (150, 400, 30, 90, 10):  # restarts after 400 and after 90
            c.update(usage)
        self.assertEqual(c.total_usec(), (400 - 100) + 90 + 10)

    def test_cpu_counter_without_restart(self):
        c = bench.CpuCounter(5)
        c.update(25)
        self.assertEqual(c.total_usec(), 20)

    def test_noise(self):
        self.assertAlmostEqual(bench.noise(100, 110), 10 / 105)
        self.assertEqual(bench.noise(0, 0), 0.0)

    def test_interleaved(self):
        self.assertEqual(bench.interleaved(("a", "b"), 3), ["a", "b", "b", "a", "a", "b"])
        self.assertEqual(bench.interleaved(("a", "b"), 1), ["a", "b"])


def step_cb(system, profile, hot):
    return {"benchmark": "clickbench", "system": system, "profile": profile, "version": "1",
            "rows": 1000, "data_size_bytes": 2048, "load": {"seconds": 3.0},
            "queries": [[1.0, hot, hot]], "hot_total_s": hot, "cold_total_s": 1.0,
            "window": {"process_memory_peak_bytes": 1 << 20, "cpu_seconds": 1.5},
            "errors": []}


def step_tpcc(profile, tpmc, ok=True):
    return {"benchmark": "tpcc", "system": "postgresql", "profile": profile, "version": "19",
            "warehouses": 2, "threads": 4, "tpmC": tpmc,
            "operations": {"NEW_ORDER": {"p99_ms": 5.0}}, "consistency_check": ok,
            "window": {"process_memory_peak_bytes": 1 << 30}}


class Summary(unittest.TestCase):
    def doc(self, group, steps, iid="1", **extra):
        env = {"role": "local", "gce": {"instance_id": iid}, "cpus": 2, "memory_kb": 1024}
        return {"group": group, "environment": env, "steps": steps, **extra}

    def test_summary_tables_and_noise(self):
        docs = [
            self.doc("clickbench-clickhouse", [step_cb("clickhouse", "default", 0.5)]),
            self.doc("clickbench-clickhouse.aa", [step_cb("clickhouse", "default", 0.55)],
                     aa_of="clickbench-clickhouse"),
            self.doc("tpcc-postgresql", [step_tpcc("default", 100.0), step_tpcc("default", 110.0),
                                         step_tpcc("tuned", 200.0, ok=False)]),
        ]
        out = bench.summarize(docs)
        self.assertIn("| clickhouse 1 | default | 1,000 | 0.50 s |", out)
        self.assertIn("| postgresql 19 | default | 2 | 4 | 105 | 2/2 | 9.5% |", out)
        self.assertIn("FAIL", out)
        self.assertIn("noise 9.5%", out)
        self.assertNotIn("different VMs", out)

    def test_summary_warns_on_mixed_vms_and_failures(self):
        docs = [self.doc("a", [], iid="1"), self.doc("b", [], iid="2", failed="boom")]
        out = bench.summarize(docs)
        self.assertIn("different VMs", out)
        self.assertIn("**b failed:** boom", out)

    def test_summary_is_json_safe_input(self):
        doc = self.doc("tpcc-postgresql", [step_tpcc("default", 1.0)])
        self.assertIn("tpmC", bench.summarize([json.loads(json.dumps(doc))]))


if __name__ == "__main__":
    unittest.main()
