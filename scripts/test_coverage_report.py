"""Verify the coverage explorer against the native and aggregated CSV formats."""

from contextlib import redirect_stderr
import io
import json
from pathlib import Path
import re
import tempfile
import unittest
from unittest.mock import patch

import coverage_report as report


class ExplorerTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.summary = self.csv("summary", "package,lines,covered,passed\nx,3,1,2\n")
        self.details = self.csv("details", "package,file,lines,covered\nx,src/a.rs,3,1\n")

    def csv(self, name, text):
        path = self.root / name
        path.write_text(text, encoding="utf-8")
        return path

    def data(self, *args):
        page = report.explorer(self.summary, self.details, *args)
        return json.loads(re.search('id="data">(.*?)</script>', page).group(1))

    def test_native_csv_without_history(self):
        data = self.data()
        self.assertEqual(data["links"], {})
        self.assertEqual(data["packages"], [dict(name="x", lines=3, hits=1,
                                                tests=2, opt=False, warn=False)])
        self.assertEqual(data["files"][0]["name"], "x/src/a.rs")
        self.assertNotIn("previous", data["files"][0])

    def test_history_matches_by_path_and_uses_raw_counts(self):
        self.summary = self.csv("agg", "package,lines,covered,passed,profile,llvm_mismatches\n"
                                        "x,3,1,4,opt2,3\n")
        self.details = self.csv("files", "package,file,lines,covered\n"
                                         "x,crates/x/src/a.rs,2,0\nx,crates/x/src/b.rs,1,1\n")
        old = self.csv("old", "package,lines,covered,passed,line_percent\nx,6,4,1,66.67\n")
        data = self.data(old, self.root / "details")
        entry = data["packages"][0]
        self.assertTrue(entry["opt"] and entry["warn"])
        self.assertAlmostEqual(entry["previous"], 200 / 3)
        self.assertAlmostEqual(data["files"][0]["previous"], 100 / 3)
        self.assertIsNone(data["files"][1]["previous"])

    def test_invalid_counts_and_duplicates(self):
        for row in ["x,3,2,-1", "x,2,3,1", "x,0,0,2", "x,3,-1,1", "x,3",
                    "x,3,2,1\nx,2,1,0", ",3,3,1"]:
            with self.subTest(row=row), self.assertRaisesRegex(ValueError, "summary:"):
                report.read_counts(self.csv("summary", "package,lines,covered,passed\n" + row))

    def test_inconsistent_details(self):
        for row in ["x,src/lib.rs,3,2", "y,src/lib.rs,3,1", "x,src/lib.rs,4,1",
                    "x,src/../lib.rs,3,1", "x,src/.,3,1", "x,crates/y/src/lib.rs,3,1",
                    "x,src/lib.rs,1,0\nx,crates/x/src/lib.rs,2,1", ""]:
            with self.subTest(row=row), self.assertRaises(ValueError):
                self.csv("details", "package,file,lines,covered\n" + row)
                self.data()

    def test_path_cannot_end_embedded_payload(self):
        self.csv("details", "package,file,lines,covered\nx,src/</script><script>.rs,3,1\n")
        self.assertEqual(self.data()["files"][0]["name"], "x/src/</script><script>.rs")
        self.assertNotIn("</script><script>", report.explorer(self.summary, self.details))

    def test_pinned_sources(self):
        pin = "a" * 40
        with patch.object(report.subprocess, "check_output", return_value=f"# header\nx {pin}\n") as git:
            with self.assertRaises(ValueError):
                report.source_links("HEAD", ["x"])
            git.assert_not_called()
            links = report.source_links("abcdef0", ["oxideplay", "x"])
            self.assertTrue(links["x"].endswith(f"/x/blob/{pin}/"))
            self.assertTrue(links["oxideplay"].endswith("/blob/abcdef0/crates/oxideplay/"))
            with self.assertRaisesRegex(ValueError, "no pin"):
                report.source_links("abcdef0", ["missing"])

    def test_reject_overwriting_input_through_alias(self):
        alias = self.root / "report.html"
        alias.hardlink_to(self.details)
        with patch("sys.argv", ["report", str(self.summary), str(self.details), "-o", str(alias)]):
            with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
                report.main()
            self.assertEqual(error.exception.code, 2)
        self.assertEqual(len(report.read_counts(self.details, files=True)), 1)
