#!/usr/bin/env python3
"""Run the explicitly marked integration tests for the separate docs checkout."""

import argparse
from pathlib import Path
import os
import re
import stat
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
REASON = '#[ignore = "requires the separate docs/'
CASE = re.compile(r'^#\[ignore = "requires the separate (docs/[^"]+) checkout"\]\s*fn (\w+)\(', re.M)


def discover(root):
    suites = {}
    for path in sorted((root / "crates").glob("oxideav-*/tests/*.rs")):
        text = path.read_text(encoding="utf-8")
        cases = CASE.findall(text)
        if len(cases) != text.count(REASON) or (path.stem == "docs_corpus" and not cases):
            raise ValueError(f"Check the corpus test annotations in {path}")
        for directory, name in cases:
            key = (path.parents[1].name, path.stem, directory)
            suites.setdefault(key, []).append(name)
    if not suites:
        raise ValueError("No corpus suites found. Check out the workspace crates first.")
    return suites


def run(root, strict, package):
    suites = discover(root)
    if package and not any(key[0] == package for key in suites):
        raise ValueError(f"No marked corpus checks for {package}")
    # AAC can regenerate fixtures on request. A validation run must be read-only.
    env = os.environ.copy()
    env.pop("OXIDEAV_AAC_STAGE_FIXTURES", None)
    # Check the complete staged EVC sets, even in a developer shell
    # configured to investigate one stream in another directory.
    env.pop("EVC_CONF_FILTER", None)
    env.pop("EVC_CONFORMANCE_DIR", None)
    passed = skipped = failed = 0
    for (crate, target, directory), names in suites.items():
        if package and crate != package:
            continue
        label = f"{crate} {target} ({len(names)} selected)"
        try:
            mode = (root / directory).stat().st_mode
        except FileNotFoundError:
            print(f"{'FAIL' if strict else 'SKIP'} {label} requires {directory}", flush=True)
            skipped += len(names)
            continue
        if not stat.S_ISDIR(mode):
            raise ValueError(f"Expected a directory at {directory}")
        print(f"Running {label}", flush=True)
        result = subprocess.run(
            ["cargo", "test", "--locked", "--quiet", "-p", crate, "--test", target,
             "--", "--ignored", "--exact", *names],
            cwd=root, env=env, text=True, capture_output=True,
        )
        # A disabled feature or stale filter can make libtest succeed with zero tests.
        if result.returncode or f"test result: ok. {len(names)} passed;" not in result.stdout:
            print(result.stderr, result.stdout, file=sys.stderr)
            print(f"FAIL {label} did not pass every selected test", file=sys.stderr)
            failed += 1
        else:
            passed += len(names)
    print(f"{passed} corpus tests passed, {skipped} unavailable, {failed} suites failed.")
    return int(failed > 0 or (strict and skipped > 0))


def main():
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog="Missing fixture directories are reported as skips by default. In a staged "
        "directory every selected test must run and pass. The large ProRes and staged H.264 "
        "comparisons require ffmpeg on PATH. Set CARGO_NET_OFFLINE=true for cached builds.",
    )
    parser.add_argument("--strict", action="store_true", help="fail on any missing corpus directory")
    parser.add_argument("-p", "--package", help="limit to a crate, e.g. oxideav-flac")
    args = parser.parse_args()
    try:
        return run(ROOT, args.strict, args.package)
    except (OSError, ValueError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    sys.exit(main())
