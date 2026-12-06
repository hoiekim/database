#!/usr/bin/env python3
"""Benchmark regression guard comparing database against SQLite and Postgres.

Runs `database-bench` with `--json`, evaluates ops/s ratios (`ours / ref`),
CPU us/op ratios (`ours / ref`), and memory/disk footprint ceilings against
`bench/thresholds.json`, retries only breached workloads once to filter out
single-run VM jitter, and writes a Markdown report for `$GITHUB_STEP_SUMMARY`.
"""

from __future__ import annotations

import argparse
import json
import os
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
    retried: bool = False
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
    ours_workloads: dict[str, dict[str, Any]],
    ref_workloads: dict[str, dict[str, Any]],
    rules: dict[str, dict[str, Any]],
    retried_set: set[str] | None = None,
) -> tuple[list[dict[str, Any]], list[CheckResult], list[str]]:
    retried_set = retried_set or set()
    rows: list[dict[str, Any]] = []
    checks: list[CheckResult] = []
    errors: list[str] = []

    for name, spec in rules.items():
        ours = ours_workloads.get(name)
        ref = ref_workloads.get(name)
        if ours is None:
            errors.append(f"{suite}: missing workload '{name}' in ours report")
            continue
        if ref is None:
            errors.append(f"{suite}: missing workload '{name}' in ref report")
            continue

        ours_ops = ours.get("ops_per_sec")
        ref_ops = ref.get("ops_per_sec")
        if not isinstance(ours_ops, (int, float)) or not isinstance(ref_ops, (int, float)) or ours_ops <= 0 or ref_ops <= 0:
            errors.append(f"{suite}: invalid ops_per_sec for '{name}' (ours={ours_ops}, ref={ref_ops})")
            continue
        ops_ratio = float(ours_ops) / float(ref_ops)

        ours_cpu = ours.get("cpu_us_per_op")
        ref_cpu = ref.get("cpu_us_per_op")
        cpu_ratio: float | None = None
        if isinstance(ours_cpu, (int, float)) and isinstance(ref_cpu, (int, float)) and ref_cpu > 0:
            cpu_ratio = float(ours_cpu) / float(ref_cpu)

        retried = name in retried_set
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
                    retried=retried,
                )
            )

        max_cpu_ratio = spec.get("max_cpu_ratio")
        if max_cpu_ratio is not None:
            if cpu_ratio is None or not isinstance(ours_cpu, (int, float)) or ours_cpu <= 0:
                errors.append(f"{suite}: missing or non-positive cpu_us_per_op for '{name}' (ours={ours_cpu}, ref={ref_cpu})")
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
                        retried=retried,
                    )
                )

        rows.append(
            {
                "name": name,
                "ours_ops": float(ours_ops),
                "ref_ops": float(ref_ops),
                "ops_ratio": ops_ratio,
                "min_ops_ratio": float(min_ops_ratio) if min_ops_ratio is not None else None,
                "ours_cpu_us": float(ours_cpu) if isinstance(ours_cpu, (int, float)) else None,
                "ref_cpu_us": float(ref_cpu) if isinstance(ref_cpu, (int, float)) else None,
                "cpu_ratio": cpu_ratio,
                "max_cpu_ratio": float(max_cpu_ratio) if max_cpu_ratio is not None else None,
                "passed": workload_passed,
                "retried": retried,
            }
        )

    return rows, checks, errors


def evaluate_footprint(
    suite: str,
    ours_report: dict[str, Any],
    ref_report: dict[str, Any],
    spec: dict[str, Any],
    retried: bool = False,
) -> tuple[list[dict[str, Any]], list[CheckResult], list[str]]:
    rows: list[dict[str, Any]] = []
    checks: list[CheckResult] = []
    errors: list[str] = []

    def check_mb(field_key: str, limit_key: str, label: str) -> None:
        limit = spec.get(limit_key)
        raw = ours_report.get(field_key)
        actual = float(raw) / MIB if isinstance(raw, (int, float)) else None
        if limit is None:
            if actual is not None:
                rows.append({"metric": label, "actual": actual, "unit": "MB", "limit": None, "passed": True, "retried": retried})
            return
        if actual is None:
            errors.append(f"{suite}: missing {field_key} in ours report")
            return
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
                retried=retried,
            )
        )
        rows.append({"metric": label, "actual": actual, "unit": "MB", "limit": float(limit), "passed": ok, "retried": retried})

    check_mb("idle_memory_bytes", "max_idle_memory_mb", "Idle memory")
    check_mb("peak_memory_bytes", "max_peak_memory_mb", "Peak memory")
    check_mb("disk_data_bytes", "max_disk_data_mb", "Disk data")

    max_cpu_ratio = spec.get("max_cpu_ratio")
    ours_cpu = ours_report.get("cpu_seconds")
    ref_cpu = ref_report.get("cpu_seconds")
    cpu_ratio: float | None = None
    if isinstance(ours_cpu, (int, float)) and isinstance(ref_cpu, (int, float)) and ref_cpu > 0:
        cpu_ratio = float(ours_cpu) / float(ref_cpu)

    if max_cpu_ratio is not None:
        if cpu_ratio is None or not isinstance(ours_cpu, (int, float)) or ours_cpu <= 0:
            errors.append(f"{suite}: missing or non-positive total cpu_seconds (ours={ours_cpu}, ref={ref_cpu})")
        else:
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
                    retried=retried,
                )
            )
            rows.append(
                {
                    "metric": "Total CPU ratio (ours / ref)",
                    "actual": cpu_ratio,
                    "unit": "x",
                    "limit": float(max_cpu_ratio),
                    "passed": ok,
                    "retried": retried,
                    "detail": f"{ours_cpu:.2f}s / {ref_cpu:.2f}s",
                }
            )
    elif cpu_ratio is not None:
        rows.append(
            {
                "metric": "Total CPU ratio (ours / ref)",
                "actual": cpu_ratio,
                "unit": "x",
                "limit": None,
                "passed": True,
                "retried": retried,
                "detail": f"{ours_cpu:.2f}s / {ref_cpu:.2f}s",
            }
        )

    return rows, checks, errors


RunnerFn = Callable[[str, list[str], Path], dict[str, Any]]


def make_subprocess_runner(bench_bin: Path, server_bin: Path) -> RunnerFn:
    def run_bench(only: str, workloads: list[str], json_path: Path) -> dict[str, Any]:
        cmd = [
            str(bench_bin),
            "--binary",
            str(server_bin),
            "--only",
            only,
            "--json",
            str(json_path),
        ]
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

    raise ValueError(f"unknown suite: {suite}")


def run_suite(
    suite: str,
    config: dict[str, Any],
    out_dir: Path,
    runner: RunnerFn,
    retries: int = 1,
) -> SuiteOutcome:
    ours_target = config["ours_target"]
    ref_target = config["ref_target"]
    workload_rules: dict[str, dict[str, Any]] = config["workloads"]
    footprint_rules: dict[str, Any] = config.get("footprint", {})
    all_workloads = list(workload_rules.keys())

    ours_report, ref_report = run_pair(suite, ours_target, ref_target, all_workloads, out_dir, "run0", runner)
    ours_wl = index_workloads(ours_report)
    ref_wl = index_workloads(ref_report)

    retried_workloads: set[str] = set()
    footprint_retried = False

    wl_rows, wl_checks, wl_errors = evaluate_workloads(suite, ours_wl, ref_wl, workload_rules, retried_workloads)
    fp_rows, fp_checks, fp_errors = evaluate_footprint(suite, ours_report, ref_report, footprint_rules, footprint_retried)

    for attempt in range(1, retries + 1):
        if wl_errors or fp_errors:
            break
        failed_fp = [c for c in fp_checks if not c.passed]
        failed_wl = sorted({c.scope for c in wl_checks if not c.passed})
        if not failed_fp and not failed_wl:
            break

        if failed_fp:
            # Footprint checks (total CPU, peak memory, disk) require the full suite.
            print(f"[{suite}] footprint check breached; retrying full suite (attempt {attempt}/{retries})", flush=True)
            ours_report, ref_report = run_pair(suite, ours_target, ref_target, all_workloads, out_dir, f"retry{attempt}-full", runner)
            ours_wl = index_workloads(ours_report)
            ref_wl = index_workloads(ref_report)
            footprint_retried = True
            retried_workloads.update(all_workloads)
        else:
            print(
                f"[{suite}] {len(failed_wl)} workload(s) breached; retrying only breached workload(s) (attempt {attempt}/{retries}): {', '.join(failed_wl)}",
                flush=True,
            )
            retry_ours, retry_ref = run_pair(suite, ours_target, ref_target, failed_wl, out_dir, f"retry{attempt}", runner)
            retry_ours_wl = index_workloads(retry_ours)
            retry_ref_wl = index_workloads(retry_ref)
            for name in failed_wl:
                ours_wl.pop(name, None)
                ref_wl.pop(name, None)
                if name in retry_ours_wl:
                    ours_wl[name] = retry_ours_wl[name]
                if name in retry_ref_wl:
                    ref_wl[name] = retry_ref_wl[name]
                retried_workloads.add(name)

        wl_rows, wl_checks, wl_errors = evaluate_workloads(suite, ours_wl, ref_wl, workload_rules, retried_workloads)
        fp_rows, fp_checks, fp_errors = evaluate_footprint(suite, ours_report, ref_report, footprint_rules, footprint_retried)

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

        lines.append("| Workload | ours ops/s | ref ops/s | ops ratio (floor) | ours CPU/op | ref CPU/op | CPU ratio (ceiling) | Status |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|---|")
        for row in outcome.workload_rows:
            ops_cell = f"{row['ops_ratio']:.2f}x"
            if row["min_ops_ratio"] is not None:
                ops_cell += f" (>= {row['min_ops_ratio']:.2f}x)"
            cpu_cell = "-"
            if row["cpu_ratio"] is not None:
                cpu_cell = f"{row['cpu_ratio']:.2f}x"
                if row["max_cpu_ratio"] is not None:
                    cpu_cell += f" (<= {row['max_cpu_ratio']:.2f}x)"
            status = "PASS" if row["passed"] else "FAIL"
            if row["retried"]:
                status += " (retry)"
            lines.append(
                f"| {row['name']} | {format_rate(row['ours_ops'])} | {format_rate(row['ref_ops'])} | {ops_cell} | {format_us(row['ours_cpu_us'])} | {format_us(row['ref_cpu_us'])} | {cpu_cell} | {status} |"
            )

        lines.append("")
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
            status = "PASS" if row["passed"] else "FAIL"
            if row["retried"]:
                status += " (retry)"
            lines.append(f"| {row['metric']} | {actual_str} | {limit_str} | {status} |")
        lines.append("")

    return "\n".join(lines)


def suggest_thresholds(outcomes: list[SuiteOutcome], config: dict[str, Any]) -> dict[str, Any]:
    """Compute conservative threshold suggestions from an observed calibration run."""
    suggested: dict[str, Any] = {}
    for outcome in outcomes:
        suite_cfg = config[outcome.suite]
        fp: dict[str, Any] = {}
        ours = outcome.ours_report
        ref = outcome.ref_report
        if "max_idle_memory_mb" in suite_cfg.get("footprint", {}) and isinstance(ours.get("idle_memory_bytes"), (int, float)):
            fp["max_idle_memory_mb"] = round(max(12.0, (ours["idle_memory_bytes"] / MIB) * 1.5), 1)
        if "max_peak_memory_mb" in suite_cfg.get("footprint", {}) and isinstance(ours.get("peak_memory_bytes"), (int, float)):
            fp["max_peak_memory_mb"] = round((ours["peak_memory_bytes"] / MIB) * 1.35, 1)
        if "max_disk_data_mb" in suite_cfg.get("footprint", {}) and isinstance(ours.get("disk_data_bytes"), (int, float)):
            fp["max_disk_data_mb"] = round((ours["disk_data_bytes"] / MIB) * 1.25, 1)
        if isinstance(ours.get("cpu_seconds"), (int, float)) and isinstance(ref.get("cpu_seconds"), (int, float)) and ref["cpu_seconds"] > 0:
            fp["max_cpu_ratio"] = round((ours["cpu_seconds"] / ref["cpu_seconds"]) * 1.25, 2)

        wls: dict[str, Any] = {}
        for row in outcome.workload_rows:
            entry: dict[str, Any] = {"min_ops_ratio": round(row["ops_ratio"] * 0.70, 2)}
            existing = suite_cfg["workloads"].get(row["name"], {})
            if existing.get("max_cpu_ratio") is not None and row["cpu_ratio"] is not None:
                entry["max_cpu_ratio"] = round(row["cpu_ratio"] * 1.25, 2)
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
    parser.add_argument("--suites", default="sqlite,postgres", help="Comma-separated suites to run (sqlite,postgres)")
    parser.add_argument("--out-dir", type=Path, default=None)
    parser.add_argument("--summary", type=Path, default=None, help="Path to write Markdown summary (e.g. $GITHUB_STEP_SUMMARY)")
    parser.add_argument("--retries", type=int, default=1)
    parser.add_argument("--mode", choices=["check", "report"], default="check")
    args = parser.parse_args(argv)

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
        runner = make_subprocess_runner(args.bench, args.binary)
        outcomes: list[SuiteOutcome] = []
        for suite in suites:
            outcomes.append(run_suite(suite, config[suite], out_dir, runner, retries=args.retries))

        summary = format_summary(outcomes, args.mode)
        print("\n" + summary)

        if args.mode == "report":
            suggested = suggest_thresholds(outcomes, config)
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
