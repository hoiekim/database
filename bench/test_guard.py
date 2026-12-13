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

    def test_against_the_base_a_build_slower_in_every_round_fails_by_its_fastest_round_too(self) -> None:
        # An extra wait on every commit: every round of this build is slower,
        # its fastest among them.
        head, base, _ = self.base_runners({"w1": [700, 720, 690, 650, 710]}, {"w1": [1000, 980, 1010, 990, 1000]})
        cfg = {"ours_target": "database", "ref_target": "Postgres 16", "workloads": {"w1": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, {"min_ops_ratio": 0.8}, Path(tmp), head, base, "the base", None)
        self.assertFalse(outcome.passed)
        self.assertAlmostEqual(outcome.workload_rows[0]["ops_ratio"], 0.72 / 1.01)
        self.assertEqual(outcome.workload_rows[0]["samples"], 5)

    def test_against_the_base_a_stall_in_some_of_one_builds_rounds_is_not_a_breach(self) -> None:
        # The disk stalled under this build in two rounds of three: the
        # median says 0.55, the fastest rounds 1.0, and no more rounds run.
        head, base, calls = self.base_runners({"w1": [550, 1000, 400]}, {"w1": [1000, 1000, 1000]})
        cfg = {"ours_target": "database", "ref_target": "Postgres 16", "workloads": {"w1": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, {"min_ops_ratio": 0.8}, Path(tmp), head, base, "the base", None)
        self.assertTrue(outcome.passed, outcome.checks)
        self.assertAlmostEqual(outcome.workload_rows[0]["ops_ratio"], 1.0)
        self.assertEqual(len(calls), 6)

    def test_against_the_base_a_lucky_round_of_this_build_carries_it(self) -> None:
        # The trade-off, pinned: one fast round of this build passes it,
        # however slow the others.
        head, base, _ = self.base_runners({"w1": [700, 1500, 690]}, {"w1": [1000] * 3})
        cfg = {"ours_target": "database", "ref_target": "Postgres 16", "workloads": {"w1": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, {"min_ops_ratio": 0.8}, Path(tmp), head, base, "the base", None)
        self.assertTrue(outcome.passed)
        self.assertAlmostEqual(outcome.workload_rows[0]["ops_ratio"], 1.5)

    def test_against_the_base_a_lucky_round_of_the_base_is_outvoted_by_the_median(self) -> None:
        # The base hit a fast mode once (an index found merged): its fastest
        # round says 0.6, the median 1.0.
        head, base, _ = self.base_runners({"w1": [1000, 1000, 1000]}, {"w1": [1000, 1650, 1000]})
        cfg = {"ours_target": "database", "ref_target": "Postgres 16", "workloads": {"w1": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, {"min_ops_ratio": 0.8}, Path(tmp), head, base, "the base", None)
        self.assertTrue(outcome.passed)
        self.assertAlmostEqual(outcome.workload_rows[0]["ops_ratio"], 1.0)

    def test_against_the_base_a_breach_in_the_first_rounds_recovers_when_more_rounds_find_this_build_unstalled(self) -> None:
        # Slow in every one of the first rounds: the two more rounds find
        # this build unstalled, and its fastest round carries it (the
        # median of the five is 0.75).
        head, base, calls = self.base_runners({"w1": [700, 750, 700, 1000, 1000]}, {"w1": [1000] * 5})
        cfg = {"ours_target": "database", "ref_target": "Postgres 16", "workloads": {"w1": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, {"min_ops_ratio": 0.8}, Path(tmp), head, base, "the base", None)
        self.assertTrue(outcome.passed)
        self.assertEqual(outcome.workload_rows[0]["samples"], 5)

    def test_against_the_base_a_rate_the_base_could_not_hold_steady_is_the_runners(self) -> None:
        # The disk under the base ran its own rounds 26 times apart: no
        # rate of either build means anything on this runner.
        head, base, _ = self.base_runners({"w1": [14207, 10018, 12060, 8378, 1723]}, {"w1": [25161, 25801, 15584, 992, 4044]})
        cfg = {"ours_target": "database", "ref_target": "Postgres 16", "workloads": {"w1": {}}}
        limits = {"min_ops_ratio": 0.8, "unsteady_base_spread": 5.0}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, limits, Path(tmp), head, base, "the base", None)
        self.assertTrue(outcome.passed, outcome.checks)
        [check] = outcome.runner_breaches
        self.assertEqual(check.runner, "the base's own rounds of it were 26.0x apart and this build's 8.2x (unsteady past 5.0x): this runner's disk could not measure it")
        self.assertTrue(outcome.workload_rows[0]["runner"])
        summary = guard.format_summary([outcome], "check")
        self.assertIn("PASS, with 1 limit breached by the runner", summary)
        self.assertIn("RUNNER (median of 5): the base's own rounds of it were 26.0x apart", summary)
        # Without the limit, or at a spread within it, the same rounds fail.
        for limits in ({"min_ops_ratio": 0.8}, {"min_ops_ratio": 0.8, "unsteady_base_spread": 30.0}):
            head, base, _ = self.base_runners({"w1": [14207, 10018, 12060, 8378, 1723]}, {"w1": [25161, 25801, 15584, 992, 4044]})
            with tempfile.TemporaryDirectory() as tmp:
                outcome = guard.run_against_base("postgres", cfg, limits, Path(tmp), head, base, "the base", None)
            self.assertFalse(outcome.passed, limits)

    def test_against_the_base_an_unsteady_base_excuses_a_rate_and_not_the_cpu(self) -> None:
        head, base, _ = self.base_runners({"w1": [14207, 10018, 12060, 8378, 1723]}, {"w1": [25161, 25801, 15584, 992, 4044]}, head_cpu={"w1": [20.0] * 5}, base_cpu={"w1": [10.0] * 5})
        cfg = {"ours_target": "database", "ref_target": "Postgres 16", "workloads": {"w1": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, {"min_ops_ratio": 0.8, "max_cpu_ratio": 1.25, "unsteady_base_spread": 5.0}, Path(tmp), head, base, "the base", None)
        self.assertFalse(outcome.passed)
        self.assertEqual([c.metric for c in outcome.runner_breaches], ["ops_ratio"])
        self.assertFalse(outcome.workload_rows[0]["runner"])

    def test_against_the_base_a_build_steadily_slower_is_not_excused_by_the_stalls_it_leaves_the_base(self) -> None:
        # A change that writes more, steadily slower, whose writes the disk
        # flushes in the base's next rounds: the base 26 times apart, this
        # build steady. Its breach is its own.
        head, base, _ = self.base_runners({"w1": [12000, 11800, 12100, 11900, 12050]}, {"w1": [25161, 25801, 15584, 992, 4044]})
        cfg = {"ours_target": "database", "ref_target": "Postgres 16", "workloads": {"w1": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, {"min_ops_ratio": 0.8, "unsteady_base_spread": 5.0}, Path(tmp), head, base, "the base", None)
        self.assertFalse(outcome.passed)
        self.assertEqual(outcome.runner_breaches, [])

    def test_against_the_base_a_build_unsteady_itself_does_not_excuse_its_breach(self) -> None:
        # This build's own rounds far apart, the base's steady: a change that
        # stalls some rounds is this build's, not the runner's.
        head, base, _ = self.base_runners({"w1": [700, 100, 650, 90, 680]}, {"w1": [1000, 990, 1000, 1010, 1000]})
        cfg = {"ours_target": "database", "ref_target": "Postgres 16", "workloads": {"w1": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, {"min_ops_ratio": 0.8, "unsteady_base_spread": 5.0}, Path(tmp), head, base, "the base", None)
        self.assertFalse(outcome.passed)
        self.assertEqual(outcome.runner_breaches, [])

    def test_a_rivals_breach_is_not_excused_by_a_base_rate_the_runner_could_not_measure(self) -> None:
        rival, base = self.rival_and_base([("w", "ops_ratio", 0.5, 0.9, ">=", False)], [("w", "ops_ratio", 0.55, 0.80, ">=", False)])
        base.checks[0].runner = "the base's own rounds of it were 26.0x apart"
        self.assertTrue(base.passed)
        guard.put_down_to_runner([rival], {"postgres": base}, self.BAND)
        self.assertFalse(rival.passed)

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
        # Of the footprint, only the total CPU is a ratio to the base.
        self.assertIn("| Total CPU ratio (this build / base) | 1.00x (6.00s / 6.00s) | - |", against)
        self.assertNotIn("memory", against)
        self.assertNotIn("Disk data", against)

    # --- Whose breach it is: the runner's, or this build's ---------------

    BAND = {"min_ops_ratio": 0.90, "max_cpu_ratio": 1.10, "max_total_cpu_ratio": 1.10}

    def rival_and_base(self, rival_checks, base_checks, *, suite="postgres", base_errors=None, footprint_rows=None, suite_cpu=None):
        """A rival suite's outcome and a base comparison's, made of checks
        alone: (scope, metric, actual, limit, comparator, passed)."""

        def make(suite_name, rows):
            return [
                guard.CheckResult(suite=suite_name, scope=scope, metric=metric, actual=actual, limit=limit, comparator=cmp, passed=ok, samples=3)
                for scope, metric, actual, limit, cmp, ok in rows
            ]

        rival = guard.SuiteOutcome(
            suite=suite,
            ours_target="database",
            ref_target="Postgres 16",
            ours_report={},
            ref_report={},
            workload_rows=[
                {
                    "name": scope,
                    "ours_ops": 1.0,
                    "ref_ops": 1.0,
                    "ops_ratio": 1.0,
                    "min_ops_ratio": None,
                    "ours_cpu_us": None,
                    "ref_cpu_us": None,
                    "cpu_ratio": None,
                    "max_cpu_ratio": None,
                    "passed": all(ok for sc, _, _, _, _, ok in rival_checks if sc == scope),
                    "samples": 3,
                }
                for scope in dict.fromkeys(c[0] for c in rival_checks if not c[0].startswith("footprint:"))
            ],
            footprint_rows=footprint_rows or [],
            checks=make(suite, rival_checks),
        )
        base = guard.SuiteOutcome(
            suite=f"{guard.MEASURED_BY[suite]} against base",
            ours_target="database",
            ref_target="database, built from the base",
            ours_report={},
            ref_report={},
            checks=make("base", base_checks),
            errors=base_errors or [],
            suite_cpu=suite_cpu or {},
        )
        return rival, base

    def test_a_rivals_breach_is_not_excused_by_a_base_within_its_limits_but_outside_the_runners_band(self) -> None:
        # The spin trial: rqlite's transfer CPU breached its rival's limit,
        # and against the base it was 1.16, within the base's 1.25 but past
        # what identical builds differ by.
        rival, base = self.rival_and_base(
            [("transfer", "cpu_ratio", 0.84, 0.83, "<=", False)],
            [("transfer", "cpu_ratio", 1.16, 1.25, "<=", True)],
            suite="rqlite",
        )
        guard.put_down_to_runner([rival], {"cluster": base}, self.BAND)
        self.assertFalse(rival.passed)
        self.assertEqual(rival.runner_breaches, [])
        self.assertEqual(rival.checks[0].detail, "against the base 1.16x, outside the runner's band (<= 1.10x)")
        summary = guard.format_summary([rival, base], "check")
        self.assertTrue(summary.startswith("## Benchmark regression guard: FAIL\n"))
        self.assertIn("### Breached, and not by the runner alone", summary)
        self.assertIn("transfer: CPU per operation 0.84x, limit <= 0.83x; against the base 1.16x, outside the runner's band (<= 1.10x)", summary)
        self.assertNotIn("RUNNER", summary)
        # The same on the rate: 0.85 passes the base's 0.80, not the band's 0.90.
        rival, base = self.rival_and_base([("w", "ops_ratio", 1.0, 1.5, ">=", False)], [("w", "ops_ratio", 0.85, 0.80, ">=", True)])
        guard.put_down_to_runner([rival], {"postgres": base}, self.BAND)
        self.assertFalse(rival.passed)

    def test_the_runners_band_holds_its_boundary_and_not_past_it(self) -> None:
        for metric, cmp, limit, at, past, band in [
            ("ops_ratio", ">=", 0.80, 0.90, 0.8999, 0.90),
            ("cpu_ratio", "<=", 1.25, 1.10, 1.1001, 1.10),
        ]:
            for value, excused in [(at, True), (past, False)]:
                rival, base = self.rival_and_base([("w", metric, 1.0, 1.0, cmp, False)], [("w", metric, value, limit, cmp, True)])
                guard.put_down_to_runner([rival], {"postgres": base}, {guard.BAND_KEYS[metric]: band})
                self.assertEqual(rival.passed, excused, (metric, value))

    def test_the_runners_band_is_a_workloads_own_before_the_default_and_none_where_it_has_none(self) -> None:
        bands = {**self.BAND, "postgres": {"bulk": {"max_p99_ratio": 1.15}, "wide": {"max_cpu_ratio": 1.30}}}
        self.assertEqual(guard.runner_band(bands, "postgres", "bulk", "p99_ratio"), 1.15)
        self.assertEqual(guard.runner_band(bands, "postgres", "wide", "cpu_ratio"), 1.30)
        self.assertEqual(guard.runner_band(bands, "postgres", "other", "cpu_ratio"), 1.10)
        # A workload whose own entry bands one figure keeps the default for
        # the others: the bulk insert's entry holds its p99 alone.
        self.assertEqual(guard.runner_band(bands, "postgres", "bulk", "cpu_ratio"), 1.10)
        self.assertEqual(guard.runner_band(bands, "postgres", "bulk", "ops_ratio"), 0.90)
        self.assertEqual(guard.runner_band(bands, "sqlite", "bulk", "p99_ratio"), None)
        self.assertEqual(guard.runner_band(bands, "postgres", "footprint:cpu_ratio", "Total CPU ratio"), 1.10)
        self.assertEqual(guard.runner_band({}, "postgres", "w", "cpu_ratio"), None)
        # A p99 with a band of its own is excused within it; one without
        # a band is not, however close to the base it is.
        for name, value, excused in [("bulk", 1.15, True), ("bulk", 1.16, False), ("other", 1.0, False)]:
            rival, base = self.rival_and_base([(name, "p99_ratio", 1.8, 1.65, "<=", False)], [(name, "p99_ratio", value, 1.43, "<=", True)])
            guard.put_down_to_runner([rival], {"postgres": base}, bands)
            self.assertEqual(rival.passed, excused, (name, value))
        # No band at all excuses nothing.
        rival, base = self.rival_and_base([("w", "cpu_ratio", 0.9, 0.87, "<=", False)], [("w", "cpu_ratio", 1.0, 1.25, "<=", True)])
        guard.put_down_to_runner([rival], {"postgres": base}, {})
        self.assertFalse(rival.passed)

    def test_a_suites_total_cpu_is_excused_only_within_the_total_cpu_band(self) -> None:
        for value, excused in [(1.10, True), (1.11, False), (1.20, False)]:
            rival, base = self.rival_and_base(
                [("footprint:cpu_ratio", "Total CPU ratio", 0.29, 0.28, "<=", False)],
                [("footprint:cpu_ratio", "Total CPU ratio", 1.0, 1.25, "<=", True)],
                suite="rqlite",
                suite_cpu={"rqlite": value},
            )
            # The total CPU has a band of its own, not the CPU an operation's.
            guard.put_down_to_runner([rival], {"cluster": base}, {**self.BAND, "max_cpu_ratio": 1.30})
            self.assertEqual(rival.passed, excused, value)

    def test_a_suites_total_cpu_is_excused_only_by_the_cpu_of_that_suites_own_workloads_against_the_base(self) -> None:
        # The base's whole run covers the cluster's and rqlite's workloads
        # together: a cost confined to the cluster suite's moves it by half.
        # So its passing, here at 1.05, excuses nothing by itself.
        for suite_cpu, excused in [({"cluster": 1.47}, False), ({"cluster": None}, False), ({}, False), ({"cluster": 1.04}, True)]:
            rival, base = self.rival_and_base(
                [("footprint:cpu_ratio", "Total CPU ratio", 1.47, 1.30, "<=", False)],
                [("footprint:cpu_ratio", "Total CPU ratio", 1.05, 1.25, "<=", True)],
                suite="cluster",
                suite_cpu=suite_cpu,
            )
            guard.put_down_to_runner([rival], {"cluster": base}, self.BAND)
            self.assertEqual(rival.passed, excused, suite_cpu)
        self.assertEqual(rival.runner_breaches[0].runner, "against the base 1.04x, within the runner's band (<= 1.10x)")
        # Nor is it, however near the base its own workloads are, where the
        # whole run breached against the base.
        rival, base = self.rival_and_base(
            [("footprint:cpu_ratio", "Total CPU ratio", 1.47, 1.30, "<=", False)],
            [("footprint:cpu_ratio", "Total CPU ratio", 1.30, 1.25, "<=", False)],
            suite="cluster",
            suite_cpu={"cluster": 1.0},
        )
        guard.put_down_to_runner([rival], {"cluster": base}, self.BAND)
        self.assertFalse(rival.passed)
        # Nor where its own workloads breached the base's ceiling, even with
        # a band set wider than that.
        rival, base = self.rival_and_base(
            [("footprint:cpu_ratio", "Total CPU ratio", 1.47, 1.30, "<=", False)],
            [("footprint:cpu_ratio", "Total CPU ratio", 1.0, 1.25, "<=", True)],
            suite="cluster",
            suite_cpu={"cluster": 1.30},
        )
        guard.put_down_to_runner([rival], {"cluster": base}, {"max_total_cpu_ratio": 1.50})
        self.assertFalse(rival.passed)

    def test_a_suites_total_cpu_is_not_excused_while_the_whole_run_is_outside_the_band(self) -> None:
        # The suite's workloads 1.04 of the base, its whole
        # run 1.17, which the base's 1.25 ceiling passes; the rival total
        # 1.21 against 1.12. The whole run is outside the band: no excuse.
        for whole, excused in [(1.17, False), (1.10, True), (1.11, False)]:
            rival, base = self.rival_and_base(
                [("footprint:cpu_ratio", "Total CPU ratio", 1.21, 1.12, "<=", False)],
                [("footprint:cpu_ratio", "Total CPU ratio", whole, 1.25, "<=", True)],
                suite="sqlite",
                suite_cpu={"sqlite": 1.04},
            )
            guard.put_down_to_runner([rival], {"sqlite": base}, self.BAND)
            self.assertEqual(rival.passed, excused, whole)
            if not excused:
                # Listed with the reason it is not the runner's.
                summary = guard.format_summary([rival], "check")
                self.assertIn("### Breached, and not by the runner alone", summary)
                self.assertIn(f"the suite: total CPU 1.21x, limit <= 1.12x; against the base, the whole run {whole:.2f}x, outside the runner's band (<= 1.10x)", summary)
        # The whole run within the band and the suite's workloads past the
        # base's own ceiling: listed too.
        rival, base = self.rival_and_base(
            [("footprint:cpu_ratio", "Total CPU ratio", 1.21, 1.12, "<=", False)],
            [("footprint:cpu_ratio", "Total CPU ratio", 1.04, 1.25, "<=", True)],
            suite="sqlite",
            suite_cpu={"sqlite": 1.30},
        )
        guard.put_down_to_runner([rival], {"sqlite": base}, {"max_total_cpu_ratio": 1.50})
        self.assertFalse(rival.passed)
        self.assertIn("against the base, this suite's workloads 1.30x, past the base's own ceiling (<= 1.25x)", guard.format_summary([rival], "check"))

    def test_the_cpu_of_a_suites_workloads_is_of_exactly_those_and_none_where_one_has_none(self) -> None:
        def rounds(head_cpu, base_cpu):
            def report(cpu):
                r = make_report("database", {w: (1000, None if c is None else c * 100.0) for w, c in cpu.items()})
                for wl in r["workloads"]:
                    wl["cpu_seconds"] = cpu[wl["name"]]
                return r

            return [(report(h), report(b)) for h, b in zip(head_cpu, base_cpu)]

        whole = rounds([{"a": 2.0, "b": 1.0, "c": 9.0}] * 3, [{"a": 1.0, "b": 1.0, "c": 1.0}] * 3)
        self.assertAlmostEqual(guard.workloads_cpu_ratio(whole, ["a", "b"]), 1.5)
        self.assertAlmostEqual(guard.workloads_cpu_ratio(whole, ["b"]), 1.0)
        self.assertIsNone(guard.workloads_cpu_ratio(whole, ["a", "gone"]))
        self.assertIsNone(guard.workloads_cpu_ratio(whole, []))
        self.assertIsNone(guard.workloads_cpu_ratio(rounds([{"a": 1.0, "first": None}], [{"a": 1.0, "first": None}]), ["a", "first"]))
        self.assertAlmostEqual(guard.workloads_cpu_ratio(rounds([{"a": 1.0}, {"a": 3.0}, {"a": 1.2}], [{"a": 1.0}] * 3), ["a"]), 1.2)

    def test_against_the_base_each_rival_suites_workloads_cpu_is_taken_from_the_full_rounds(self) -> None:
        calls: list[str] = []

        def make(side, per_round):
            def runner(only: str, workloads: list[str], _path: Path) -> dict:
                calls.append(side)
                n = calls.count(side)
                ops, cpu = per_round[n - 1]
                return {"reports": [make_report("database", {w: (ops.get(w, 1000), cpu.get(w, 10.0)) for w in workloads})]}

            return runner

        # w1's rate breaches and runs two rounds more, of w1 alone.
        head = make("head", [({"w1": 500}, {"w1": 20.0})] * 3 + [({"w1": 500}, {"w1": 90.0})] * 2)
        base = make("base", [({}, {})] * 5)
        cfg = {"ours_target": "database", "workloads": {"w1": {}, "w2": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("cluster", cfg, {"min_ops_ratio": 0.8}, Path(tmp), head, base, "the base", None, suite_workloads={"cluster": ["w1"], "rqlite": ["w1", "w2"]})
        self.assertAlmostEqual(outcome.suite_cpu["cluster"], 2.0)
        self.assertAlmostEqual(outcome.suite_cpu["rqlite"], 1.5)
        rows = {r["scope"]: r for r in outcome.footprint_rows}
        self.assertEqual(rows["footprint:cpu_ratio:cluster"]["metric"], "CPU of the cluster suite's workloads (this build / base)")
        summary = guard.format_summary([outcome], "check")
        self.assertIn("| CPU of the rqlite suite's workloads (this build / base) | 1.50x | - | PASS (median of 3) |", summary)

    def test_a_row_is_the_runners_only_if_every_breach_on_it_is(self) -> None:
        rows = [
            {"scope": "footprint:cpu_ratio", "metric": "Total CPU ratio (ours / ref)", "actual": 0.29, "unit": "x", "limit": 0.28, "passed": False, "samples": 3},
        ]
        rival, base = self.rival_and_base(
            [
                ("lookup", "ops_ratio", 0.9, 1.0, ">=", False),
                ("lookup", "cpu_ratio", 0.9, 0.87, "<=", False),
                ("footprint:cpu_ratio", "Total CPU ratio", 0.29, 0.28, "<=", False),
            ],
            [
                ("lookup", "ops_ratio", 1.0, 0.80, ">=", True),
                ("lookup", "cpu_ratio", 1.2, 1.25, "<=", True),
                ("footprint:cpu_ratio", "Total CPU ratio", 1.0, 1.25, "<=", True),
            ],
            footprint_rows=rows,
            suite_cpu={"postgres": 1.2},
        )
        guard.put_down_to_runner([rival], {"postgres": base}, self.BAND)
        self.assertEqual([c.metric for c in rival.runner_breaches], ["ops_ratio"])
        self.assertFalse(rival.workload_rows[0]["runner"])
        self.assertFalse(rival.footprint_rows[0]["runner"])
        summary = guard.format_summary([rival], "check")
        self.assertNotIn("| RUNNER", summary.split("### `")[1])
        # The footprint's breach, excused, with another not, on one row.
        rows = [{"scope": "footprint:peak_memory_bytes", "metric": "Peak memory", "actual": 21.0, "unit": "MB", "limit": 19.2, "passed": False, "samples": 1}]
        rival, base = self.rival_and_base(
            [("footprint:peak_memory_bytes", "Peak memory", 21.0, 19.2, "<=", False), ("footprint:peak_memory_bytes", "Total CPU ratio", 0.29, 0.28, "<=", False)],
            [("footprint:peak_memory_bytes", "Total CPU ratio", 1.0, 1.25, "<=", True)],
            footprint_rows=rows,
        )
        guard.put_down_to_runner([rival], {"postgres": base}, self.BAND)
        self.assertEqual(len(rival.runner_breaches), 1)
        self.assertFalse(rival.footprint_rows[0]["runner"])

    def test_a_rivals_breach_that_passes_against_the_base_is_put_down_to_the_runner(self) -> None:
        rival, base = self.rival_and_base(
            [("lookup", "ops_ratio", 1.05, 0.96, ">=", True), ("lookup", "cpu_ratio", 0.90, 0.87, "<=", False)],
            [("lookup", "ops_ratio", 1.02, 0.80, ">=", True), ("lookup", "cpu_ratio", 0.97, 1.25, "<=", True)],
        )
        self.assertFalse(rival.passed)
        guard.put_down_to_runner([rival], {"postgres": base}, self.BAND)
        self.assertTrue(rival.passed)
        self.assertEqual([c.metric for c in rival.runner_breaches], ["cpu_ratio"])
        self.assertEqual(rival.runner_breaches[0].runner, "against the base 0.97x, within the runner's band (<= 1.10x)")
        self.assertTrue(rival.workload_rows[0]["runner"])
        summary = guard.format_summary([rival, base], "check")
        self.assertIn("## Benchmark regression guard: PASS, with 1 limit breached by the runner", summary)
        self.assertIn("### Breached by the runner, not by this build", summary)
        self.assertIn("- `database` vs `Postgres 16`, lookup: CPU per operation 0.90x, limit <= 0.87x; against the base 0.97x, within the runner's band (<= 1.10x)", summary)
        self.assertIn("| RUNNER (median of 3): CPU per operation against the base 0.97x, within the runner's band (<= 1.10x) |", summary)

    def test_a_rivals_breach_is_this_builds_where_the_base_breached_too(self) -> None:
        rival, base = self.rival_and_base(
            [("lookup", "cpu_ratio", 0.90, 0.87, "<=", False)],
            [("lookup", "cpu_ratio", 1.40, 1.25, "<=", False)],
        )
        guard.put_down_to_runner([rival], {"postgres": base}, self.BAND)
        self.assertFalse(rival.passed)
        self.assertEqual(rival.runner_breaches, [])
        self.assertFalse(rival.workload_rows[0]["runner"])
        summary = guard.format_summary([rival, base], "check")
        self.assertTrue(summary.startswith("## Benchmark regression guard: FAIL\n"))
        self.assertNotIn("RUNNER", summary)
        # Even with a band set wider than the base's limit, a figure that
        # breached against the base excuses nothing.
        rival, base = self.rival_and_base(
            [("lookup", "cpu_ratio", 0.90, 0.87, "<=", False)],
            [("lookup", "cpu_ratio", 1.30, 1.25, "<=", False)],
        )
        guard.put_down_to_runner([rival], {"postgres": base}, {"max_cpu_ratio": 1.50})
        self.assertFalse(rival.passed)

    def test_a_rivals_breach_is_excused_only_by_the_same_figure_against_the_base(self) -> None:
        # The rate passed against the base; the CPU, which breached against
        # the rival, was not held against the base (a limit of null).
        rival, base = self.rival_and_base(
            [("lookup", "cpu_ratio", 0.90, 0.87, "<=", False)],
            [("lookup", "ops_ratio", 1.02, 0.80, ">=", True)],
        )
        guard.put_down_to_runner([rival], {"postgres": base}, self.BAND)
        self.assertFalse(rival.passed)
        # A workload the base does not measure at all.
        rival, base = self.rival_and_base(
            [("new", "ops_ratio", 0.5, 0.96, ">=", False)],
            [("lookup", "ops_ratio", 1.02, 0.80, ">=", True)],
        )
        guard.put_down_to_runner([rival], {"postgres": base}, self.BAND)
        self.assertFalse(rival.passed)

    def test_a_rivals_breach_without_a_base_or_with_a_broken_one_fails(self) -> None:
        rival, base = self.rival_and_base(
            [("lookup", "cpu_ratio", 0.90, 0.87, "<=", False)],
            [("lookup", "cpu_ratio", 0.97, 1.25, "<=", True)],
        )
        guard.put_down_to_runner([rival], {}, self.BAND)
        self.assertFalse(rival.passed)
        # The base comparison of another target does not excuse it.
        guard.put_down_to_runner([rival], {"sqlite": base}, self.BAND)
        self.assertFalse(rival.passed)
        rival, base = self.rival_and_base(
            [("lookup", "cpu_ratio", 0.90, 0.87, "<=", False)],
            [("lookup", "cpu_ratio", 0.97, 1.25, "<=", True)],
            base_errors=["postgres against base: missing workload 'other'"],
        )
        guard.put_down_to_runner([rival], {"postgres": base}, self.BAND)
        self.assertFalse(rival.passed)

    def test_a_suites_total_cpu_is_excused_by_the_total_cpu_against_the_base_and_memory_never(self) -> None:
        rows = [
            {"scope": "footprint:cpu_ratio", "metric": "Total CPU ratio (ours / ref)", "actual": 0.29, "unit": "x", "limit": 0.28, "passed": False, "samples": 3},
            {"scope": "footprint:peak_memory_bytes", "metric": "Peak memory", "actual": 21.0, "unit": "MB", "limit": 19.2, "passed": False, "samples": 3},
        ]
        rival, base = self.rival_and_base(
            [("footprint:cpu_ratio", "Total CPU ratio", 0.29, 0.28, "<=", False), ("footprint:peak_memory_bytes", "Peak memory", 21.0, 19.2, "<=", False)],
            [("footprint:cpu_ratio", "Total CPU ratio", 1.01, 1.25, "<=", True)],
            suite="rqlite",
            footprint_rows=rows,
            suite_cpu={"rqlite": 1.01},
        )
        guard.put_down_to_runner([rival], {"cluster": base}, self.BAND)
        self.assertFalse(rival.passed)
        self.assertEqual([c.metric for c in rival.runner_breaches], ["Total CPU ratio"])
        self.assertEqual([r.get("runner") for r in rival.footprint_rows], [True, False])
        summary = guard.format_summary([rival], "check")
        self.assertIn("| Total CPU ratio (ours / ref) | 0.29x | <= 0.28x | RUNNER (median of 3): total CPU against the base 1.01x, within the runner's band (<= 1.10x) |", summary)
        self.assertIn("| Peak memory | 21.0 MB | <= 19.2 MB | FAIL (median of 3) |", summary)
        self.assertIn("the suite: total CPU 0.29x, limit <= 0.28x; against the base 1.01x, within the runner's band (<= 1.10x)", summary)

    def test_against_the_base_the_total_cpu_is_the_median_of_the_full_rounds(self) -> None:
        calls: list[tuple[str, list[str]]] = []

        def make(side, cpu_s, ops):
            def runner(only: str, workloads: list[str], _path: Path) -> dict:
                calls.append((side, list(workloads)))
                n = sum(1 for c in calls if c[0] == side)
                return {"reports": [make_report("database", {w: (ops[n - 1], 10.0) for w in workloads}, cpu_s=cpu_s[n - 1])]}

            return runner

        # w1 breaches in the first rounds and runs two more; those, of w1
        # alone, are not whole runs, and their CPU is not the total.
        head = make("head", [14.0, 15.0, 9.0, 1.0, 1.0], [500, 500, 500, 1000, 1000])
        base = make("base", [10.0] * 5, [1000] * 5)
        cfg = {"ours_target": "database", "workloads": {"w1": {}, "w2": {}}}
        with tempfile.TemporaryDirectory() as tmp:
            outcome = guard.run_against_base("postgres", cfg, {"min_ops_ratio": 0.8, "max_total_cpu_ratio": 1.25}, Path(tmp), head, base, "the base", None)
        total = [c for c in outcome.checks if c.scope == "footprint:cpu_ratio"]
        self.assertEqual(len(total), 1)
        self.assertAlmostEqual(total[0].actual, 1.4)
        self.assertFalse(total[0].passed)
        self.assertEqual(total[0].samples, 3)
        self.assertEqual(len(calls), 10)

    def cluster_config(self) -> dict:
        router = "database, through a cluster's router"
        return {
            "cluster": {"ours_target": router, "ref_target": "database", "workloads": {"lookup": {"min_ops_ratio": 0.4}, "insert": {"min_ops_ratio": 0.65}}},
            "rqlite": {"ours_target": router, "ref_target": "rqlite", "workloads": {"lookup": {"min_ops_ratio": 1.77, "max_cpu_ratio": 0.25}, "transfer": {"min_ops_ratio": 0.7}}},
            "against_base": {"min_ops_ratio": 0.8, "max_cpu_ratio": 1.25, "max_total_cpu_ratio": 1.25, "runner_band": {"min_ops_ratio": 0.9, "max_cpu_ratio": 1.1, "max_total_cpu_ratio": 1.1}},
        }

    def test_against_the_base_the_cluster_is_its_router_on_every_workload_of_the_cluster_and_rqlite_suites(self) -> None:
        cfg = self.cluster_config()
        measured = guard.against_base_config("cluster", cfg, ["cluster", "rqlite"])
        self.assertEqual(measured["ours_target"], "database, through a cluster's router")
        self.assertEqual(list(measured["workloads"]), ["lookup", "insert", "transfer"])
        self.assertEqual(list(guard.against_base_config("cluster", cfg, ["rqlite"])["workloads"]), ["lookup", "transfer"])
        self.assertIsNone(guard.against_base_config("cluster", cfg, ["postgres"]))
        with self.assertRaisesRegex(ValueError, "more than one target"):
            guard.against_base_config("cluster", {**cfg, "rqlite": {**cfg["rqlite"], "ours_target": "other"}}, ["cluster", "rqlite"])

    def run_cluster_guard(self, *, base_cluster: bool, rqlite_lookup_ops: float, base_lookup_ratio: float, head_cpu: dict[str, float] | None = None, base_lacks: str | None = None):
        """`main()` on the cluster and rqlite suites, with a base. The
        router does `rqlite_lookup_ops` lookups a second beside rqlite's
        10,000, and this build's router `base_lookup_ratio` of what the
        base's does. Returns the exit code, the runners made, the calls
        each took, the summary and what was printed."""
        import contextlib
        import io
        from unittest import mock

        cfg = self.cluster_config()
        router = cfg["cluster"]["ours_target"]
        made: list[tuple[str, str, str | None]] = []
        calls: list[tuple[str, str, list[str]]] = []

        def make_runner(bench: Path, binary: Path, cluster: Path | None = None):
            made.append((bench.name, binary.name, cluster.name if cluster else None))
            side = "base" if bench.name.startswith("base") else "head"

            def runner(only: str, workloads: list[str], _path: Path) -> dict:
                calls.append((side, only, list(workloads)))
                if only == "cluster":
                    ops = 1000 * (base_lookup_ratio if side == "head" else 1.0)
                    cpu = (head_cpu or {}) if side == "head" else {}
                    return {"reports": [make_report(router, {w: (ops if w == "lookup" else 1000, cpu.get(w, 10.0)) for w in workloads}, cpu_s=5.0)]}
                reports = [make_report(router, {w: (rqlite_lookup_ops if w == "lookup" else 20_000, 10.0) for w in workloads}, cpu_s=5.0)]
                if "rqlite" in only:
                    reports.append(make_report("rqlite", {w: (10_000, 100.0) for w in workloads}, cpu_s=50.0))
                if "ours" in only:
                    reports.append(make_report("database", {w: (2000, 10.0) for w in workloads}, cpu_s=5.0))
                return {"reports": reports}

            return runner

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "t.json").write_text(json.dumps(cfg), encoding="utf-8")
            base_cfg = json.loads(json.dumps(cfg))
            if base_lacks is not None:
                for suite in ("cluster", "rqlite"):
                    base_cfg[suite]["workloads"].pop(base_lacks, None)
            (root / "base.json").write_text(json.dumps(base_cfg), encoding="utf-8")
            args = [
                "--suites", "cluster,rqlite", "--thresholds", str(root / "t.json"), "--bench", str(root / "bench"),
                "--binary", str(root / "database"), "--cluster-binary", str(root / "database-cluster"), "--out-dir", str(root / "out"),
                "--base-bench", str(root / "base-bench"), "--base-binary", str(root / "base-database"),
                "--base-thresholds", str(root / "base.json"), "--base-label", "the release before",
            ]
            if base_cluster:
                args += ["--base-cluster-binary", str(root / "base-database-cluster")]
            printed = io.StringIO()
            with mock.patch.object(guard, "make_subprocess_runner", side_effect=make_runner), contextlib.redirect_stdout(printed):
                code = guard.main(args)
            summary = (root / "out" / "summary.md").read_text(encoding="utf-8")
        return code, made, calls, summary, printed.getvalue()

    def test_the_guard_measures_the_cluster_against_its_base_and_puts_a_rivals_breach_it_passes_down_to_the_runner(self) -> None:
        # rqlite's floor for the lookup is 1.77; the router does 1.45 of
        # rqlite's rate, but as much as the base's router does.
        code, made, calls, summary, printed = self.run_cluster_guard(base_cluster=True, rqlite_lookup_ops=14_500, base_lookup_ratio=1.0)
        self.assertEqual(code, 0, summary)
        # The rivals' runner, then the cluster's comparison: this build's
        # router against the base's, each with its own build's cluster.
        self.assertEqual(made[-2:], [("bench", "database", "database-cluster"), ("base-bench", "base-database", "base-database-cluster")])
        against = [c for c in calls if c[1] == "cluster"]
        self.assertEqual({c[0] for c in against}, {"head", "base"})
        self.assertTrue(all(c[2] == ["lookup", "insert", "transfer"] for c in against))
        self.assertIn("`database, through a cluster's router` vs `database, through a cluster's router, built from the release before`", summary)
        self.assertIn("PASS, with 1 limit breached by the runner", summary)
        self.assertIn("| lookup | 14,500 | 10,000 | 1.45x (>= 1.77x) |", summary)
        self.assertIn("RUNNER (median of 3): rate against the base 1.00x, within the runner's band (>= 0.90x) |", summary)
        # The cluster's comparison takes each rival suite's workloads' CPU.
        self.assertIn("| CPU of the cluster suite's workloads (this build / base) | 1.00x | - |", summary)
        self.assertIn("| CPU of the rqlite suite's workloads (this build / base) | 1.00x | - |", summary)
        self.assertIn("::warning title=Benchmark guard: breached by the runner, not this build::`database, through a cluster's router` vs `rqlite`, lookup: rate 1.45x, limit >= 1.77x; against the base 1.00x, within the runner's band (>= 0.90x)", printed)

    def test_the_guard_takes_each_suites_cpu_over_every_workload_of_that_suite_and_none_where_the_base_lacks_one(self) -> None:
        # This build's transfer takes twice the CPU, its lookup and insert
        # the same: the rqlite suite (lookup, transfer) is 1.5 of the base,
        # the cluster suite (lookup, insert) 1.0.
        _, _, _, summary, _ = self.run_cluster_guard(base_cluster=True, rqlite_lookup_ops=20_000, base_lookup_ratio=1.0, head_cpu={"transfer": 20.0})
        self.assertIn("| CPU of the rqlite suite's workloads (this build / base) | 1.50x | - |", summary)
        self.assertIn("| CPU of the cluster suite's workloads (this build / base) | 1.00x | - |", summary)
        # A workload new since the base: the base runs no transfer, and the
        # rqlite suite's CPU is not had at all.
        _, _, _, summary, _ = self.run_cluster_guard(base_cluster=True, rqlite_lookup_ops=20_000, base_lookup_ratio=1.0, head_cpu={"transfer": 20.0}, base_lacks="transfer")
        self.assertIn("| CPU of the rqlite suite's workloads (this build / base) | - (not measured", summary)
        self.assertIn("| CPU of the cluster suite's workloads (this build / base) | 1.00x | - |", summary)

    def test_the_guard_fails_a_rivals_breach_where_the_cluster_breached_against_its_base_too(self) -> None:
        code, _, _, summary, printed = self.run_cluster_guard(base_cluster=True, rqlite_lookup_ops=14_500, base_lookup_ratio=0.7)
        self.assertEqual(code, 1)
        self.assertTrue(summary.startswith("## Benchmark regression guard: FAIL\n"))
        self.assertNotIn("RUNNER", summary)
        self.assertNotIn("::warning", printed)

    def test_without_the_bases_cluster_build_the_cluster_is_not_measured_against_it_and_its_breach_fails(self) -> None:
        code, made, calls, summary, printed = self.run_cluster_guard(base_cluster=False, rqlite_lookup_ops=14_500, base_lookup_ratio=1.0)
        self.assertEqual(code, 1)
        self.assertFalse(any(c[1] == "cluster" for c in calls))
        self.assertNotIn("built from the release before", summary)
        self.assertIn("no --base-cluster-binary", printed)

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
        limit_keys = {"min_ops_ratio", "max_cpu_ratio", "max_p99_ratio"}
        against = thresholds["against_base"]
        self.assertLessEqual(set(against), {"min_ops_ratio", "max_cpu_ratio", "max_total_cpu_ratio", "unsteady_base_spread", "runner_band"} | set(guard.AGAINST_BASE), "against_base: a key that is neither a limit nor a target measured against the base")
        # The runner's band is within the limits it narrows, and names only
        # figures the base holds.
        band = against["runner_band"]
        self.assertLessEqual(set(band), {"min_ops_ratio", "max_cpu_ratio", "max_total_cpu_ratio"} | set(guard.AGAINST_BASE))
        self.assertGreaterEqual(band["min_ops_ratio"], against["min_ops_ratio"])
        self.assertLessEqual(band["max_cpu_ratio"], against["max_cpu_ratio"])
        self.assertLessEqual(band["max_total_cpu_ratio"], against["max_total_cpu_ratio"])
        for name in guard.AGAINST_BASE:
            for wl_name, limits in band.get(name, {}).items():
                for key, value in limits.items():
                    held = against.get(name, {}).get(wl_name, {}).get(key, against.get(key))
                    self.assertIsNotNone(held, f"runner_band: {name}: {wl_name}: {key} bands a figure the base does not hold")
                    self.assertTrue(value >= held if key.startswith("min") else value <= held, f"runner_band: {name}: {wl_name}: {key} is wider than the limit")
        suites = [s for s in thresholds if s != "against_base"]
        for name in guard.AGAINST_BASE:
            measured = guard.against_base_config(name, thresholds, suites)
            self.assertIsNotNone(measured, f"against_base: no suite holds {name}")
            for wl_name, limits in against.get(name, {}).items():
                self.assertIn(wl_name, measured["workloads"], f"against_base: {name} measures no workload {wl_name!r}")
                self.assertLessEqual(set(limits), limit_keys, f"against_base: {name}: {wl_name}: not a limit")
        # The durable insert on one connection: its rate held against the
        # base on every target, by the unstalled estimate; its CPU, counted
        # in ticks, not.
        durable = "durable insert (1 connection)"
        for name in guard.AGAINST_BASE:
            own = against.get(name, {}).get(durable, {})
            self.assertNotIn("min_ops_ratio", own, f"against_base: {name}: {durable}: its rate is held")
            self.assertIsNone(own.get("max_cpu_ratio", "held"), f"against_base: {name}: {durable}: its CPU is not")
        # Every suite's target is measured against the base by one of them.
        self.assertEqual(set(guard.MEASURED_BY), set(suites))


if __name__ == "__main__":
    unittest.main()
