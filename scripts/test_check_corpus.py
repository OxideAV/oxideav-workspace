"""Offline checks for the workspace corpus runner, using a synthetic crate."""

from contextlib import redirect_stderr, redirect_stdout
import io
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import check_corpus


class CorpusTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.target = self.root / "crates/oxideav-sample/tests/docs_corpus.rs"
        self.target.parent.mkdir(parents=True)
        self.target.write_text("""\
#[test]
fn generated() {}
#[test]
#[ignore = "manual benchmark"]
fn benchmark() {}
#[test]
#[ignore = "requires the separate docs/audio/sample checkout"]
fn reference() {}
""", encoding="utf-8")
        self.corpus = self.root / "docs/audio/sample"

    def check(self, strict=False):
        self.log = io.StringIO()
        with redirect_stdout(self.log), redirect_stderr(self.log):
            return check_corpus.run(self.root, strict, None)

    @patch("check_corpus.subprocess.run")
    def test_missing_directory_is_visible_and_strict_fails(self, cargo):
        self.assertEqual(self.check(), 0)
        self.assertIn("SKIP", self.log.getvalue())
        self.assertEqual(self.check(strict=True), 1)
        self.assertIn("FAIL", self.log.getvalue())
        cargo.assert_not_called()

    @patch.dict("os.environ", {
        "OXIDEAV_AAC_STAGE_FIXTURES": "1",
        "EVC_CONFORMANCE_DIR": "/other",
        "EVC_CONF_FILTER": "single-stream",
    })
    @patch("check_corpus.subprocess.run")
    def test_only_marked_cases_are_selected_and_must_run(self, cargo):
        self.corpus.mkdir(parents=True)
        cargo.return_value.returncode = 0
        cargo.return_value.stdout = "test result: ok. 1 passed; 0 failed"
        self.assertEqual(self.check(strict=True), 0)
        args = cargo.call_args.args[0]
        self.assertEqual(args[args.index("--"):], ["--", "--ignored", "--exact", "reference"])
        for key in ("OXIDEAV_AAC_STAGE_FIXTURES", "EVC_CONFORMANCE_DIR", "EVC_CONF_FILTER"):
            self.assertNotIn(key, cargo.call_args.kwargs["env"])
        cargo.return_value.stdout = "test result: ok. 0 passed; 0 failed"
        self.assertEqual(self.check(), 1)
        cargo.return_value.returncode = 101
        self.assertEqual(self.check(), 1)

    def test_invalid_corpus_is_an_error_even_in_optional_mode(self):
        self.corpus.parent.mkdir(parents=True)
        self.corpus.write_text("not a directory", encoding="utf-8")
        with self.assertRaises(ValueError):
            self.check()

    def test_reject_silent_loss_of_annotations(self):
        self.target.write_text("#[test]\nfn reference() {}", encoding="utf-8")
        with self.assertRaises(ValueError):
            self.check()
