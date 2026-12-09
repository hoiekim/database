"""Unit tests for bench/guard.py."""

from __future__ import annotations

import json
import re
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import guard  # noqa: E402


MIB = 1024 * 1024


def make_report(
    name: str,
    workloads: dict[str, tuple[float, float | None]],
    *,
    idle_mb: float = 4.0,
    peak_mb: float = 50.0,
    disk_mb: float = 100.0,
    cpu_s: float = 10.0,
    p99_us: dict[str, float | None] | None = None,
) -> dict:
    return {
        "name": name,
        "idle_memory_bytes": int(idle_mb * MIB),
        "memory_bytes": int(peak_mb * MIB),
        "peak_memory_bytes": int(peak_mb * MIB),
        "cpu_seconds": cpu_s,
        "disk_data_bytes": int(disk_mb * MIB),
        "disk_log_bytes": 0,
        "workloads": [
            {
                "name": wl_name,
                "ops": 10_000,
                "seconds": 10_000 / ops if ops > 0 else 0.0,
                "ops_per_sec": ops,
                "p50_us": 50.0,
                "p99_us": (p99_us or {}).get(wl_name, 150.0),
                "cpu_seconds": (cpu_us * 10_000 / 1e6) if cpu_us is not None else None,
                "cpu_us_per_op": cpu_us,
            }
            for wl_name, (ops, cpu_us) in workloads.items()
        ],
        "notes": [],
    }


class GuardTests(unittest.TestCase):
    def sample_config(self) -> dict:
        return {
            "ours_target": "database",
            "ref_target": "Postgres 16",
            "footprint": {
                "max_idle_memory_mb": 16.0,
                "max_peak_memory_mb": 128.0,
                "max_disk_data_mb": 1250.0,
                "max_cpu_ratio": 0.75,
            },
            "workloads": {
                "w1": {"min_ops_ratio": 1.0, "max_cpu_ratio": 1.0},
                "w2": {"min_ops_ratio": 2.0},
            },
        }

    def test_passes_without_retry_when_all_metrics_healthy(self) -> None:
        calls: list[tuple[str, list[str]]] = []

        def runner(only: str, workloads: list[str], _path: Path) -> dict:
            calls.append((only, list(workloads)))
            return {
                "reports": [
                    make_report("database", {"w1": (1200, 10.0), "w2": (2500, 20.0)}, cpu_s=6.0),
                    make_report("Postgres 16", {"w1": (1000, 15.0), "w2": (1000, 40.0)}, cpu_s=10.0),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", self.sample_config(), Path(tmp), runner, retries=2)
        self.assertTrue(outcome.passed)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0], ("ours,postgres", ["w1", "w2"]))
        self.assertTrue(all(r["samples"] == 1 for r in outcome.workload_rows))

    def test_median_of_3_passes_when_both_confirmation_retries_recover(self) -> None:
        calls: list[tuple[str, list[str]]] = []

        def runner(only: str, workloads: list[str], _path: Path) -> dict:
            calls.append((only, list(workloads)))
            if len(calls) == 1:
                # w2 dips below 2.0x on run0; w1 is healthy.
                return {
                    "reports": [
                        make_report("database", {"w1": (1200, 10.0), "w2": (1500, 20.0)}, cpu_s=6.0),
                        make_report("Postgres 16", {"w1": (1000, 15.0), "w2": (1000, 40.0)}, cpu_s=10.0),
                    ]
                }
            # Confirmation runs: 2.3x and 2.5x -> median([1.5, 2.3, 2.5]) = 2.3x >= 2.0x.
            ours_ops = 2300 if len(calls) == 2 else 2500
            return {
                "reports": [
                    make_report("database", {"w2": (ours_ops, 20.0)}, cpu_s=2.0),
                    make_report("Postgres 16", {"w2": (1000, 40.0)}, cpu_s=4.0),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", self.sample_config(), Path(tmp), runner, retries=2)
        self.assertTrue(outcome.passed)
        self.assertEqual(len(calls), 3)
        self.assertEqual(calls[1], ("ours,postgres", ["w2"]))
        self.assertEqual(calls[2], ("ours,postgres", ["w2"]))
        rows = {r["name"]: r for r in outcome.workload_rows}
        self.assertEqual(rows["w1"]["samples"], 1)
        self.assertEqual(rows["w2"]["samples"], 3)
        self.assertAlmostEqual(rows["w2"]["ops_ratio"], 2.3)

    def test_single_lucky_retry_cannot_mask_real_workload_regression(self) -> None:
        calls: list[tuple[str, list[str]]] = []

        def runner(only: str, workloads: list[str], _path: Path) -> dict:
            calls.append((only, list(workloads)))
            if len(calls) == 1:
                # w2 fails on run0 (1.5x < 2.0x).
                return {
                    "reports": [
                        make_report("database", {"w1": (1200, 10.0), "w2": (1500, 20.0)}, cpu_s=6.0),
                        make_report("Postgres 16", {"w1": (1000, 15.0), "w2": (1000, 40.0)}, cpu_s=10.0),
                    ]
                }
            # retry1 gets lucky (2.4x), retry2 fails (1.6x) -> median([1.5, 2.4, 1.6]) = 1.6x < 2.0x -> FAIL.
            ours_ops = 2400 if len(calls) == 2 else 1600
            return {
                "reports": [
                    make_report("database", {"w2": (ours_ops, 20.0)}, cpu_s=2.0),
                    make_report("Postgres 16", {"w2": (1000, 40.0)}, cpu_s=4.0),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", self.sample_config(), Path(tmp), runner, retries=2)
        self.assertFalse(outcome.passed)
        self.assertEqual(len(calls), 3)
        rows = {r["name"]: r for r in outcome.workload_rows}
        self.assertAlmostEqual(rows["w2"]["ops_ratio"], 1.6)
        self.assertFalse(rows["w2"]["passed"])
        self.assertEqual(rows["w2"]["samples"], 3)

    def test_persistent_cpu_regression_fails_median_of_3(self) -> None:
        calls: list[tuple[str, list[str]]] = []

        def runner(only: str, workloads: list[str], _path: Path) -> dict:
            calls.append((only, list(workloads)))
            # w1 fails CPU ratio on run0 (2.0x) and retry1 (1.4x) despite lucky retry2 (0.9x) -> median 1.4x > 1.0x.
            ours_cpu = [20.0, 14.0, 9.0][len(calls) - 1]
            return {
                "reports": [
                    make_report("database", {"w1": (1200, ours_cpu), "w2": (2500, 20.0)}, cpu_s=6.0),
                    make_report("Postgres 16", {"w1": (1000, 10.0), "w2": (1000, 40.0)}, cpu_s=10.0),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", self.sample_config(), Path(tmp), runner, retries=2)
        self.assertFalse(outcome.passed)
        self.assertEqual(len(calls), 3)
        self.assertEqual(calls[1], ("ours,postgres", ["w1"]))
        self.assertEqual(calls[2], ("ours,postgres", ["w1"]))
        rows = {r["name"]: r for r in outcome.workload_rows}
        self.assertAlmostEqual(rows["w1"]["cpu_ratio"], 1.4)

    def test_footprint_breach_uses_median_of_3_full_suite_runs(self) -> None:
        calls: list[tuple[str, list[str]]] = []

        def runner(only: str, workloads: list[str], _path: Path) -> dict:
            calls.append((only, list(workloads)))
            # Peak spikes to 200 MB on run0, then 62 MB and 60 MB -> median 62 MB <= 128 MB (not last sample 60 MB).
            peak = [200.0, 62.0, 60.0][len(calls) - 1]
            return {
                "reports": [
                    make_report("database", {"w1": (1200, 10.0), "w2": (2500, 20.0)}, peak_mb=peak, cpu_s=6.0),
                    make_report("Postgres 16", {"w1": (1000, 15.0), "w2": (1000, 40.0)}, cpu_s=10.0),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", self.sample_config(), Path(tmp), runner, retries=2)
        self.assertTrue(outcome.passed)
        self.assertEqual(len(calls), 3)
        self.assertEqual(calls[1], ("ours,postgres", ["w1", "w2"]))
        self.assertEqual(calls[2], ("ours,postgres", ["w1", "w2"]))
        fp_by_metric = {r["metric"]: r for r in outcome.footprint_rows}
        self.assertAlmostEqual(fp_by_metric["Peak memory"]["actual"], 62.0)
        self.assertEqual(fp_by_metric["Peak memory"]["samples"], 3)

    def test_footprint_cpu_ratio_breach_fails_despite_one_lucky_retry(self) -> None:
        calls: list[list[str]] = []

        def runner(_only: str, workloads: list[str], _path: Path) -> dict:
            calls.append(list(workloads))
            # CPU ratios: 0.90 (fail), 0.85 (fail), 0.70 (lucky last) -> median 0.85 > 0.75 -> FAIL.
            cpu_s = [9.0, 8.5, 7.0][len(calls) - 1]
            return {
                "reports": [
                    make_report("database", {"w1": (1200, 10.0), "w2": (2500, 20.0)}, cpu_s=cpu_s),
                    make_report("Postgres 16", {"w1": (1000, 15.0), "w2": (1000, 40.0)}, cpu_s=10.0),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", self.sample_config(), Path(tmp), runner, retries=2)
        self.assertFalse(outcome.passed)
        self.assertEqual(len(calls), 3)
        self.assertEqual(calls[1], ["w1", "w2"])
        self.assertEqual(calls[2], ["w1", "w2"])
        cpu_checks = [c for c in outcome.checks if c.scope == "footprint:cpu_ratio"]
        self.assertEqual(len(cpu_checks), 1)
        self.assertFalse(cpu_checks[0].passed)
        self.assertAlmostEqual(cpu_checks[0].actual, 0.85)

    def test_sqlite_suite_runs_embedded_and_sqlite_in_separate_invocations(self) -> None:
        calls: list[tuple[str, list[str]]] = []
        cfg = {
            "ours_target": "database, embedded",
            "ref_target": "SQLite (one write connection)",
            "footprint": {"max_peak_memory_mb": 64.0, "max_disk_data_mb": 20.0, "max_cpu_ratio": 1.5},
            "workloads": {"w1": {"min_ops_ratio": 1.0, "max_cpu_ratio": 1.0}},
        }

        def runner(only: str, workloads: list[str], _path: Path) -> dict:
            calls.append((only, list(workloads)))
            if only == "embedded":
                return {"reports": [make_report("database, embedded", {"w1": (5000, 3.0)}, peak_mb=18.0, disk_mb=6.0, cpu_s=2.0)]}
            return {
                "reports": [
                    make_report("SQLite (one write connection)", {"w1": (4000, 4.0)}, peak_mb=50.0, disk_mb=4.0, cpu_s=2.5),
                    make_report("SQLite (a connection each)", {}, peak_mb=50.0, disk_mb=4.0, cpu_s=1.0),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("sqlite", cfg, Path(tmp), runner, retries=2)
        self.assertTrue(outcome.passed)
        self.assertEqual(calls, [("embedded", ["w1"]), ("sqlite", ["w1"])])

    def test_cluster_suite_runs_both_builds_in_one_invocation(self) -> None:
        calls: list[tuple[str, list[str]]] = []
        cfg = {
            "ours_target": "database, through a cluster's router",
            "ref_target": "database",
            "footprint": {"max_idle_memory_mb": 12.0},
            "workloads": {"w1": {"min_ops_ratio": 0.5}, "first": {"min_ops_ratio": 0.01}},
        }

        def runner(only: str, workloads: list[str], _path: Path) -> dict:
            calls.append((only, list(workloads)))
            return {
                "reports": [
                    make_report("database", {"w1": (20_000, 25.0), "first": (5000, None)}),
                    make_report("database, through a cluster's router", {"w1": (13_000, 23.0), "first": (140, None)}),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("cluster", cfg, Path(tmp), runner, retries=2)
        self.assertTrue(outcome.passed, outcome.errors)
        self.assertEqual(calls, [("ours,cluster", ["w1", "first"])])

        # A router that halves what a request costs again is caught, and
        # so is a first connection that takes a hundred times as long.
        def slower(only: str, workloads: list[str], _path: Path) -> dict:
            return {
                "reports": [
                    make_report("database", {"w1": (20_000, 25.0), "first": (5000, None)}),
                    make_report("database, through a cluster's router", {"w1": (8000, 23.0), "first": (40, None)}),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("cluster", cfg, Path(tmp), slower, retries=2)
        self.assertFalse(outcome.passed)
        self.assertEqual(sorted(c.scope for c in outcome.checks if not c.passed), ["first", "w1"])

    def test_rqlite_suite_runs_the_cluster_beside_rqlite(self) -> None:
        calls: list[tuple[str, list[str]]] = []
        cfg = {
            "ours_target": "database, through a cluster's router",
            "ref_target": "rqlite",
            "footprint": {"max_idle_memory_mb": 12.0, "max_peak_memory_mb": 32.0, "max_disk_data_mb": 10.0, "max_cpu_ratio": 0.45},
            "workloads": {"w1": {"min_ops_ratio": 1.6}, "contended": {"min_ops_ratio": 0.22}},
        }
        ours = make_report("database, through a cluster's router", {"w1": (11_000, 28.0), "contended": (1500, 240.0)}, idle_mb=2.6, peak_mb=14.7, disk_mb=6.3, cpu_s=5.4)
        theirs = make_report("rqlite", {"w1": (4700, 270.0), "contended": (4700, 300.0)}, idle_mb=26.8, peak_mb=66.5, disk_mb=10.4, cpu_s=20.5)

        def runner(only: str, workloads: list[str], _path: Path) -> dict:
            calls.append((only, list(workloads)))
            return {"reports": [ours, theirs]}

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("rqlite", cfg, Path(tmp), runner, retries=2)
        self.assertTrue(outcome.passed, [c for c in outcome.checks if not c.passed])
        self.assertEqual(calls, [("cluster,rqlite", ["w1", "contended"])])

        # A server that has come to hold what rqlite holds is caught,
        # whatever its speed.
        heavy = make_report("database, through a cluster's router", {"w1": (11_000, 28.0), "contended": (1500, 240.0)}, idle_mb=27.0, peak_mb=70.0, disk_mb=6.3, cpu_s=5.4)
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("rqlite", cfg, Path(tmp), lambda *_: {"reports": [heavy, theirs]}, retries=2)
        self.assertFalse(outcome.passed)
        self.assertEqual(sorted(c.metric for c in outcome.checks if not c.passed), ["Idle memory", "Peak memory"])

        # Without rqlite there is nothing to compare with, and it says so.
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(RuntimeError, "BENCH_RQLITED"):
                guard.run_suite("rqlite", cfg, Path(tmp), lambda *_: {"reports": [ours]}, retries=0)

    def test_cluster_suite_names_the_build_it_lacks(self) -> None:
        cfg = {"ours_target": "database, through a cluster's router", "ref_target": "database", "workloads": {"w1": {"min_ops_ratio": 0.5}}}

        def runner(_only: str, _workloads: list[str], _path: Path) -> dict:
            return {"reports": [make_report("database", {"w1": (20_000, 25.0)})]}

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(RuntimeError, "cluster-binary"):
                guard.run_suite("cluster", cfg, Path(tmp), runner, retries=0)

    def test_cluster_binary_is_passed_to_the_bench_only_when_given(self) -> None:
        seen: list[list[str]] = []

        class Done:
            returncode = 0

        def fake_run(cmd: list[str], check: bool = False) -> Done:
            seen.append(list(cmd))
            Path(cmd[cmd.index("--json") + 1]).write_text('{"reports": []}', encoding="utf-8")
            return Done()

        original = guard.subprocess.run
        guard.subprocess.run = fake_run  # type: ignore[assignment]
        try:
            with tempfile.TemporaryDirectory() as tmp:
                guard.make_subprocess_runner(Path("bench"), Path("server"))("ours", ["w1"], Path(tmp) / "a.json")
                guard.make_subprocess_runner(Path("bench"), Path("server"), Path("server-cluster"))("ours,cluster", ["w1"], Path(tmp) / "b.json")
        finally:
            guard.subprocess.run = original  # type: ignore[assignment]
        self.assertNotIn("--cluster-binary", seen[0])
        self.assertEqual(seen[1][seen[1].index("--cluster-binary") + 1], "server-cluster")
        self.assertEqual(seen[1][seen[1].index("--only") + 1], "ours,cluster")

    def test_missing_cpu_fails_loudly_when_cpu_ratio_configured(self) -> None:
        def runner(_only: str, _workloads: list[str], _path: Path) -> dict:
            return {
                "reports": [
                    make_report("database", {"w1": (1200, None), "w2": (2500, None)}, cpu_s=6.0),
                    make_report("Postgres 16", {"w1": (1000, 15.0), "w2": (1000, 40.0)}, cpu_s=10.0),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", self.sample_config(), Path(tmp), runner, retries=2)
        self.assertFalse(outcome.passed)
        self.assertTrue(any("cpu_us_per_op" in e for e in outcome.errors))

    def test_a_tail_above_its_ceiling_fails_by_the_median_and_one_not_reported_is_an_error(self) -> None:
        cfg = self.sample_config()
        cfg["workloads"]["w2"]["max_p99_ratio"] = 1.5
        calls: list[list[str]] = []

        def runner(_only: str, workloads: list[str], _path: Path) -> dict:
            calls.append(list(workloads))
            # w2's slowest statements: 3x, then 2x, then a lucky 1.2x of
            # the reference's 100 ms. The median, 2x, is over 1.5x.
            ours_p99 = [300_000.0, 200_000.0, 120_000.0][len(calls) - 1]
            return {
                "reports": [
                    make_report("database", {"w1": (1200, 10.0), "w2": (2500, 20.0)}, cpu_s=6.0, p99_us={"w2": ours_p99}),
                    make_report("Postgres 16", {"w1": (1000, 15.0), "w2": (1000, 40.0)}, cpu_s=10.0, p99_us={"w2": 100_000.0}),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", cfg, Path(tmp), runner, retries=2)
        self.assertFalse(outcome.passed)
        self.assertEqual(calls[1:], [["w2"], ["w2"]])
        rows = {r["name"]: r for r in outcome.workload_rows}
        self.assertAlmostEqual(rows["w2"]["p99_ratio"], 2.0)
        self.assertTrue(rows["w1"]["passed"])
        self.assertIn("2.00x (<= 1.50x)", guard.format_summary([outcome], "check"))

        # Within the ceiling it passes at once.
        def calm(_only: str, _workloads: list[str], _path: Path) -> dict:
            return {
                "reports": [
                    make_report("database", {"w1": (1200, 10.0), "w2": (2500, 20.0)}, cpu_s=6.0, p99_us={"w2": 140_000.0}),
                    make_report("Postgres 16", {"w1": (1000, 15.0), "w2": (1000, 40.0)}, cpu_s=10.0, p99_us={"w2": 100_000.0}),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", cfg, Path(tmp), calm, retries=2)
        self.assertTrue(outcome.passed, outcome.errors)

        # A run that reports no tail is not taken for one within it.
        def silent(_only: str, _workloads: list[str], _path: Path) -> dict:
            return {
                "reports": [
                    make_report("database", {"w1": (1200, 10.0), "w2": (2500, 20.0)}, cpu_s=6.0, p99_us={"w2": None}),
                    make_report("Postgres 16", {"w1": (1000, 15.0), "w2": (1000, 40.0)}, cpu_s=10.0),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", cfg, Path(tmp), silent, retries=2)
        self.assertFalse(outcome.passed)
        self.assertTrue(any("p99_us" in e for e in outcome.errors))

    def test_missing_target_raises_error(self) -> None:
        def runner(_only: str, _workloads: list[str], _path: Path) -> dict:
            return {"reports": [make_report("database", {"w1": (1200, 10.0), "w2": (2500, 20.0)})]}

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(RuntimeError):
                guard.run_suite("postgres", self.sample_config(), Path(tmp), runner, retries=0)

    def test_zero_ops_records_error_without_dividing_by_zero(self) -> None:
        def runner(_only: str, _workloads: list[str], _path: Path) -> dict:
            return {
                "reports": [
                    make_report("database", {"w1": (1200, 10.0), "w2": (0, 20.0)}, cpu_s=6.0),
                    make_report("Postgres 16", {"w1": (1000, 15.0), "w2": (0, 40.0)}, cpu_s=10.0),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", self.sample_config(), Path(tmp), runner, retries=2)
        self.assertFalse(outcome.passed)
        self.assertTrue(any("invalid ops_per_sec" in e for e in outcome.errors))

    def test_retry_omitting_workload_fails_instead_of_mixing_run0(self) -> None:
        calls: list[list[str]] = []

        def runner(_only: str, workloads: list[str], _path: Path) -> dict:
            calls.append(list(workloads))
            if len(calls) == 1:
                return {
                    "reports": [
                        make_report("database", {"w1": (1200, 10.0), "w2": (1500, 20.0)}, cpu_s=6.0),
                        make_report("Postgres 16", {"w1": (1000, 15.0), "w2": (1000, 40.0)}, cpu_s=10.0),
                    ]
                }
            if len(calls) == 2:
                # Omit w2 from ref on retry1; must fail loudly rather than ignoring the bad sample.
                return {
                    "reports": [
                        make_report("database", {"w2": (2500, 20.0)}, cpu_s=2.0),
                        make_report("Postgres 16", {}, cpu_s=2.0),
                    ]
                }
            return {
                "reports": [
                    make_report("database", {"w2": (2500, 20.0)}, cpu_s=2.0),
                    make_report("Postgres 16", {"w2": (1000, 40.0)}, cpu_s=2.0),
                ]
            }

        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", self.sample_config(), Path(tmp), runner, retries=2)
        self.assertFalse(outcome.passed)
        self.assertTrue(any("missing workload 'w2'" in e for e in outcome.errors))

    def test_suggest_thresholds_and_summary_format(self) -> None:
        calls = 0

        def runner(_only: str, _workloads: list[str], _path: Path) -> dict:
            nonlocal calls
            calls += 1
            # run0 has a transient peak memory & CPU spike plus w2 dip; median across 3 full passes is peak=50 MB, cpu=6s/12s=0.50x, w2=2.4x.
            peak = [200.0, 50.0, 48.0][calls - 1]
            cpu_s = [10.0, 6.0, 5.5][calls - 1]
            w2_ops = [1500, 2400, 2600][calls - 1]
            return {
                "reports": [
                    make_report("database", {"w1": (2000, 10.0), "w2": (w2_ops, 20.0)}, idle_mb=4.0, peak_mb=peak, disk_mb=900.0, cpu_s=cpu_s),
                    make_report("Postgres 16", {"w1": (1000, 20.0), "w2": (1000, 40.0)}, cpu_s=12.0),
                ]
            }

        cfg = self.sample_config()
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_suite("postgres", cfg, Path(tmp), runner, retries=2)
        suggested = guard.suggest_thresholds([outcome], {"postgres": cfg})
        self.assertAlmostEqual(suggested["postgres"]["workloads"]["w1"]["min_ops_ratio"], 1.40)
        self.assertAlmostEqual(suggested["postgres"]["workloads"]["w1"]["max_cpu_ratio"], 0.62, places=2)
        self.assertAlmostEqual(suggested["postgres"]["workloads"]["w2"]["min_ops_ratio"], 1.68)
        self.assertAlmostEqual(suggested["postgres"]["footprint"]["max_peak_memory_mb"], 67.5)
        self.assertAlmostEqual(suggested["postgres"]["footprint"]["max_cpu_ratio"], 0.62, places=2)
        summary = guard.format_summary([outcome], "check")
        self.assertIn("Benchmark regression guard: PASS", summary)
        self.assertIn("`database` vs `Postgres 16`", summary)
        self.assertIn("2.00x (>= 1.00x)", summary)
        self.assertIn("PASS (median of 3)", summary)

    def test_a_suggested_floor_far_below_one_is_not_rounded_to_none(self) -> None:
        self.assertEqual(guard.round_floor(0.42), 0.42)
        self.assertEqual(guard.round_floor(0.371), 0.37)
        self.assertEqual(guard.round_floor(0.0049), 0.0049)
        self.assertEqual(guard.round_floor(0.01432), 0.014)
        self.assertGreater(guard.round_floor(0.007 * 0.70), 0.0)
        cfg = {"cluster": {"ours_target": "a", "ref_target": "b", "workloads": {"first": {"min_ops_ratio": 0.004}}}}
        outcome = guard.SuiteOutcome(
            suite="cluster",
            ours_target="a",
            ref_target="b",
            ours_report={},
            ref_report={},
            workload_rows=[{"name": "first", "ops_ratio": 0.007, "cpu_ratio": None}],
            footprint_rows=[],
            checks=[],
            errors=[],
        )
        suggested = guard.suggest_thresholds([outcome], cfg)
        self.assertEqual(suggested["cluster"]["workloads"]["first"]["min_ops_ratio"], 0.0049)

    def base_runners(self, head_ops, base_ops, head_cpu=None, base_cpu=None, target="database"):
        """Two runners, of this build and of the base, that answer each
        round with its own numbers for each workload, and the calls each
        took, in the order they came."""
        calls: list[tuple[str, str, list[str]]] = []

        def make(side, ops, cpu):
            def runner(only: str, workloads: list[str], _path: Path) -> dict:
                calls.append((side, only, list(workloads)))
                n = sum(1 for c in calls if c[0] == side)
                return {"reports": [make_report(target, {w: (ops[w][n - 1], (cpu or {}).get(w, [10.0] * 9)[n - 1]) for w in workloads})]}

            return runner

        return make("head", head_ops, head_cpu), make("base", base_ops, base_cpu), calls

    def test_against_the_base_each_round_runs_both_builds_in_turn_the_first_alternating(self) -> None:
        same = {"w1": [1000] * 3, "w2": [500] * 3}
        head, base, calls = self.base_runners(same, same)
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", self.sample_config(), {"min_ops_ratio": 0.9, "max_cpu_ratio": 1.1}, Path(tmp), head, base, "the base", None)
        self.assertTrue(outcome.passed, outcome.checks)
        self.assertEqual([c[0] for c in calls], ["base", "head", "head", "base", "base", "head"])
        self.assertTrue(all(c[1] == "ours" and c[2] == ["w1", "w2"] for c in calls))
        self.assertEqual({r["name"]: r["samples"] for r in outcome.workload_rows}, {"w1": 3, "w2": 3})
        self.assertEqual(outcome.ref_target, "database, built from the base")

    def test_against_the_base_the_embedded_engine_is_what_the_sqlite_suite_measures(self) -> None:
        same = {"w1": [1000] * 3}
        head, base, calls = self.base_runners(same, same, target="database, embedded")
        cfg = {"ours_target": "database, embedded", "ref_target": "SQLite", "workloads": {"w1": {"min_ops_ratio": 1.0}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("sqlite", cfg, {"min_ops_ratio": 0.9}, Path(tmp), head, base, "the base", None)
        self.assertTrue(outcome.passed)
        self.assertEqual({c[1] for c in calls}, {"embedded"})

    def test_against_the_base_more_cpu_an_operation_fails_by_the_median_after_more_rounds_of_what_breached(self) -> None:
        ops = {"w1": [1000] * 5, "w2": [500] * 5}
        head, base, calls = self.base_runners(ops, ops, head_cpu={"w1": [20.0, 21.0, 9.0, 22.0, 19.0]}, base_cpu={"w1": [10.0] * 5})
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", self.sample_config(), {"min_ops_ratio": 0.9, "max_cpu_ratio": 1.2}, Path(tmp), head, base, "the base", None, rounds=3, retries=2)
        self.assertFalse(outcome.passed)
        self.assertEqual(len(calls), 10)
        self.assertEqual([c[2] for c in calls[6:]], [["w1"]] * 4)
        self.assertEqual([c[0] for c in calls[6:]], ["head", "base", "base", "head"])
        rows = {r["name"]: r for r in outcome.workload_rows}
        self.assertEqual(rows["w1"]["samples"], 5)
        self.assertAlmostEqual(rows["w1"]["cpu_ratio"], 2.0)
        self.assertFalse(rows["w1"]["passed"])
        self.assertTrue(rows["w2"]["passed"])

    def test_against_the_base_one_fast_round_does_not_pass_a_build_slower_in_the_others(self) -> None:
        head, base, _ = self.base_runners({"w1": [700, 1500, 690, 650, 2000]}, {"w1": [1000] * 5})
        cfg = {"ours_target": "database", "ref_target": "Postgres 16", "workloads": {"w1": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, {"min_ops_ratio": 0.8}, Path(tmp), head, base, "the base", None)
        self.assertFalse(outcome.passed)
        self.assertAlmostEqual(outcome.workload_rows[0]["ops_ratio"], 0.7)

    def test_against_the_base_a_lucky_first_rounds_breach_recovers_by_the_median(self) -> None:
        head, base, calls = self.base_runners({"w1": [700, 750, 1000, 1000, 1000]}, {"w1": [1000] * 5})
        cfg = {"ours_target": "database", "ref_target": "Postgres 16", "workloads": {"w1": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, {"min_ops_ratio": 0.8}, Path(tmp), head, base, "the base", None)
        self.assertTrue(outcome.passed)
        self.assertEqual(outcome.workload_rows[0]["samples"], 5)

    def test_against_the_base_a_workload_it_does_not_know_is_not_measured_against_it(self) -> None:
        ops = {"w1": [1000] * 3}
        head, base, calls = self.base_runners(ops, ops)
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", self.sample_config(), {"min_ops_ratio": 0.9}, Path(tmp), head, base, "the base", {"w1", "gone"})
        self.assertTrue(outcome.passed, outcome.errors)
        self.assertTrue(all(c[2] == ["w1"] for c in calls))
        self.assertEqual([r["name"] for r in outcome.workload_rows], ["w1"])

    def test_against_the_base_a_workloads_own_limits_stand_before_the_defaults(self) -> None:
        head, base, _ = self.base_runners({"w1": [600] * 5, "w2": [600] * 5}, {"w1": [1000] * 5, "w2": [1000] * 5})
        limits = {"min_ops_ratio": 0.9, "postgres": {"w1": {"min_ops_ratio": 0.5}}, "sqlite": {"w2": {"min_ops_ratio": 0.5}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", self.sample_config(), limits, Path(tmp), head, base, "the base", None)
        rows = {r["name"]: r for r in outcome.workload_rows}
        self.assertTrue(rows["w1"]["passed"])
        self.assertEqual(rows["w1"]["min_ops_ratio"], 0.5)
        self.assertFalse(rows["w2"]["passed"])
        self.assertEqual(rows["w2"]["min_ops_ratio"], 0.9)

    def test_against_the_base_a_limit_a_workload_sets_to_null_is_not_held(self) -> None:
        head, base, _ = self.base_runners({"w1": [600] * 5, "w2": [1000] * 5}, {"w1": [1000] * 5, "w2": [1000] * 5}, head_cpu={"w2": [30.0] * 5})
        limits = {"min_ops_ratio": 0.9, "max_cpu_ratio": 1.2, "postgres": {"w1": {"min_ops_ratio": None}, "w2": {"max_cpu_ratio": None}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", self.sample_config(), limits, Path(tmp), head, base, "the base", None)
        self.assertTrue(outcome.passed, outcome.checks)
        self.assertEqual({(c.scope, c.metric) for c in outcome.checks}, {("w1", "cpu_ratio"), ("w2", "ops_ratio")})

    def test_against_the_base_a_build_that_does_not_report_its_target_is_an_error(self) -> None:
        ops = {"w1": [1000] * 3, "w2": [500] * 3}
        head, _, _ = self.base_runners(ops, ops)
        _, base, _ = self.base_runners(ops, ops, target="something else")
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(RuntimeError, "base build"):
                guard.run_against_base("postgres", self.sample_config(), {}, Path(tmp), head, base, "the base", None)

    def test_the_guard_measures_against_the_base_what_the_bases_thresholds_name_and_summarises_it(self) -> None:
        from unittest import mock

        cfg = {"postgres": self.sample_config(), "against_base": {"min_ops_ratio": 0.9, "max_cpu_ratio": 1.1}}
        base_cfg = {"postgres": {**self.sample_config(), "workloads": {"w1": {"min_ops_ratio": 1.0}}}}
        made: list[tuple[str, str]] = []

        def make_runner(bench: Path, binary: Path, cluster: Path | None = None):
            made.append((bench.name, binary.name))

            def runner(only: str, workloads: list[str], _path: Path) -> dict:
                reports = [make_report("database", {w: (2000, 10.0) for w in workloads}, cpu_s=6.0)]
                if "postgres" in only:
                    reports.append(make_report("Postgres 16", {w: (1000, 20.0) for w in workloads}, cpu_s=12.0))
                return {"reports": reports}

            return runner

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "t.json").write_text(json.dumps(cfg), encoding="utf-8")
            (root / "base.json").write_text(json.dumps(base_cfg), encoding="utf-8")
            args = ["--suites", "postgres", "--thresholds", str(root / "t.json"), "--bench", str(root / "bench"), "--binary", str(root / "database"), "--out-dir", str(root / "out")]
            base = ["--base-bench", str(root / "base-bench"), "--base-binary", str(root / "base-database"), "--base-thresholds", str(root / "base.json"), "--base-label", "the release before"]
            with mock.patch.object(guard, "make_subprocess_runner", side_effect=make_runner):
                self.assertEqual(guard.main(args + base), 0)
                self.assertEqual(guard.main(args + base + ["--mode", "report"]), 0)
                self.assertEqual(guard.main(args + base[:2]), 2)
            summary = (root / "out" / "summary.md").read_text(encoding="utf-8")
        self.assertIn(("base-bench", "base-database"), made)
        self.assertIn(("bench", "database"), made)
        self.assertIn("`database` vs `database, built from the release before`", summary)
        against = summary.split("built from the release before")[1]
        self.assertIn("| w1 |", against)
        self.assertNotIn("| w2 |", against)
        self.assertNotIn("Footprint", against)

    def test_thresholds_json_matches_bench_workload_names(self) -> None:
        root = Path(__file__).resolve().parent
        thresholds = json.loads((root / "thresholds.json").read_text(encoding="utf-8"))
        main_rs = (root / "src" / "main.rs").read_text(encoding="utf-8")

        bulk_match = re.search(r'const BULK_LOAD:\s*&str\s*=\s*"([^"]+)"', main_rs)
        self.assertIsNotNone(bulk_match)
        bulk_load = bulk_match.group(1)
        # The bulk insert of JSON documents, which each suite's pair runs.
        documents_rs = (root / "src" / "documents.rs").read_text(encoding="utf-8")
        documents_match = re.search(r'const DOCUMENTS:\s*&str\s*=\s*"([^"]+)"', documents_rs)
        self.assertIsNotNone(documents_match)
        documents = documents_match.group(1)

        wl_block = re.search(r'const WORKLOADS:\s*&\[Workload\]\s*=\s*&\[(.*?)\];', main_rs, re.S)
        self.assertIsNotNone(wl_block)
        workloads = re.findall(r'\(\s*"([^"]+)"\s*,', wl_block.group(1))
        self.assertGreater(len(workloads), 0)

        family_match = re.search(r'const FAMILY:\s*\[usize;\s*\d+\]\s*=\s*\[([^\]]+)\]', main_rs)
        self.assertIsNotNone(family_match)
        family_names = {workloads[int(i.strip())] for i in family_match.group(1).split(",") if i.strip()}

        ours_alone_match = re.search(r'const OURS_ALONE:\s*\[usize;\s*\d+\]\s*=\s*\[([^\]]+)\]', main_rs)
        self.assertIsNotNone(ours_alone_match)
        ours_alone_names = {workloads[int(i.strip())] for i in ours_alone_match.group(1).split(",") if i.strip()}
        postgres_names = {bulk_load, documents} | (set(workloads) - ours_alone_names)

        self.assertGreater(len(thresholds["sqlite"]["workloads"]), 0)
        for wl_name in thresholds["sqlite"]["workloads"]:
            self.assertIn(wl_name, family_names | {documents}, f"non-FAMILY workload under sqlite: {wl_name}")

        self.assertGreater(len(thresholds["postgres"]["workloads"]), 0)
        for wl_name in thresholds["postgres"]["workloads"]:
            self.assertIn(wl_name, postgres_names, f"unsupported workload under postgres: {wl_name}")

        # The cluster suite compares this server with itself: any of its
        # workloads, and the one that is a connection and not a statement.
        first_match = re.search(r'const FIRST_REQUEST:\s*&str\s*=\s*"([^"]+)"', main_rs)
        self.assertIsNotNone(first_match)
        cluster_names = set(workloads) | {first_match.group(1)}
        self.assertIn(first_match.group(1), thresholds["cluster"]["workloads"])
        for wl_name in thresholds["cluster"]["workloads"]:
            self.assertIn(wl_name, cluster_names, f"unsupported workload under cluster: {wl_name}")
        # The rqlite suite: the SQLite family's workloads, of the cluster.
        self.assertGreater(len(thresholds["rqlite"]["workloads"]), 0)
        for wl_name in thresholds["rqlite"]["workloads"]:
            self.assertIn(wl_name, family_names, f"non-FAMILY workload under rqlite: {wl_name}")
        self.assertEqual(thresholds["rqlite"]["ref_target"], "rqlite")
        cluster_target = re.search(r'const CLUSTER:\s*&str\s*=\s*"([^"]+)"', main_rs)
        self.assertIsNotNone(cluster_target)
        self.assertEqual(thresholds["cluster"]["ours_target"], cluster_target.group(1))
        self.assertEqual(thresholds["rqlite"]["ours_target"], cluster_target.group(1))
        # Against the base, a workload's own limits are found by its name
        # among those its suite measures: one by any other name is held
        # to nothing it says.
        limit_keys = {"min_ops_ratio", "max_cpu_ratio"}
        against = thresholds["against_base"]
        self.assertLessEqual(set(against), limit_keys | set(guard.AGAINST_BASE), "against_base: a key that is neither a limit nor a suite measured against the base")
        for suite in guard.AGAINST_BASE:
            for wl_name, limits in against.get(suite, {}).items():
                self.assertIn(wl_name, thresholds[suite]["workloads"], f"against_base: {suite} measures no workload {wl_name!r}")
                self.assertLessEqual(set(limits), limit_keys, f"against_base: {suite}: {wl_name}: not a limit")


if __name__ == "__main__":
    unittest.main()
