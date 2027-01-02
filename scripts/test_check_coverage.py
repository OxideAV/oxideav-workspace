"""Exercise the coverage reporter without building Rust dependencies."""

import argparse
from contextlib import redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import check_coverage as coverage


def artifact(package, name, kind="lib", harness=True):
    return json.dumps({
        "reason": "compiler-artifact",
        "manifest_path": str(package / "Cargo.toml"),
        "target": {"kind": [kind]},
        "profile": {"test": harness},
        "executable": name,
    })


class CoverageTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.package = self.root / "crates/oxideav-sample"
        self.package.mkdir(parents=True)
        (self.package / "Cargo.toml").touch()

    def test_includes_the_program_executed_by_integration_tests(self):
        objects, count = coverage.test_objects([
            artifact(self.package, "/app", "bin", False),
            artifact(self.package, "/app", "bin", False),
            artifact(self.package, "/unit", "bin"),
            artifact(self.package, "/integration", "test"),
            artifact(self.package, "/build", "custom-build", False),
            artifact(self.root, "/sibling"),
            artifact(self.package, None),
            "{application output}",
            '{"reason": "build-finished"}',
            "test result: ok. 2 passed; 0 failed; 1 ignored",
            "test result: ok. 5 passed; 0 failed; 0 ignored",
        ], self.package)
        self.assertEqual(objects, ["/app", "/unit", "/integration"])
        self.assertEqual(count, 7)

    def test_empty_suite_does_not_produce_coverage(self):
        with self.assertRaises(ValueError):
            coverage.test_objects([
                artifact(self.package, "/unit"), "test result: ok. 0 passed; 1 ignored",
            ], self.package)

    def test_instrumentation_preserves_existing_flags(self):
        for field, separator in [("RUSTFLAGS", " "), ("CARGO_ENCODED_RUSTFLAGS", "\x1f")]:
            with self.subTest(field=field), patch.dict(os.environ, {field: "-Copt-level=2"}, clear=True):
                env = coverage.instrumented_environment(self.root, self.package)
                self.assertEqual(env[field].split(separator), [
                    "-Copt-level=2", "-Cinstrument-coverage", "-Cdebuginfo=line-tables-only",
                ])
                self.assertEqual(Path(env["LLVM_PROFILE_FILE"]).parent, self.package)

    def test_files_are_relative_and_sorted_by_missing_lines(self):
        def entry(name, count, covered):
            return {
                "filename": str(self.package / "src" / name),
                "summary": {"lines": {"count": count, "covered": covered}},
            }

        rows = coverage.file_counts(self.package, [
            entry("lib.rs", 20, 15), entry("generated.rs", 0, 0),
            entry("a.rs", 10, 5), entry("audio/mix.rs", 50, 12),
        ])
        self.assertEqual(rows, [
            ("src/audio/mix.rs", 50, 12), ("src/a.rs", 10, 5), ("src/lib.rs", 20, 15),
        ])

    @patch("check_coverage.subprocess.run")
    def test_lcov_paths_and_failed_export(self, run):
        def write_trace(command, *, cwd, stdout, check):
            self.assertEqual(command, ["llvm-cov", "export", "-format=lcov", "binary"])
            self.assertTrue(check)
            self.assertEqual(cwd, self.root)
            stdout.write(os.fsencode(f"SF:{self.package}/src/a file.rs\n"))
            stdout.write(b"DA:12,4\nend_of_record\n")
            stdout.write(b"SF:crates/oxideav-sample/src/sub/more.rs\nend_of_record\n")

        directory = self.root / "reports"
        output = directory / "oxideav-sample.info"
        run.side_effect = write_trace
        with patch.object(coverage, "ROOT", self.root):
            coverage.export_lcov(self.package, directory, "llvm-cov", ["binary"])
            expected = (
                b"SF:crates/oxideav-sample/src/a file.rs\nDA:12,4\nend_of_record\n"
                b"SF:crates/oxideav-sample/src/sub/more.rs\nend_of_record\n"
            )
            self.assertEqual(output.read_bytes(), expected)
            run.side_effect = subprocess.CalledProcessError(1, "llvm-cov")
            with self.assertRaises(subprocess.CalledProcessError):
                coverage.export_lcov(self.package, directory, "llvm-cov", ["binary"])
            self.assertEqual(output.read_bytes(), expected)
            self.assertEqual(list(directory.iterdir()), [output])

    def test_percentage_range(self):
        for value in ["-1", "100.01", "inf", "NaN"]:
            with self.subTest(value=value), self.assertRaises(argparse.ArgumentTypeError):
                coverage.percentage(value)
        self.assertEqual(coverage.percentage("0"), 0)
        self.assertEqual(coverage.percentage("100"), 100)
        self.assertEqual(coverage.percentage("75.5"), 75.5)

    def test_baseline_rejects_incomplete_ambiguous_or_invalid_reports(self):
        header = "package,lines,covered\n"
        for text in [
            "", "package,file,lines,covered\na,src/lib.rs,20,10",
            header + "b,10,5", header + "a,10,5\na,10,6", header + "a,10",
            header + "a,0,0", header + "a,10,-1", header + "a,10,11",
        ]:
            with self.subTest(text=text), self.assertRaises(ValueError):
                coverage.read_baseline(io.StringIO(text), ["a"])

    @patch("check_coverage.measure")
    def test_baseline_uses_counts_and_allows_exact_drop(self, measure):
        source = io.StringIO(
            "package,passed,lines,covered,missed,line_percent\n"
            "oxideav-sample,5,100000,92344,7656,92.34\n"
            "oxideav-other,1,4,3,1,75.00\n"
        )
        packages = [self.package.name]
        baseline = coverage.read_baseline(source, packages)
        args = SimpleNamespace(
            packages=packages, target_dir=self.root, jobs=1, lib=False, offline=True, html=None,
            lcov=None, fail_under=0, max_drop=0,
        )
        measure.return_value = (5, 100000, 92343, [])
        out, err = io.StringIO(), io.StringIO()
        with patch.object(coverage, "ROOT", self.root), redirect_stdout(out), redirect_stderr(err):
            self.assertEqual(coverage.run(args, (), baseline=baseline), 1)
            self.assertIn("-0.001 percentage points", err.getvalue())
            self.assertIn("oxideav-sample,5,100000,92343,7657,92.34", out.getvalue())
            args.max_drop = 0.001
            self.assertEqual(coverage.run(args, (), baseline=baseline), 0)
            args.fail_under = 93
            self.assertEqual(coverage.run(args, (), baseline=baseline), 1)

    @patch("check_coverage.measure")
    def test_threshold_is_per_package_before_rounding_and_keeps_rows(self, measure):
        other = self.package.parent / "oxideav-other"
        other.mkdir()
        (other / "Cargo.toml").touch()
        measure.side_effect = [(1, 3, 2, []), (1, 100, 100, [])]
        args = SimpleNamespace(
            packages=[self.package.name, other.name], target_dir=self.root, jobs=1,
            lib=False, offline=True, html=None, lcov=None, fail_under=66.67,
        )
        out, err = io.StringIO(), io.StringIO()
        with patch.object(coverage, "ROOT", self.root), redirect_stdout(out), redirect_stderr(err):
            self.assertEqual(coverage.run(args, ()), 1)
            self.assertIn("2/3 lines", err.getvalue())
            self.assertIn("oxideav-sample,1,3,2,1,66.67", out.getvalue())
            self.assertIn("oxideav-other,1,100,100,0,100.00", out.getvalue())
            measure.side_effect = [(1, 4, 3, []), (1, 3, 3, [])]
            args.fail_under = 75
            self.assertEqual(coverage.run(args, ()), 0)

    def test_parallelism_requires_positive_limit(self):
        for n in ("-1", "0"):
            with patch("sys.argv", ["check", "--jobs", n, "oxideav-sample"]):
                with self.assertRaises(SystemExit), redirect_stderr(io.StringIO()):
                    coverage.main()

    @patch("check_coverage.measure")
    def test_parallel_jobs_use_separate_caches_and_order_the_csv(self, measure):
        names = ["oxideav-sample", "oxideav-fast", "oxideav-broken", "oxideav-last"]
        for name in names[1:]:
            path = self.package.parent / name
            path.mkdir()
            (path / "Cargo.toml").touch()
        rendezvous = threading.Barrier(2, timeout=10)
        done = threading.Event()
        targets = {}

        def fake(package, target, *args):
            name = package.name
            targets[name] = target
            if name in names[:2]:
                rendezvous.wait()
            if name == names[0]:
                self.assertTrue(done.wait(10))
            if name == names[2]:
                raise ValueError("failed in worker")
            if name == names[3]:
                done.set()
            return (1, 4, 3, [("src/lib.rs", 4, 3)])

        measure.side_effect = fake
        args = SimpleNamespace(
            packages=names + [names[0]], target_dir=self.root, jobs=2, lib=False,
            offline=True, html=None, lcov=None, fail_under=0,
        )
        out, err, files = io.StringIO(), io.StringIO(), io.StringIO()
        with patch.object(coverage, "ROOT", self.root), redirect_stdout(out), redirect_stderr(err):
            self.assertEqual(coverage.run(args, (), files), 1)
        self.assertEqual(measure.call_count, 4)
        self.assertEqual(len(set(targets.values())), 2)
        self.assertNotEqual(targets[names[0]], targets[names[1]])
        self.assertEqual(targets[names[1]], targets[names[3]])
        self.assertIn("oxideav-broken: failed in worker", err.getvalue())
        for stream in (out, files):
            self.assertEqual([line.split(",")[0] for line in stream.getvalue().splitlines()[1:]],
                             [names[0], names[1], names[3]])

    @patch("check_coverage.measure")
    def test_failures_are_visible_and_never_counted(self, measure):
        broken = self.package.parent / "oxideav-broken"
        broken.mkdir()
        (broken / "Cargo.toml").touch()
        measure.side_effect = [ValueError("failed tests"), (13, 30, 25, [("src/lib.rs", 30, 25)])]
        args = SimpleNamespace(
            packages=["../crates", "oxideav-broken", self.package.name, self.package.name],
            target_dir=self.root, jobs=1, lib=False, offline=True, html=None, lcov=None, fail_under=0,
        )
        out, err, files = io.StringIO(), io.StringIO(), io.StringIO()
        with patch.object(coverage, "ROOT", self.root), redirect_stdout(out), redirect_stderr(err):
            self.assertEqual(coverage.run(args, (), files), 1)
        self.assertEqual(files.getvalue().splitlines(), [
            "package,file,lines,covered,missed,line_percent",
            "oxideav-sample,src/lib.rs,30,25,5,83.33",
        ])
        self.assertEqual(measure.call_count, 2)
        self.assertIn("Unknown workspace package", err.getvalue())
        self.assertIn("failed tests", err.getvalue())
        self.assertEqual(out.getvalue().splitlines(), [
            "package,passed,lines,covered,missed,line_percent",
            "oxideav-sample,13,30,25,5,83.33",
        ])


if __name__ == "__main__":
    unittest.main()
