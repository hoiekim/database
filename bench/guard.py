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
build's own targets (embedded, and the server) are also measured against
themselves as that commit built them, in turn, and judged against the
`against_base` floors and ceilings: a rival that is slow by a wide margin
hides a change of ours that a ratio to it does not show.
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

    @property
    def passed(self) -> bool:
        return not self.errors and all(c.passed for c in self.checks)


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
) -> tuple[list[dict[str, Any]], list[CheckResult], list[str]]:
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
                rows.append({"metric": label, "actual": statistics.median(vals), "unit": "MB", "limit": None, "passed": True, "samples": sample_count})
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
        rows.append({"metric": label, "actual": actual, "unit": "MB", "limit": float(limit), "passed": ok, "samples": sample_count})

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


# The suites whose own target is measured against itself built from the
# base, and what that target is run as, by itself.
AGAINST_BASE = {"sqlite": "embedded", "postgres": "ours"}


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
) -> SuiteOutcome:
    """This build's own target of `suite` against the same target built
    from the base, each run by its own build's benchmark: the two run in
    turn, `rounds` times, which goes first alternating from round to
    round so that a machine that slows or speeds over the run favours
    neither, and each workload is judged by the median of its rounds'
    ratios, this build's over the base's. A workload that breaches runs
    `retries` rounds more, and is judged by the median of them all.
    Workloads the base does not know (`known`, the workloads of its own
    thresholds) are new, and have nothing to be measured against."""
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

    def run_round(n: int, workloads: list[str]) -> None:
        sides = [("base", base), ("head", head)] if n % 2 else [("head", head), ("base", base)]
        got: dict[str, dict[str, dict[str, Any]]] = {}
        for side, runner in sides:
            payload = runner(AGAINST_BASE[suite], workloads, out_dir / f"{suite}-against-base-{side}-round{n}.json")
            reports = index_reports(payload)
            if target not in reports:
                raise RuntimeError(f"{suite}: expected target '{target}' not found in the {side} build's JSON")
            got[side] = index_workloads(reports[target])
        for name in workloads:
            samples[name].append((got["head"].get(name), got["base"].get(name)))

    errors: list[str] = []
    rows: list[dict[str, Any]] = []
    checks: list[CheckResult] = []
    if names:
        for n in range(1, rounds + 1):
            run_round(n, names)
        rows, checks, errors = evaluate_workloads(f"{suite} against base", samples, rules)
        failed = sorted({c.scope for c in checks if not c.passed})
        if retries > 0 and failed and not errors:
            print(
                f"[{suite} against base] {len(failed)} workload(s) breached; running {retries} more round(s) for the median of {rounds + retries}: {', '.join(failed)}",
                flush=True,
            )
            for n in range(rounds + 1, rounds + retries + 1):
                run_round(n, failed)
            rows, checks, errors = evaluate_workloads(f"{suite} against base", samples, rules)
    for name in new:
        print(f"[{suite} against base] '{name}' is new: {base_label} has no such workload", flush=True)
    return SuiteOutcome(
        suite=f"{suite} against base",
        ours_target=target,
        ref_target=f"{target}, built from {base_label}",
        ours_report={},
        ref_report={},
        workload_rows=rows,
        checks=checks,
        errors=errors,
    )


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


def format_status(passed: bool, samples: int) -> str:
    status = "PASS" if passed else "FAIL"
    if samples > 1:
        status += f" (median of {samples})"
    return status


def format_summary(outcomes: list[SuiteOutcome], mode: str) -> str:
    lines: list[str] = []
    overall_ok = all(o.passed for o in outcomes)
    status_word = "PASS" if overall_ok else ("REPORT-ONLY (breaches noted)" if mode == "report" else "FAIL")
    lines.append(f"## Benchmark regression guard: {status_word}")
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
            status = format_status(row["passed"], row["samples"])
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
            actual_str = f"{row['actual']:.2f}{unit}" if unit == "x" else f"{row['actual']:.1f} {unit}"
            if row.get("detail"):
                actual_str += f" ({row['detail']})"
            limit_str = "-"
            if row["limit"] is not None:
                limit_str = f"<= {row['limit']:.2f}{unit}" if unit == "x" else f"<= {row['limit']:.1f} {unit}"
            status = format_status(row["passed"], row["samples"])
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

        if args.base_binary is not None:
            base_runner = make_subprocess_runner(args.base_bench, args.base_binary)
            known: dict[str, set[str] | None] = {suite: None for suite in suites}
            if args.base_thresholds is not None:
                base_config = json.loads(args.base_thresholds.read_text(encoding="utf-8"))
                known = {suite: set(base_config.get(suite, {}).get("workloads", {})) for suite in suites}
            limits = config.get("against_base", {})
            for suite in suites:
                if suite in AGAINST_BASE:
                    outcomes.append(
                        run_against_base(
                            suite,
                            config[suite],
                            limits,
                            out_dir,
                            make_subprocess_runner(args.bench, args.binary),
                            base_runner,
                            args.base_label,
                            known[suite],
                            rounds=args.base_rounds,
                            retries=args.retries,
                        )
                    )

        summary = format_summary(outcomes, args.mode)
        print("\n" + summary)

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
