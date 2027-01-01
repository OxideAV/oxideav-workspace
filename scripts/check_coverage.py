#!/usr/bin/env python3
"""Measure Rust source coverage for selected workspace packages.

Run, for example,
    python3 scripts/check_coverage.py oxideav-g711 oxideplay > coverage.csv

Install the active toolchain's LLVM tools with `rustup component add
llvm-tools-preview`. Instrumented builds use target/coverage by default.
Each package runs separately with its default features. Counts cover the
package's src/ tree, including inline tests. Integration tests contribute
hits but their own source lines are excluded. Ignored tests and doctests
are outside the run. A failed package returns a nonzero exit status and
does not contribute a row to the CSV.
"""

import argparse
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


def measure(package, target, tools, lib_only, offline):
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
        report = subprocess.check_output([
            cov, "export", "-summary-only", "-instr-profile", merged,
            objects[0], *[f"-object={exe}" for exe in objects[1:]], package / "src",
        ], cwd=ROOT)
        lines = json.loads(report)["data"][0]["totals"]["lines"]
        if not lines["count"]:
            raise ValueError("No instrumented lines in src/")
        return passed, lines["count"], lines["covered"]


def run(args, tools):
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["package", "passed", "lines", "covered", "missed", "line_percent"])
    failed = False
    for name in dict.fromkeys(args.packages):
        package = ROOT / "crates" / name
        if not re.fullmatch(r"[a-zA-Z0-9_-]+", name) or not (package / "Cargo.toml").is_file():
            print(f"Unknown workspace package {name!r}", file=sys.stderr)
            failed = True
            continue
        print(f"Measuring {name}", file=sys.stderr)
        try:
            passed, count, covered = measure(
                package, args.target_dir.resolve(), tools, args.lib, args.offline,
            )
        except (OSError, ValueError, subprocess.CalledProcessError) as error:
            print(f"{name}: {error}", file=sys.stderr)
            failed = True
            continue
        writer.writerow([name, passed, count, covered, count - covered, f"{100*covered/count:.2f}"])
        sys.stdout.flush()
    return int(failed)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("packages", nargs="+", help="workspace package names")
    parser.add_argument("--target-dir", type=Path, default=ROOT / "target/coverage")
    parser.add_argument("--lib", action="store_true", help="only run library unit tests")
    parser.add_argument("--offline", action="store_true", help="pass --offline to cargo test")
    args = parser.parse_args()
    try:
        tools = llvm_tools()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))
    return run(args, tools)


if __name__ == "__main__":
    sys.exit(main())
