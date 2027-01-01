"""Exercise the coverage reporter without building Rust dependencies."""

from contextlib import redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import tempfile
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

    @patch("check_coverage.measure")
    def test_failures_are_visible_and_never_counted(self, measure):
        broken = self.package.parent / "oxideav-broken"
        broken.mkdir()
        (broken / "Cargo.toml").touch()
        measure.side_effect = [ValueError("failed tests"), (13, 30, 25, [("src/lib.rs", 30, 25)])]
        args = SimpleNamespace(
            packages=["../crates", "oxideav-broken", self.package.name, self.package.name],
            target_dir=self.root, lib=False, offline=True, html=None,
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
