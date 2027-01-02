#!/usr/bin/env python3
"""Build a standalone HTML explorer from check_coverage.py CSV files.

    python3 scripts/check_coverage.py --files files.csv oxideplay > packages.csv
    python3 scripts/coverage_report.py packages.csv files.csv -o coverage.html

Supply --baseline and optionally --baseline-files for percentage-point
changes. Use --revision SHA to link to the exact workspace and sibling
sources from that commit's crates.lock. Omit it for uncommitted changes.
"""

import argparse
import csv
import json
from pathlib import Path
import re
import subprocess


ROOT = Path(__file__).resolve().parents[1]


def read_counts(path, files=False):
    """Use the raw line counts. Display percentages in CSV are rounded."""
    result = {}
    with path.open(encoding="utf-8-sig", newline="") as source:
        reader = csv.DictReader(source)
        for row in reader:
            try:
                package = row["package"]
                if not re.fullmatch(r"[a-zA-Z0-9_-]+", package):
                    raise ValueError("invalid package")
                name = package
                if files:
                    # Accept both native file CSV and workspace-relative reports.
                    relative = row["file"].removeprefix(f"crates/{package}/")
                    if (not relative.startswith("src/") or "\\" in relative
                            or {"", ".", ".."}.intersection(relative.split("/"))):
                        raise ValueError("expected a source path under src/")
                    name = f"{package}/{relative}"
                if name in result:
                    raise ValueError(f"duplicate {name}")
                hits, lines = int(row["covered"]), int(row["lines"])
                if lines <= 0 or not 0 <= hits <= lines:
                    raise ValueError("invalid line counts")
                entry = dict(name=name, hits=hits, lines=lines)
                if files:
                    entry.update(package=package)
                else:
                    tests = int(row["passed"])
                    if tests < 0:
                        raise ValueError("negative test count")
                    entry.update(tests=tests, opt=row.get("profile") == "opt2",
                                 warn=int(row.get("llvm_mismatches", 0)) > 0)
                result[name] = entry
            except (KeyError, TypeError, ValueError, AttributeError) as err:
                raise ValueError(f"{path}:{reader.line_num}: {err}") from err
    if not result:
        raise ValueError(f"no coverage data in {path}")
    return result


def compare(current, previous):
    for name, row in current.items():
        old = previous.get(name)
        row["previous"] = 100 * old["hits"] / old["lines"] if old else None


def source_links(revision, packages):
    if not revision:
        return {}
    if not re.fullmatch(r"[a-fA-F0-9]{7,40}", revision):
        raise ValueError("--revision requires a workspace commit SHA")
    lock = subprocess.check_output(
        ["git", "show", f"{revision}:crates.lock"], cwd=ROOT, text=True,
    )
    pins = dict(line.split() for line in lock.splitlines() if line and not line.startswith("#"))
    links = {}
    for name in packages:
        if name in pins and re.fullmatch(r"[a-f0-9]{40}", pins[name]):
            spec = f"{name}/blob/{pins[name]}"
        elif name in {"oxideav-cli", "oxideav-tests", "oxideplay"}:
            spec = f"oxideav-workspace/blob/{revision}/crates/{name}"
        else:
            raise ValueError(f"no pin for {name} at {revision}")
        links[name] = f"https://github.com/OxideAV/{spec}/"
    return links


def explorer(summary, details, baseline=None, baseline_files=None, revision=None):
    packages = read_counts(summary)
    files = read_counts(details, files=True)
    totals = {name: [0, 0] for name in packages}
    for row in files.values():
        name = row["package"]
        if name not in totals:
            raise ValueError(f"unknown package in file report: {name}")
        totals[name][0] += row["hits"]
        totals[name][1] += row["lines"]
    for name, row in packages.items():
        if totals[name] != [row["hits"], row["lines"]]:
            raise ValueError(f"file totals disagree with package counts for {name}")
    if baseline:
        compare(packages, read_counts(baseline))
    if baseline_files:
        compare(files, read_counts(baseline_files, files=True))
    data = dict(packages=list(packages.values()), files=list(files.values()),
                revision=revision, links=source_links(revision, packages))
    template = Path(__file__).with_suffix(".html").read_text(encoding="utf-8")
    payload = json.dumps(data, separators=(",", ":")).replace("<", r"\u003c")
    return template.replace("<!--DATA-->", payload)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("packages", type=Path)
    parser.add_argument("files", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--baseline-files", type=Path)
    parser.add_argument("--revision")
    parser.add_argument("-o", "--output", type=Path, required=True)
    args = parser.parse_args()
    inputs = [args.packages, args.files, args.baseline, args.baseline_files]
    try:
        if args.output.exists() and any(p and args.output.samefile(p) for p in inputs):
            parser.error("choose an output path separate from the CSV inputs")
        html = explorer(*inputs, revision=args.revision)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(html, encoding="utf-8")
    except (OSError, ValueError, csv.Error, subprocess.CalledProcessError) as err:
        parser.error(str(err))


if __name__ == "__main__":
    main()
