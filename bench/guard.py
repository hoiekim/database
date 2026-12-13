#!/usr/bin/env python3
"""Benchmark regression guard comparing database against SQLite and Postgres.

Runs `database-bench` with `--json`, evaluates ops/s ratios (`ours / ref`),
CPU us/op ratios (`ours / ref`), 99th-percentile latency ratios
(`ours / ref`), and memory/disk footprint ceilings against
`bench/thresholds.json`, and writes a Markdown report for
`$GITHUB_STEP_SUMMARY`.

When an initial run breaches a threshold, only the breached workload(s) (or the
full suite for a footprint breach) are run `--retries` additional times (default
2, giving 3 samples total) and judged by the median across all samples so that
neither a one-off VM blip nor a single lucky retry decides the outcome.

With `--base-binary` and `--base-bench`, built from another commit, this
build's own targets (embedded, the server, and with `--base-cluster-binary`
the cluster's router) are also measured against themselves as that commit
built them, in turn, and judged against the `against_base` floors and
ceilings: a rival that is slow by a wide margin hides a change of ours that
a ratio to it does not show. A rate there is judged by the more favourable
of the median of its rounds and each build's fastest round (a stall of
the disk only ever slows a round), and one that both builds measured
further apart than `unsteady_base_spread` from round to round is the
runner's.

The base also says whose a rival's breach is. A ratio to a rival moves
with the machine the run gets as well as with this build; a ratio to the
base, measured on that same machine in the same run, moves with this
build alone. So a rival's limit that breaches while the same workload's
same figure against the base is within the runner's band (`runner_band`
of `against_base`: what identical builds differ by on CI, narrower than
the base's own limits) is put down to the runner: it is reported, in the
summary and as a warning in the job's log, and does not fail the run. A
breach fails as before where the base's figure is outside that band
(though within the base's limits), where the base breached, where the
base did not hold that figure (no base, a workload it does not measure,
or a limit of `null`) or has no band for it, and always for memory and
disk, which are this build's own and no ratio to anything.
"""

from __future__ import annotations

import argparse
import json
import statistics
import subprocess
import sys
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable


MIB = 1024 * 1024


@dataclass
class CheckResult:
    suite: str
    scope: str  # workload name or "footprint:<metric>"
    metric: str
    actual: float
    limit: float
    comparator: str  # ">=" or "<="
    passed: bool
    samples: int = 1
    detail: str = ""
    # Why a breach is not this build's: the same figure against the base,
    # which passed in this run (see `put_down_to_runner`).
    runner: str = ""

    @property
    def held(self) -> bool:
        """Whether this check lets the run pass."""
        return self.passed or bool(self.runner)


@dataclass
class SuiteOutcome:
    suite: str
    ours_target: str
    ref_target: str
    ours_report: dict[str, Any]
    ref_report: dict[str, Any]
    workload_rows: list[dict[str, Any]] = field(default_factory=list)
    footprint_rows: list[dict[str, Any]] = field(default_factory=list)
    checks: list[CheckResult] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)
    # Against the base only: the CPU of each rival suite's own workloads,
    # this build's over the base's (median of the full rounds), or None
    # where one of them has no CPU or the base runs did not measure it.
    suite_cpu: dict[str, float | None] = field(default_factory=dict)

    @property
    def passed(self) -> bool:
        return not self.errors and all(c.held for c in self.checks)

    @property
    def runner_breaches(self) -> list[CheckResult]:
        return [c for c in self.checks if not c.passed and c.runner]


def index_reports(payload: dict[str, Any]) -> dict[str, dict[str, Any]]:
    reports = payload.get("reports")
    if not isinstance(reports, list):
        raise ValueError("benchmark JSON missing 'reports' list")
    indexed: dict[str, dict[str, Any]] = {}
    for entry in reports:
        name = entry.get("name")
        if isinstance(name, str):
            indexed[name] = entry
    return indexed


def index_workloads(report: dict[str, Any]) -> dict[str, dict[str, Any]]:
    indexed: dict[str, dict[str, Any]] = {}
    for entry in report.get("workloads", []):
        name = entry.get("name")
        if isinstance(name, str):
            indexed[name] = entry
    return indexed


def evaluate_workloads(
    suite: str,
    workload_samples: dict[str, list[tuple[dict[str, Any] | None, dict[str, Any] | None]]],
    rules: dict[str, dict[str, Any]],
    unstalled: bool = False,
) -> tuple[list[dict[str, Any]], list[CheckResult], list[str]]:
    """Each workload's figures, ours over the reference's, by the median of
    their samples, checked against `rules`. With `unstalled` (this build
    against the base), the rate is the more favourable of that median and
    `unstalled_ratio`: a stall of the disk slows the rounds it falls in and
    never speeds one, so the fastest round of each is what it does unstalled
    on this runner. A lucky round of the base is outvoted by the median; one
    of this build's is not, and carries it. A change that slows every round
    lowers both, and fails; one that slows only some of its rounds, by any
    amount, passes on the rate."""
    rows: list[dict[str, Any]] = []
    checks: list[CheckResult] = []
    errors: list[str] = []

    for name, spec in rules.items():
        samples = workload_samples.get(name)
        if not samples:
            errors.append(f"{suite}: missing workload '{name}'")
            continue

        sample_count = len(samples)
        ours_ops_vals: list[float] = []
        ref_ops_vals: list[float] = []
        ops_ratios: list[float] = []
        ours_cpu_vals: list[float] = []
        ref_cpu_vals: list[float] = []
        cpu_ratios: list[float] = []
        p99_ratios: list[float] = []
        sample_error = False

        for idx, (ours, ref) in enumerate(samples):
            if ours is None:
                errors.append(f"{suite}: missing workload '{name}' in ours report (sample {idx + 1}/{sample_count})")
                sample_error = True
                break
            if ref is None:
                errors.append(f"{suite}: missing workload '{name}' in ref report (sample {idx + 1}/{sample_count})")
                sample_error = True
                break

            ours_ops = ours.get("ops_per_sec")
            ref_ops = ref.get("ops_per_sec")
            if not isinstance(ours_ops, (int, float)) or not isinstance(ref_ops, (int, float)) or ours_ops <= 0 or ref_ops <= 0:
                errors.append(f"{suite}: invalid ops_per_sec for '{name}' (ours={ours_ops}, ref={ref_ops}, sample {idx + 1}/{sample_count})")
                sample_error = True
                break
            ours_ops_vals.append(float(ours_ops))
            ref_ops_vals.append(float(ref_ops))
            ops_ratios.append(float(ours_ops) / float(ref_ops))

            ours_cpu = ours.get("cpu_us_per_op")
            ref_cpu = ref.get("cpu_us_per_op")
            if isinstance(ours_cpu, (int, float)) and isinstance(ref_cpu, (int, float)) and ours_cpu > 0 and ref_cpu > 0:
                ours_cpu_vals.append(float(ours_cpu))
                ref_cpu_vals.append(float(ref_cpu))
                cpu_ratios.append(float(ours_cpu) / float(ref_cpu))

            ours_p99 = ours.get("p99_us")
            ref_p99 = ref.get("p99_us")
            if isinstance(ours_p99, (int, float)) and isinstance(ref_p99, (int, float)) and ours_p99 > 0 and ref_p99 > 0:
                p99_ratios.append(float(ours_p99) / float(ref_p99))

        if sample_error:
            continue

        ops_ratio = statistics.median(ops_ratios)
        if unstalled:
            ops_ratio = max(ops_ratio, unstalled_ratio(ours_ops_vals, ref_ops_vals))
        ours_ops_med = statistics.median(ours_ops_vals)
        ref_ops_med = statistics.median(ref_ops_vals)

        has_all_cpu = len(cpu_ratios) == sample_count
        cpu_ratio: float | None = statistics.median(cpu_ratios) if has_all_cpu else None
        ours_cpu_med: float | None = statistics.median(ours_cpu_vals) if has_all_cpu else None
        ref_cpu_med: float | None = statistics.median(ref_cpu_vals) if has_all_cpu else None
        # The 99th percentile of each one's operations: how long the
        # slowest of them take, ours over the reference's.
        p99_ratio: float | None = statistics.median(p99_ratios) if len(p99_ratios) == sample_count else None

        workload_passed = True

        min_ops_ratio = spec.get("min_ops_ratio")
        if min_ops_ratio is not None:
            ok = ops_ratio >= float(min_ops_ratio)
            workload_passed = workload_passed and ok
            checks.append(
                CheckResult(
                    suite=suite,
                    scope=name,
                    metric="ops_ratio",
                    actual=ops_ratio,
                    limit=float(min_ops_ratio),
                    comparator=">=",
                    passed=ok,
                    samples=sample_count,
                )
            )

        max_cpu_ratio = spec.get("max_cpu_ratio")
        if max_cpu_ratio is not None:
            if cpu_ratio is None:
                errors.append(f"{suite}: missing or non-positive cpu_us_per_op for '{name}'")
                workload_passed = False
            else:
                ok = cpu_ratio <= float(max_cpu_ratio)
                workload_passed = workload_passed and ok
                checks.append(
                    CheckResult(
                        suite=suite,
                        scope=name,
                        metric="cpu_ratio",
                        actual=cpu_ratio,
                        limit=float(max_cpu_ratio),
                        comparator="<=",
                        passed=ok,
                        samples=sample_count,
                    )
                )

        max_p99_ratio = spec.get("max_p99_ratio")
        if max_p99_ratio is not None:
            if p99_ratio is None:
                errors.append(f"{suite}: missing or non-positive p99_us for '{name}'")
                workload_passed = False
            else:
                ok = p99_ratio <= float(max_p99_ratio)
                workload_passed = workload_passed and ok
                checks.append(
                    CheckResult(
                        suite=suite,
                        scope=name,
                        metric="p99_ratio",
                        actual=p99_ratio,
                        limit=float(max_p99_ratio),
                        comparator="<=",
                        passed=ok,
                        samples=sample_count,
                    )
                )

        rows.append(
            {
                "name": name,
                "ours_ops": ours_ops_med,
                "ref_ops": ref_ops_med,
                "ops_ratio": ops_ratio,
                "min_ops_ratio": float(min_ops_ratio) if min_ops_ratio is not None else None,
                "ours_cpu_us": ours_cpu_med,
                "ref_cpu_us": ref_cpu_med,
                "cpu_ratio": cpu_ratio,
                "max_cpu_ratio": float(max_cpu_ratio) if max_cpu_ratio is not None else None,
                "p99_ratio": p99_ratio,
                "max_p99_ratio": float(max_p99_ratio) if max_p99_ratio is not None else None,
                "passed": workload_passed,
                "samples": sample_count,
            }
        )

    return rows, checks, errors


def unstalled_ratio(ours: list[float], ref: list[float]) -> float:
    """Ours over the reference's, each at the fastest of its rounds."""
    return max(ours) / max(ref)


def unsteady_base(samples: list[tuple[dict[str, Any] | None, dict[str, Any] | None]]) -> float | None:
    """How far apart the base's own rounds of a workload are: the fastest
    over the slowest. None where a round has no rate."""
    rates = [b.get("ops_per_sec") for _, b in samples if b is not None]
    if not rates or not all(isinstance(r, (int, float)) and r > 0 for r in rates):
        return None
    return max(rates) / min(rates)


def evaluate_footprint(
    suite: str,
    report_samples: list[tuple[dict[str, Any], dict[str, Any]]],
    spec: dict[str, Any],
) -> tuple[list[dict[str, Any]], list[CheckResult], list[str]]:
    rows: list[dict[str, Any]] = []
    checks: list[CheckResult] = []
    errors: list[str] = []
    sample_count = len(report_samples)

    def check_mb(field_key: str, limit_key: str, label: str) -> None:
        limit = spec.get(limit_key)
        vals: list[float] = []
        for ours_report, _ in report_samples:
            raw = ours_report.get(field_key)
            if isinstance(raw, (int, float)):
                vals.append(float(raw) / MIB)
        has_all = len(vals) == sample_count and sample_count > 0
        if limit is None:
            if has_all:
                rows.append({"scope": f"footprint:{field_key}", "metric": label, "actual": statistics.median(vals), "unit": "MB", "limit": None, "passed": True, "samples": sample_count})
            return
        if not has_all:
            errors.append(f"{suite}: missing {field_key} in ours report")
            return
        actual = statistics.median(vals)
        ok = actual <= float(limit)
        checks.append(
            CheckResult(
                suite=suite,
                scope=f"footprint:{field_key}",
                metric=label,
                actual=actual,
                limit=float(limit),
                comparator="<=",
                passed=ok,
                samples=sample_count,
            )
        )
        rows.append({"scope": f"footprint:{field_key}", "metric": label, "actual": actual, "unit": "MB", "limit": float(limit), "passed": ok, "samples": sample_count})

    check_mb("idle_memory_bytes", "max_idle_memory_mb", "Idle memory")
    check_mb("peak_memory_bytes", "max_peak_memory_mb", "Peak memory")
    check_mb("disk_data_bytes", "max_disk_data_mb", "Disk data")

    max_cpu_ratio = spec.get("max_cpu_ratio")
    ours_cpu_vals: list[float] = []
    ref_cpu_vals: list[float] = []
    cpu_ratios: list[float] = []
    for ours_report, ref_report in report_samples:
        ours_cpu = ours_report.get("cpu_seconds")
        ref_cpu = ref_report.get("cpu_seconds")
        if isinstance(ours_cpu, (int, float)) and isinstance(ref_cpu, (int, float)) and ours_cpu > 0 and ref_cpu > 0:
            ours_cpu_vals.append(float(ours_cpu))
            ref_cpu_vals.append(float(ref_cpu))
            cpu_ratios.append(float(ours_cpu) / float(ref_cpu))

    has_all_cpu = len(cpu_ratios) == sample_count and sample_count > 0
    if max_cpu_ratio is not None:
        if not has_all_cpu:
            errors.append(f"{suite}: missing or non-positive total cpu_seconds")
        else:
            cpu_ratio = statistics.median(cpu_ratios)
            ours_cpu_med = statistics.median(ours_cpu_vals)
            ref_cpu_med = statistics.median(ref_cpu_vals)
            ok = cpu_ratio <= float(max_cpu_ratio)
            checks.append(
                CheckResult(
                    suite=suite,
                    scope="footprint:cpu_ratio",
                    metric="Total CPU ratio",
                    actual=cpu_ratio,
                    limit=float(max_cpu_ratio),
                    comparator="<=",
                    passed=ok,
                    samples=sample_count,
                )
            )
            rows.append(
                {
                    "scope": "footprint:cpu_ratio",
                    "metric": "Total CPU ratio (ours / ref)",
                    "actual": cpu_ratio,
                    "unit": "x",
                    "limit": float(max_cpu_ratio),
                    "passed": ok,
                    "samples": sample_count,
                    "detail": f"{ours_cpu_med:.2f}s / {ref_cpu_med:.2f}s",
                }
            )
    elif has_all_cpu:
        cpu_ratio = statistics.median(cpu_ratios)
        ours_cpu_med = statistics.median(ours_cpu_vals)
        ref_cpu_med = statistics.median(ref_cpu_vals)
        rows.append(
            {
                "scope": "footprint:cpu_ratio",
                "metric": "Total CPU ratio (ours / ref)",
                "actual": cpu_ratio,
                "unit": "x",
                "limit": None,
                "passed": True,
                "samples": sample_count,
                "detail": f"{ours_cpu_med:.2f}s / {ref_cpu_med:.2f}s",
            }
        )

    return rows, checks, errors


RunnerFn = Callable[[str, list[str], Path], dict[str, Any]]


def make_subprocess_runner(bench_bin: Path, server_bin: Path, cluster_bin: Path | None = None) -> RunnerFn:
    def run_bench(only: str, workloads: list[str], json_path: Path) -> dict[str, Any]:
        cmd = [
            str(bench_bin),
            "--binary",
            str(server_bin),
        ]
        # The server built with the `cluster` feature, for the `cluster`
        # target alone: every other target runs the ordinary build.
        if cluster_bin is not None:
            cmd.extend(["--cluster-binary", str(cluster_bin)])
        cmd.extend(
            [
                "--only",
                only,
                "--json",
                str(json_path),
            ]
        )
        for workload in workloads:
            cmd.extend(["--workload", workload])
        print(f"+ {' '.join(cmd)}", flush=True)
        proc = subprocess.run(cmd, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"bench exited with status {proc.returncode} for --only {only}")
        return json.loads(json_path.read_text(encoding="utf-8"))

    return run_bench


def run_pair(
    suite: str,
    ours_target: str,
    ref_target: str,
    workloads: list[str],
    out_dir: Path,
    tag: str,
    runner: RunnerFn,
) -> tuple[dict[str, Any], dict[str, Any]]:
    if suite == "sqlite":
        # Run embedded and SQLite in separate processes so VmHWM and own_cpu
        # reflect each target alone (see INSIDE in bench/src/main.rs).
        emb_json = runner("embedded", workloads, out_dir / f"{suite}-{tag}-embedded.json")
        sql_json = runner("sqlite", workloads, out_dir / f"{suite}-{tag}-sqlite.json")
        emb_reports = index_reports(emb_json)
        sql_reports = index_reports(sql_json)
        if ours_target not in emb_reports:
            raise RuntimeError(f"{suite}: expected target '{ours_target}' not found in embedded JSON")
        if ref_target not in sql_reports:
            raise RuntimeError(f"{suite}: expected target '{ref_target}' not found in sqlite JSON")
        return emb_reports[ours_target], sql_reports[ref_target]

    if suite == "postgres":
        pg_json = runner("ours,postgres", workloads, out_dir / f"{suite}-{tag}.json")
        reports = index_reports(pg_json)
        if ours_target not in reports:
            raise RuntimeError(f"{suite}: expected target '{ours_target}' not found in postgres JSON")
        if ref_target not in reports:
            raise RuntimeError(f"{suite}: expected target '{ref_target}' not found in postgres JSON (is Postgres installed and running?)")
        return reports[ours_target], reports[ref_target]

    if suite == "cluster":
        # The ordinary build on its own, and the cluster's build behind
        # its router, one after the other in one invocation: the ratio is
        # what a cluster costs a request, and a first connection.
        cl_json = runner("ours,cluster", workloads, out_dir / f"{suite}-{tag}.json")
        reports = index_reports(cl_json)
        if ours_target not in reports:
            raise RuntimeError(f"{suite}: expected target '{ours_target}' not found in cluster JSON (was --cluster-binary built with the cluster feature?)")
        if ref_target not in reports:
            raise RuntimeError(f"{suite}: expected target '{ref_target}' not found in cluster JSON")
        return reports[ours_target], reports[ref_target]

    if suite == "rqlite":
        # The cluster's build behind its router, and rqlite as a single
        # node, on the workloads the SQLite family runs. rqlite is a
        # program of somebody else's, found where BENCH_RQLITED says: a
        # run without it has nothing to compare with, and fails for it.
        rq_json = runner("cluster,rqlite", workloads, out_dir / f"{suite}-{tag}.json")
        reports = index_reports(rq_json)
        if ours_target not in reports:
            raise RuntimeError(f"{suite}: expected target '{ours_target}' not found in rqlite JSON (was --cluster-binary built with the cluster feature?)")
        if ref_target not in reports:
            raise RuntimeError(f"{suite}: expected target '{ref_target}' not found in rqlite JSON (is rqlited installed, and BENCH_RQLITED set?)")
        return reports[ours_target], reports[ref_target]

    raise ValueError(f"unknown suite: {suite}")


def run_suite(
    suite: str,
    config: dict[str, Any],
    out_dir: Path,
    runner: RunnerFn,
    retries: int = 2,
) -> SuiteOutcome:
    if retries < 0:
        raise ValueError(f"retries must be >= 0, got {retries}")
    ours_target = config["ours_target"]
    ref_target = config["ref_target"]
    workload_rules: dict[str, dict[str, Any]] = config["workloads"]
    footprint_rules: dict[str, Any] = config.get("footprint", {})
    all_workloads = list(workload_rules.keys())

    ours_report, ref_report = run_pair(suite, ours_target, ref_target, all_workloads, out_dir, "run0", runner)
    report_samples: list[tuple[dict[str, Any], dict[str, Any]]] = [(ours_report, ref_report)]

    ours_wl = index_workloads(ours_report)
    ref_wl = index_workloads(ref_report)
    workload_samples: dict[str, list[tuple[dict[str, Any] | None, dict[str, Any] | None]]] = {
        name: [(ours_wl.get(name), ref_wl.get(name))] for name in all_workloads
    }

    wl_rows, wl_checks, wl_errors = evaluate_workloads(suite, workload_samples, workload_rules)
    fp_rows, fp_checks, fp_errors = evaluate_footprint(suite, report_samples, footprint_rules)

    if retries > 0 and not wl_errors and not fp_errors:
        failed_fp = [c for c in fp_checks if not c.passed]
        failed_wl = sorted({c.scope for c in wl_checks if not c.passed})

        if failed_fp:
            print(
                f"[{suite}] footprint check breached; running {retries} confirmation full-suite pass(es) for median of {retries + 1}",
                flush=True,
            )
            for attempt in range(1, retries + 1):
                retry_ours, retry_ref = run_pair(suite, ours_target, ref_target, all_workloads, out_dir, f"retry{attempt}-full", runner)
                report_samples.append((retry_ours, retry_ref))
                retry_ours_wl = index_workloads(retry_ours)
                retry_ref_wl = index_workloads(retry_ref)
                for name in all_workloads:
                    workload_samples[name].append((retry_ours_wl.get(name), retry_ref_wl.get(name)))
            wl_rows, wl_checks, wl_errors = evaluate_workloads(suite, workload_samples, workload_rules)
            fp_rows, fp_checks, fp_errors = evaluate_footprint(suite, report_samples, footprint_rules)
        elif failed_wl:
            print(
                f"[{suite}] {len(failed_wl)} workload(s) breached; running {retries} targeted confirmation pass(es) for median of {retries + 1}: {', '.join(failed_wl)}",
                flush=True,
            )
            for attempt in range(1, retries + 1):
                retry_ours, retry_ref = run_pair(suite, ours_target, ref_target, failed_wl, out_dir, f"retry{attempt}", runner)
                retry_ours_wl = index_workloads(retry_ours)
                retry_ref_wl = index_workloads(retry_ref)
                for name in failed_wl:
                    workload_samples[name].append((retry_ours_wl.get(name), retry_ref_wl.get(name)))
            wl_rows, wl_checks, wl_errors = evaluate_workloads(suite, workload_samples, workload_rules)

    return SuiteOutcome(
        suite=suite,
        ours_target=ours_target,
        ref_target=ref_target,
        ours_report=ours_report,
        ref_report=ref_report,
        workload_rows=wl_rows,
        footprint_rows=fp_rows,
        checks=wl_checks + fp_checks,
        errors=wl_errors + fp_errors,
    )


# What is measured against itself built from the base, by the name its
# limits go by in `against_base`, and what the benchmark runs it as, by
# itself: the embedded engine, the server, and the cluster's router.
AGAINST_BASE = {"sqlite": "embedded", "postgres": "ours", "cluster": "cluster"}

# Which of those holds the target of each suite of rivals: the one whose
# breaches against the base say whether a breach of that suite's limits
# is this build's. The cluster and rqlite suites both measure the router.
MEASURED_BY = {"sqlite": "sqlite", "postgres": "postgres", "cluster": "cluster", "rqlite": "cluster"}


def against_base_config(name: str, config: dict[str, Any], suites: list[str]) -> dict[str, Any] | None:
    """What the comparison `name` measures, given the suites of this run:
    the target of the suites it holds, on every workload any of them
    names, in the order they name them. None where no such suite runs."""
    members = [suite for suite in suites if MEASURED_BY.get(suite) == name]
    if not members:
        return None
    targets = {config[suite]["ours_target"] for suite in members}
    if len(targets) != 1:
        raise ValueError(f"against the base, {name} holds suites of more than one target: {sorted(targets)}")
    workloads: dict[str, dict[str, Any]] = {}
    for suite in members:
        for workload in config[suite]["workloads"]:
            workloads.setdefault(workload, {})
    return {"ours_target": targets.pop(), "workloads": workloads}


def run_against_base(
    suite: str,
    config: dict[str, Any],
    limits: dict[str, Any],
    out_dir: Path,
    head: RunnerFn,
    base: RunnerFn,
    base_label: str,
    known: set[str] | None,
    rounds: int = 3,
    retries: int = 2,
    suite_workloads: dict[str, list[str]] | None = None,
) -> SuiteOutcome:
    """This build's own target of `suite` against the same target built
    from the base, each run by its own build's benchmark: the two run in
    turn, `rounds` times, which goes first alternating from round to
    round so that a machine that slows or speeds over the run favours
    neither, and each workload is judged by the median of its rounds'
    ratios, this build's over the base's. A workload that breaches runs
    `retries` rounds more, and is judged by the median of them all.
    Workloads the base does not know (`known`, the workloads of its own
    thresholds) are new, and have nothing to be measured against.

    The CPU of each whole run, this build's over the base's, is judged
    by the median of the first `rounds`, which ran every workload, against
    `max_total_cpu_ratio`: it is what a rival's total CPU ratio is put
    down to the runner by, but of different work from any one suite's.
    So for each suite of `suite_workloads` (a rival suite, and the
    workloads it holds) the CPU of exactly those workloads, this build's
    over the base's, is taken from the same full rounds: a rival suite's
    total CPU ratio is put down to the runner by that alone."""
    if rounds < 1:
        raise ValueError(f"rounds must be >= 1, got {rounds}")
    if retries < 0:
        raise ValueError(f"retries must be >= 0, got {retries}")
    target = config["ours_target"]
    names = [name for name in config["workloads"] if known is None or name in known]
    new = [name for name in config["workloads"] if name not in names]
    defaults = {key: limits[key] for key in ("min_ops_ratio", "max_cpu_ratio") if key in limits}
    rules = {name: {**defaults, **limits.get(suite, {}).get(name, {})} for name in names}
    samples: dict[str, list[tuple[dict[str, Any] | None, dict[str, Any] | None]]] = {name: [] for name in names}
    # Each full round's reports, this build's and the base's.
    whole: list[tuple[dict[str, Any], dict[str, Any]]] = []

    def run_round(n: int, workloads: list[str]) -> None:
        sides = [("base", base), ("head", head)] if n % 2 else [("head", head), ("base", base)]
        got: dict[str, dict[str, Any]] = {}
        for side, runner in sides:
            payload = runner(AGAINST_BASE[suite], workloads, out_dir / f"{suite}-against-base-{side}-round{n}.json")
            reports = index_reports(payload)
            if target not in reports:
                raise RuntimeError(f"{suite}: expected target '{target}' not found in the {side} build's JSON")
            got[side] = reports[target]
        if n <= rounds:
            whole.append((got["head"], got["base"]))
        head_wl, base_wl = index_workloads(got["head"]), index_workloads(got["base"])
        for name in workloads:
            samples[name].append((head_wl.get(name), base_wl.get(name)))

    errors: list[str] = []
    rows: list[dict[str, Any]] = []
    checks: list[CheckResult] = []
    footprint_rows: list[dict[str, Any]] = []
    if names:
        for n in range(1, rounds + 1):
            run_round(n, names)
        rows, checks, errors = evaluate_workloads(f"{suite} against base", samples, rules, unstalled=True)
        failed = sorted({c.scope for c in checks if not c.passed})
        if retries > 0 and failed and not errors:
            print(
                f"[{suite} against base] {len(failed)} workload(s) breached; running {retries} more round(s) for the median of {rounds + retries}: {', '.join(failed)}",
                flush=True,
            )
            for n in range(rounds + 1, rounds + retries + 1):
                run_round(n, failed)
            rows, checks, errors = evaluate_workloads(f"{suite} against base", samples, rules, unstalled=True)
        # A rate the base itself could not hold steady on this runner: its
        # own rounds of the workload too far apart to say what either build
        # does. Reported as the runner's, and not failed.
        unsteady = limits.get("unsteady_base_spread")
        if unsteady is not None:
            for check in checks:
                if check.metric != "ops_ratio" or check.passed:
                    continue
                spread = unsteady_base(samples[check.scope])
                # This build's rounds as far apart too: a change that is
                # steadily slower, and leaves the disk to stall the base's
                # next round with what it wrote, is not excused.
                own = unsteady_base([(None, h) for h, _ in samples[check.scope]])
                if spread is not None and own is not None and spread > float(unsteady) and own > float(unsteady):
                    check.runner = f"the base's own rounds of it were {spread:.1f}x apart and this build's {own:.1f}x (unsteady past {float(unsteady):.1f}x): this runner's disk could not measure it"
            for row in rows:
                mine = [c for c in checks if c.scope == row["name"] and not c.passed]
                row["runner"] = bool(mine) and all(c.runner for c in mine)
                if row["runner"]:
                    row["runner_why"] = "; ".join(c.runner for c in mine)
        # Only the total CPU: memory and disk are held to ceilings of their
        # own by the rivals' suites, and are no ratio to the base.
        footprint_rows, fp_checks, fp_errors = evaluate_footprint(f"{suite} against base", whole, {"max_cpu_ratio": limits.get("max_total_cpu_ratio")})
        footprint_rows = [row for row in footprint_rows if row["scope"] == "footprint:cpu_ratio"]
        for row in footprint_rows:
            if row["scope"] == "footprint:cpu_ratio":
                row["metric"] = "Total CPU ratio (this build / base)"
        checks += fp_checks
        errors += fp_errors
    suite_cpu: dict[str, float | None] = {}
    for rival, workloads in (suite_workloads or {}).items():
        ratio = workloads_cpu_ratio(whole, workloads)
        suite_cpu[rival] = ratio
        footprint_rows.append(
            {
                "scope": f"footprint:cpu_ratio:{rival}",
                "metric": f"CPU of the {rival} suite's workloads (this build / base)",
                "actual": ratio if ratio is not None else float("nan"),
                "unit": "x",
                "limit": None,
                "passed": True,
                "samples": len(whole),
                "detail": "" if ratio is not None else "not measured: one of them reports no CPU, or is not run against the base",
            }
        )
    for name in new:
        print(f"[{suite} against base] '{name}' is new: {base_label} has no such workload", flush=True)
    return SuiteOutcome(
        suite=f"{suite} against base",
        ours_target=target,
        ref_target=f"{target}, built from {base_label}",
        ours_report={},
        ref_report={},
        workload_rows=rows,
        footprint_rows=footprint_rows,
        checks=checks,
        errors=errors,
        suite_cpu=suite_cpu,
    )


def workloads_cpu_ratio(whole: list[tuple[dict[str, Any], dict[str, Any]]], workloads: list[str]) -> float | None:
    """The CPU of `workloads` together, this build's over the base's, by
    the median of the rounds in `whole`; None if any round lacks one of
    them or its CPU on either side."""
    ratios: list[float] = []
    for head, base in whole:
        sums = []
        for report in (head, base):
            got = index_workloads(report)
            cpu = [got.get(name, {}).get("cpu_seconds") for name in workloads]
            if not workloads or not all(isinstance(c, (int, float)) and c > 0 for c in cpu):
                return None
            sums.append(sum(cpu))
        ratios.append(sums[0] / sums[1])
    return statistics.median(ratios) if ratios else None


# The key of a runner's band, by the figure it bands: the same keys as
# the limits against the base, of which the band is a narrower kind.
BAND_KEYS = {"ops_ratio": "min_ops_ratio", "cpu_ratio": "max_cpu_ratio", "p99_ratio": "max_p99_ratio", "Total CPU ratio": "max_total_cpu_ratio"}


def runner_band(bands: dict[str, Any], name: str, scope: str, metric: str) -> float | None:
    """The band that a figure against the base must fall within for a
    rival's breach of it to be the runner's: a workload's own under
    `bands[name][scope]`, else the default, else none."""
    key = BAND_KEYS.get(metric)
    if key is None:
        return None
    own = bands.get(name, {}).get(scope, {})
    value = own[key] if key in own else bands.get(key)
    return float(value) if value is not None else None


def put_down_to_runner(rivals: list[SuiteOutcome], bases: dict[str, SuiteOutcome], bands: dict[str, Any]) -> None:
    """Mark each breach of a rival's limit that the base shows is not this
    build's: the same figure of the same workload (for a suite's total CPU
    ratio, the CPU of exactly that suite's workloads, `suite_cpu`, with the
    whole run's total within the band too) was held against the base in this run, passed,
    and fell within the runner's band (`bands`, `runner_band` of
    `against_base`): this build, measured on this runner, is as the base
    was, to within what identical builds differ by on CI. A ratio to a
    rival moves with the runner as well as with this build, and a ratio to
    the base, taken on the same runner, with this build alone. Nothing else
    is excused: a figure the base did not hold (no base, a workload new or
    not measured against it, a limit of `null`) or has no band for, one
    outside the band (a change smaller than the base's limits, but a
    change), one the base breached, memory, and disk."""
    for outcome in rivals:
        name = MEASURED_BY.get(outcome.suite, "")
        base = bases.get(name)
        if base is None or base.errors:
            continue
        held = {(c.scope, c.metric): c for c in base.checks}
        for check in outcome.checks:
            if check.passed:
                continue
            against = held.get((check.scope, check.metric))
            if against is None or not against.passed:
                continue
            if check.scope == "footprint:cpu_ratio":
                # The base's whole run is of other work than this suite's,
                # and this suite's workloads are of other work than its
                # whole run (the bulk insert of documents is on a database
                # of its own, in neither side's total): both must be within
                # the band.
                own = base.suite_cpu.get(outcome.suite)
                whole = runner_band(bands, name, check.scope, check.metric)
                if own is None or whole is None:
                    continue
                if against.actual > whole:
                    check.detail = f"against the base, the whole run {format_check_actual(against)}, outside the runner's band (<= {whole:.2f}x)"
                    continue
                against = CheckResult(suite=against.suite, scope=against.scope, metric=against.metric, actual=own, limit=against.limit, comparator="<=", passed=own <= against.limit, samples=against.samples)
                if not against.passed:
                    check.detail = f"against the base, this suite's workloads {format_check_actual(against)}, past the base's own ceiling (<= {against.limit:.2f}x)"
                    continue
            band = runner_band(bands, name, check.scope, check.metric)
            if band is None:
                continue
            within = against.actual >= band if against.comparator == ">=" else against.actual <= band
            shown = format_ratio(band) if against.comparator == ">=" else f"{band:.2f}x"
            if not within:
                check.detail = f"against the base {format_check_actual(against)}, outside the runner's band ({against.comparator} {shown})"
                continue
            check.runner = f"against the base {format_check_actual(against)}, within the runner's band ({against.comparator} {shown})"
        breached: dict[str, list[CheckResult]] = {}
        for check in outcome.checks:
            if not check.passed:
                breached.setdefault(check.scope, []).append(check)
        for row in outcome.workload_rows:
            mine = breached.get(row["name"], [])
            row["runner"] = bool(mine) and all(c.runner for c in mine)
            if row["runner"]:
                row["runner_why"] = "; ".join(f"{METRIC_NAMES.get(c.metric, c.metric)} {c.runner}" for c in mine)
        for row in outcome.footprint_rows:
            mine = breached.get(row.get("scope", ""), [])
            row["runner"] = bool(mine) and all(c.runner for c in mine)
            if row["runner"]:
                row["runner_why"] = "; ".join(f"{METRIC_NAMES.get(c.metric, c.metric)} {c.runner}" for c in mine)


def format_check_actual(check: CheckResult) -> str:
    return format_ratio(check.actual) if check.comparator == ">=" else f"{check.actual:.2f}x"


def format_check_limit(check: CheckResult) -> str:
    return format_ratio(check.limit) if check.comparator == ">=" else f"{check.limit:.2f}x"


METRIC_NAMES = {"ops_ratio": "rate", "cpu_ratio": "CPU per operation", "p99_ratio": "p99 latency", "Total CPU ratio": "total CPU"}


def describe_breach(outcome: SuiteOutcome, check: CheckResult, why: str) -> str:
    what = "the suite" if check.scope.startswith("footprint:") else check.scope
    metric = METRIC_NAMES.get(check.metric, check.metric)
    return (
        f"`{outcome.ours_target}` vs `{outcome.ref_target}`, {what}: {metric} {format_check_actual(check)}, "
        f"limit {check.comparator} {format_check_limit(check)}; {why}"
    )


def describe_runner_breach(outcome: SuiteOutcome, check: CheckResult) -> str:
    return describe_breach(outcome, check, check.runner)


def format_rate(value: float) -> str:
    return f"{value:,.1f}" if value < 100 else f"{value:,.0f}"


def format_us(value: float | None) -> str:
    if value is None:
        return "-"
    if value < 100:
        return f"{value:.1f} us"
    if value < 10_000:
        return f"{value:.0f} us"
    return f"{value / 1000.0:.1f} ms"


def format_ratio(value: float) -> str:
    # A ratio far below one is shown to the digits that tell it from
    # its floor: 0.03x against a floor of 0.004x, not against 0.00x.
    return f"{value:.2f}x" if value >= 0.1 else f"{value:.3f}x"


def format_status(passed: bool, samples: int, runner: bool = False, why: str = "") -> str:
    status = "PASS" if passed else ("RUNNER" if runner else "FAIL")
    if samples > 1:
        status += f" (median of {samples})"
    if runner and why:
        status += f": {why}"
    return status


def format_summary(outcomes: list[SuiteOutcome], mode: str) -> str:
    lines: list[str] = []
    overall_ok = all(o.passed for o in outcomes)
    status_word = "PASS" if overall_ok else ("REPORT-ONLY (breaches noted)" if mode == "report" else "FAIL")
    runner = [(o, c) for o in outcomes for c in o.runner_breaches]
    if runner:
        status_word += f", with {len(runner)} limit{'s' if len(runner) != 1 else ''} breached by the runner"
    lines.append(f"## Benchmark regression guard: {status_word}")
    lines.append("")
    if runner:
        lines.append("### Breached by the runner, not by this build")
        lines.append("")
        lines.append(
            "Each of these limits, against a rival, breached; but the same figure of the same workload, measured against the base "
            "in this run on this runner, is within the runner's band: what identical builds differ by on CI. A ratio to a rival "
            "moves with the runner as well as with this build, and a ratio to the base with this build alone, so these do not fail "
            "the run. So, against the base itself, does a rate whose rounds, of both builds, were too far apart for this runner to measure it. "
            "They are marked RUNNER below. The nightly runs show whether one persists."
        )
        lines.append("")
        for outcome, check in runner:
            lines.append(f"- {describe_runner_breach(outcome, check)}")
        lines.append("")
    # A rival's breach whose figure passed against the base, but changed by
    # more than the runner's band: smaller than the base's limits, and a
    # change all the same. It fails, and says why it was not excused.
    outside = [(o, c) for o in outcomes for c in o.checks if not c.held and c.detail]
    if outside:
        lines.append("### Breached, and not by the runner alone")
        lines.append("")
        lines.append(
            "Each of these limits, against a rival, breached; the same figure passed against the base, but outside the runner's "
            "band, so this build has changed it by more than identical builds differ by on CI. These fail the run."
        )
        lines.append("")
        for outcome, check in outside:
            lines.append(f"- {describe_breach(outcome, check, check.detail)}")
        lines.append("")

    for outcome in outcomes:
        lines.append(f"### `{outcome.ours_target}` vs `{outcome.ref_target}`")
        lines.append("")
        if outcome.errors:
            for err in outcome.errors:
                lines.append(f"- **ERROR:** {err}")
            lines.append("")

        lines.append("| Workload | ours ops/s | ref ops/s | ops ratio (floor) | ours CPU/op | ref CPU/op | CPU ratio (ceiling) | p99 ratio (ceiling) | Status |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---|")
        for row in outcome.workload_rows:
            ops_cell = format_ratio(row["ops_ratio"])
            if row["min_ops_ratio"] is not None:
                ops_cell += f" (>= {format_ratio(row['min_ops_ratio'])})"
            cpu_cell = "-"
            if row["cpu_ratio"] is not None:
                cpu_cell = f"{row['cpu_ratio']:.2f}x"
                if row["max_cpu_ratio"] is not None:
                    cpu_cell += f" (<= {row['max_cpu_ratio']:.2f}x)"
            p99_cell = "-"
            if row.get("p99_ratio") is not None:
                p99_cell = f"{row['p99_ratio']:.2f}x"
                if row.get("max_p99_ratio") is not None:
                    p99_cell += f" (<= {row['max_p99_ratio']:.2f}x)"
            status = format_status(row["passed"], row["samples"], row.get("runner", False), row.get("runner_why", ""))
            lines.append(
                f"| {row['name']} | {format_rate(row['ours_ops'])} | {format_rate(row['ref_ops'])} | {ops_cell} | {format_us(row['ours_cpu_us'])} | {format_us(row['ref_cpu_us'])} | {cpu_cell} | {p99_cell} | {status} |"
            )

        lines.append("")
        if not outcome.footprint_rows:
            continue
        lines.append("| Footprint | Actual | Limit | Status |")
        lines.append("|---|---:|---:|---|")
        for row in outcome.footprint_rows:
            unit = row["unit"]
            if row["actual"] != row["actual"]:
                actual_str = "-"
            else:
                actual_str = f"{row['actual']:.2f}{unit}" if unit == "x" else f"{row['actual']:.1f} {unit}"
            if row.get("detail"):
                actual_str += f" ({row['detail']})"
            limit_str = "-"
            if row["limit"] is not None:
                limit_str = f"<= {row['limit']:.2f}{unit}" if unit == "x" else f"<= {row['limit']:.1f} {unit}"
            status = format_status(row["passed"], row["samples"], row.get("runner", False), row.get("runner_why", ""))
            lines.append(f"| {row['metric']} | {actual_str} | {limit_str} | {status} |")
        lines.append("")

    return "\n".join(lines)


def round_floor(value: float) -> float:
    """A suggested floor, to two digits that mean something: two decimal
    places for a ratio near one, and two significant digits for one far
    below it, which two decimal places would round to no floor at all."""
    if value >= 0.1 or value <= 0:
        return round(value, 2)
    return float(f"{value:.2g}")


def suggest_thresholds(outcomes: list[SuiteOutcome], config: dict[str, Any]) -> dict[str, Any]:
    """Compute conservative threshold suggestions from an observed calibration run."""
    suggested: dict[str, Any] = {}
    for outcome in outcomes:
        suite_cfg = config[outcome.suite]
        fp_cfg = suite_cfg.get("footprint", {})
        fp_rows = {row["metric"]: row["actual"] for row in outcome.footprint_rows}
        fp: dict[str, Any] = {}
        if "max_idle_memory_mb" in fp_cfg and "Idle memory" in fp_rows:
            fp["max_idle_memory_mb"] = round(max(12.0, fp_rows["Idle memory"] * 1.5), 1)
        if "max_peak_memory_mb" in fp_cfg and "Peak memory" in fp_rows:
            fp["max_peak_memory_mb"] = round(fp_rows["Peak memory"] * 1.35, 1)
        if "max_disk_data_mb" in fp_cfg and "Disk data" in fp_rows:
            fp["max_disk_data_mb"] = round(fp_rows["Disk data"] * 1.25, 1)
        if "Total CPU ratio (ours / ref)" in fp_rows:
            fp["max_cpu_ratio"] = round(fp_rows["Total CPU ratio (ours / ref)"] * 1.25, 2)

        wls: dict[str, Any] = {}
        for row in outcome.workload_rows:
            entry: dict[str, Any] = {"min_ops_ratio": round_floor(row["ops_ratio"] * 0.70)}
            existing = suite_cfg["workloads"].get(row["name"], {})
            if existing.get("max_cpu_ratio") is not None and row["cpu_ratio"] is not None:
                entry["max_cpu_ratio"] = round(row["cpu_ratio"] * 1.25, 2)
            # Tails move more from run to run than rates do.
            if existing.get("max_p99_ratio") is not None and row.get("p99_ratio") is not None:
                entry["max_p99_ratio"] = round(row["p99_ratio"] * 1.5, 2)
            wls[row["name"]] = entry

        suggested[outcome.suite] = {
            "ours_target": outcome.ours_target,
            "ref_target": outcome.ref_target,
            "footprint": fp,
            "workloads": wls,
        }
    return suggested


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run benchmark regression guard.")
    parser.add_argument("--bench", type=Path, default=Path("target/release/bench"))
    parser.add_argument("--binary", type=Path, default=Path("target/release/database"))
    parser.add_argument("--thresholds", type=Path, default=Path("bench/thresholds.json"))
    parser.add_argument("--cluster-binary", type=Path, default=None, help="The server built with --features cluster, for the cluster suite")
    parser.add_argument("--suites", default="sqlite,postgres", help="Comma-separated suites to run (sqlite,postgres,cluster,rqlite)")
    parser.add_argument("--out-dir", type=Path, default=None)
    parser.add_argument("--summary", type=Path, default=None, help="Path to write Markdown summary (e.g. $GITHUB_STEP_SUMMARY)")
    parser.add_argument("--retries", type=int, default=2, help="Confirmation passes on breach (default 2 => median of 3)")
    parser.add_argument("--mode", choices=["check", "report"], default="check")
    parser.add_argument("--base-binary", type=Path, default=None, help="The server built from the commit to measure this build against; with it, the suites' own targets are")
    parser.add_argument("--base-bench", type=Path, default=None, help="The benchmark built from that commit, which runs its server and has its embedded engine")
    parser.add_argument("--base-cluster-binary", type=Path, default=None, help="The server built from that commit with --features cluster: with it, the cluster's router is measured against its base too")
    parser.add_argument("--base-thresholds", type=Path, default=None, help="That commit's thresholds, which name the workloads it has")
    parser.add_argument("--base-label", default="the base", help="What that commit is, in a few words, for the summary")
    parser.add_argument("--base-rounds", type=int, default=3, help="Rounds of the two in turn, judged by their median (default 3)")
    args = parser.parse_args(argv)

    if args.retries < 0:
        print(f"error: --retries must be >= 0, got {args.retries}", file=sys.stderr)
        return 2
    if args.base_rounds < 1:
        print(f"error: --base-rounds must be >= 1, got {args.base_rounds}", file=sys.stderr)
        return 2
    if (args.base_binary is None) != (args.base_bench is None):
        print("error: --base-binary and --base-bench go together: the base's server and the benchmark built with it", file=sys.stderr)
        return 2

    config = json.loads(args.thresholds.read_text(encoding="utf-8"))
    suites = [s.strip() for s in args.suites.split(",") if s.strip()]
    for s in suites:
        if s not in config:
            print(f"error: suite '{s}' not found in {args.thresholds}", file=sys.stderr)
            return 2

    if args.out_dir is not None:
        args.out_dir.mkdir(parents=True, exist_ok=True)
        out_dir = args.out_dir
        cleanup_dir = None
    else:
        cleanup_dir = tempfile.TemporaryDirectory(prefix="database-bench-guard-")
        out_dir = Path(cleanup_dir.name)

    try:
        needs_cluster = [s for s in suites if s in ("cluster", "rqlite")]
        if needs_cluster and args.cluster_binary is None:
            print(f"error: the {needs_cluster[0]} suite needs --cluster-binary, a server built with --features cluster", file=sys.stderr)
            return 2
        runner = make_subprocess_runner(args.bench, args.binary, args.cluster_binary)
        outcomes: list[SuiteOutcome] = []
        for suite in suites:
            outcomes.append(run_suite(suite, config[suite], out_dir, runner, retries=args.retries))
        rivals = list(outcomes)

        bases: dict[str, SuiteOutcome] = {}
        if args.base_binary is not None:
            base_config: dict[str, Any] | None = None
            if args.base_thresholds is not None:
                base_config = json.loads(args.base_thresholds.read_text(encoding="utf-8"))
            limits = config.get("against_base", {})
            for name in AGAINST_BASE:
                measured = against_base_config(name, config, suites)
                if measured is None:
                    continue
                if name == "cluster" and args.base_cluster_binary is None:
                    print("[cluster against base] not measured: no --base-cluster-binary, a server built from the base with --features cluster", flush=True)
                    continue
                known: set[str] | None = None
                if base_config is not None:
                    known = {w for suite, of in MEASURED_BY.items() if of == name for w in base_config.get(suite, {}).get("workloads", {})}
                cluster = name == "cluster"
                bases[name] = run_against_base(
                    name,
                    measured,
                    limits,
                    out_dir,
                    make_subprocess_runner(args.bench, args.binary, args.cluster_binary if cluster else None),
                    make_subprocess_runner(args.base_bench, args.base_binary, args.base_cluster_binary if cluster else None),
                    args.base_label,
                    known,
                    rounds=args.base_rounds,
                    retries=args.retries,
                    suite_workloads={suite: list(config[suite]["workloads"]) for suite in suites if MEASURED_BY.get(suite) == name},
                )
                outcomes.append(bases[name])
        put_down_to_runner(rivals, bases, config.get("against_base", {}).get("runner_band", {}))

        summary = format_summary(outcomes, args.mode)
        print("\n" + summary)
        # In the job's log, and among the run's annotations.
        for outcome in outcomes:
            for check in outcome.runner_breaches:
                print(f"::warning title=Benchmark guard: breached by the runner, not this build::{describe_runner_breach(outcome, check)}", flush=True)

        if args.mode == "report":
            suggested = suggest_thresholds(rivals, config)
            print("### Suggested calibrated thresholds\n")
            print("```json")
            print(json.dumps(suggested, indent=2))
            print("```")

        if args.summary is not None:
            with args.summary.open("a", encoding="utf-8") as fh:
                fh.write(summary + "\n")

        if args.out_dir is not None:
            (out_dir / "summary.md").write_text(summary + "\n", encoding="utf-8")

        all_passed = all(o.passed for o in outcomes)
        if not all_passed and args.mode == "check":
            return 1
        return 0
    finally:
        if cleanup_dir is not None:
            cleanup_dir.cleanup()


if __name__ == "__main__":
    raise SystemExit(main())
