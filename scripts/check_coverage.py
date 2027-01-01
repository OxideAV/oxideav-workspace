#!/usr/bin/env python3
"""Measure Rust source coverage for selected workspace packages.

    python3 scripts/check_coverage.py oxideav-g711 oxideplay > coverage.csv
    python3 scripts/check_coverage.py --files files.csv --html target/html oxideplay
    python3 scripts/check_coverage.py --lcov target/lcov --fail-under 85 oxideav-g711

Open target/html/oxideplay/index.html to inspect uncovered lines. The
optional file CSV lists the largest gaps first within each package.
LCOV source paths are relative to the workspace root. A package below
--fail-under still produces a report, and the overall exit status is 1.
The threshold applies to each package before display rounding.

Install the active toolchain's LLVM tools with `rustup component add
llvm-tools-preview`. Instrumented builds use target/coverage by default.
Each package runs separately with its default features. Counts cover the
package's src/ tree, including inline tests. Integration tests contribute
hits but their own source lines are excluded. Ignored tests and doctests
are outside the run. A failed package returns a nonzero exit status and
does not contribute a row to the CSV.
"""

import argparse
from contextlib import nullcontext
import csv
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def llvm_tools():
    def rustc(*options):
        return subprocess.check_output(["rustc", *options], cwd=ROOT, text=True).strip()

    host = re.search(r"^host: (.+)$", rustc("-vV"), re.M)
    if not host:
        raise ValueError("Cannot determine the rustc host triple")
    directory = Path(rustc("--print", "sysroot")) / "lib/rustlib" / host[1] / "bin"
    suffix = ".exe" if os.name == "nt" else ""
    paths = [directory / (name + suffix) for name in ("llvm-profdata", "llvm-cov")]
    if not all(tool.is_file() for tool in paths):
        raise ValueError("Install LLVM tools with rustup component add llvm-tools-preview")
    return paths


def test_objects(log, package):
    """Collect test harnesses and application binaries built for integration tests."""
    objects = {}
    passed = 0
    for line in log:
        if line.startswith("test result: ok."):
            match = re.match(r"test result: ok\. (\d+) passed", line)
            if match:
                passed += int(match[1])
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(msg, dict) or msg.get("reason") != "compiler-artifact":
            continue
        if Path(msg["manifest_path"]).parent != package:
            continue
        exe = msg.get("executable")
        if exe and (msg["profile"]["test"] or "bin" in msg["target"]["kind"]):
            objects[exe] = None
    if not passed or not objects:
        raise ValueError("No passing tests or no executable test artifacts")
    return list(objects), passed


def instrumented_environment(target, profiles):
    env = os.environ.copy()
    flags = ["-Cinstrument-coverage", "-Cdebuginfo=line-tables-only"]
    if "CARGO_ENCODED_RUSTFLAGS" in env:
        previous = env["CARGO_ENCODED_RUSTFLAGS"]
        env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(filter(None, [previous, *flags]))
    else:
        env["RUSTFLAGS"] = " ".join([env.get("RUSTFLAGS", ""), *flags]).strip()
    # Give each executable a distinct profile and merge parallel invocations.
    env["LLVM_PROFILE_FILE"] = str(profiles / "%m.profraw")
    env["CARGO_TARGET_DIR"] = str(target)
    return env


def source_path(package, filename):
    path = Path(filename)
    if not path.is_absolute():
        path = ROOT / path
    return path.resolve().relative_to(package / "src")


def file_counts(package, files):
    """Keep paths portable and put the largest gaps first."""
    rows = []
    for entry in files:
        relative = source_path(package, entry["filename"])
        lines = entry["summary"]["lines"]
        if lines["count"]:
            rows.append(("src/" + relative.as_posix(), lines["count"], lines["covered"]))
    return sorted(rows, key=lambda row: (row[2] - row[1], row[0]))


def export_lcov(package, directory, cov, inputs):
    """Publish only complete traces, with workspace-relative source paths."""
    directory.mkdir(parents=True, exist_ok=True)
    # LLVM emits absolute SF records. Rewrite those without holding
    # large function and line tables in memory.
    with tempfile.TemporaryDirectory(dir=directory) as scratch:
        trace = Path(scratch) / "trace"
        with trace.open("wb") as output:
            subprocess.run(
                [cov, "export", "-format=lcov", *inputs], cwd=ROOT, stdout=output, check=True,
            )
        ready = Path(scratch) / "ready"
        with trace.open("rb") as source, ready.open("wb") as output:
            for line in source:
                if line.startswith(b"SF:"):
                    name = os.fsdecode(line[3:].rstrip(b"\r\n"))
                    path = source_path(package, name)
                    line = os.fsencode(f"SF:crates/{package.name}/src/{path.as_posix()}\n")
                output.write(line)
        ready.replace(directory / f"{package.name}.info")


def percentage(text):
    value = float(text)
    if not 0 <= value <= 100:
        raise argparse.ArgumentTypeError("expected a percentage between 0 and 100")
    return value


def measure(package, target, tools, lib_only, offline, html, lcov=None):
    profdata, cov = tools
    target.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=target) as scratch:
        profiles = Path(scratch)
        command = [
            "cargo", "test", "--locked", "--no-fail-fast",
            "--message-format=json-render-diagnostics", "-p", package.name,
            "--lib" if lib_only else "--tests",
        ]
        if offline:
            command.append("--offline")
        with (profiles / "tests.log").open("w+", encoding="utf-8", errors="replace") as log:
            result = subprocess.run(
                command, cwd=ROOT, env=instrumented_environment(target, profiles), stdout=log,
            )
            log.seek(0)
            if result.returncode:
                for line in log:
                    if not line.startswith("{"):
                        sys.stderr.write(line)
                raise ValueError(f"cargo test exited with {result.returncode}")
            objects, passed = test_objects(log, package)
        raw = list(profiles.glob("*.profraw"))
        if not raw:
            raise ValueError("No LLVM profiles generated")
        merged = profiles / "merged.profdata"
        subprocess.run([profdata, "merge", "-sparse", "-o", merged, *raw], check=True)
        inputs = [
            "-instr-profile", merged, objects[0],
            *[f"-object={exe}" for exe in objects[1:]], package / "src",
        ]
        report = subprocess.check_output([cov, "export", "-summary-only", *inputs], cwd=ROOT)
        data = json.loads(report)["data"][0]
        lines = data["totals"]["lines"]
        if not lines["count"]:
            raise ValueError("No instrumented lines in src/")
        if lcov:
            export_lcov(package, lcov, cov, inputs)
        if html:
            subprocess.run([
                cov, "show", "-format=html", f"-output-dir={html.resolve() / package.name}",
                "-show-line-counts-or-regions", *inputs,
            ], cwd=ROOT, check=True)
        return passed, lines["count"], lines["covered"], file_counts(package, data["files"])


def counts(count, covered):
    return [count, covered, count - covered, f"{100*covered/count:.2f}"]


def run(args, tools, files=None):
    fields = ["lines", "covered", "missed", "line_percent"]
    if files is not None:
        details = csv.writer(files, lineterminator="\n")
        details.writerow(["package", "file", *fields])
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["package", "passed", *fields])
    failed = False
    for name in dict.fromkeys(args.packages):
        package = ROOT / "crates" / name
        if not re.fullmatch(r"[a-zA-Z0-9_-]+", name) or not (package / "Cargo.toml").is_file():
            print(f"Unknown workspace package {name!r}", file=sys.stderr)
            failed = True
            continue
        print(f"Measuring {name}", file=sys.stderr)
        try:
            passed, count, covered, rows = measure(
                package, args.target_dir.resolve(), tools, args.lib, args.offline, args.html, args.lcov,
            )
        except (OSError, ValueError, subprocess.CalledProcessError) as error:
            print(f"{name}: {error}", file=sys.stderr)
            failed = True
            continue
        if files is not None:
            for path, total, hits in rows:
                details.writerow([name, path, *counts(total, hits)])
            files.flush()
        writer.writerow([name, passed, *counts(count, covered)])
        sys.stdout.flush()
        percent = 100 * covered / count
        if percent < args.fail_under:
            print(
                f"{name}: {covered}/{count} lines ({percent:.8g}%) below "
                f"required {args.fail_under:g}%", file=sys.stderr,
            )
            failed = True
    return int(failed)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("packages", nargs="+", help="workspace package names")
    parser.add_argument("--target-dir", type=Path, default=ROOT / "target/coverage")
    parser.add_argument("--lib", action="store_true", help="only run library unit tests")
    parser.add_argument("--offline", action="store_true", help="pass --offline to cargo test")
    parser.add_argument("--files", type=Path, help="write per-source coverage to this CSV file")
    parser.add_argument("--html", type=Path, help="write annotated HTML under DIR/<package>", metavar="DIR")
    parser.add_argument("--lcov", type=Path, help="write DIR/<package>.info for LCOV tools", metavar="DIR")
    parser.add_argument(
        "--fail-under", type=percentage, default=0, metavar="PERCENT",
        help="fail if any measured package falls below this line coverage",
    )
    args = parser.parse_args()
    try:
        tools = llvm_tools()
        with args.files.open("w", newline="", encoding="utf-8") if args.files else nullcontext() as files:
            return run(args, tools, files)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    sys.exit(main())
