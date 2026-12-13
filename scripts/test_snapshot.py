"""Exercise the release checkout against temporary Git repos, entirely offline."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


class SnapshotTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name)
        self.workspace = self.base / "workspace"
        scripts = self.workspace / "scripts"
        scripts.mkdir(parents=True)
        for name in ("snapshot.py", "update-crates.sh"):
            shutil.copy(Path(__file__).with_name(name), scripts)
        self.crates = self.workspace / "crates"
        self.crates.mkdir()
        self.lock = self.workspace / "crates.lock"
        self.repo = self.base / "oxideav.git"
        self.repo.mkdir()
        self.env = dict(os.environ, GIT_ALLOW_PROTOCOL="file", GIT_CONFIG_COUNT="1",
                        GIT_CONFIG_KEY_0=f"url.{self.base.as_uri()}/.insteadOf",
                        GIT_CONFIG_VALUE_0="https://github.com/OxideAV/")
        self.git("init", "--quiet")
        self.pinned = self.commit("v1")
        self.tip = self.commit("v2")
        self.lock.write_text(f"oxideav {self.pinned}\n")

    def git(self, *args):
        return subprocess.check_output(["git", "-C", self.repo, *args], text=True).strip()

    def commit(self, text):
        (self.repo / "Cargo.toml").write_text(text)
        self.git("add", "Cargo.toml")
        self.git("-c", "user.name=Test", "-c", "user.email=test@example.org",
                 "commit", "--quiet", "-m", text)
        return self.git("rev-parse", "HEAD")

    def snapshot(self, *args, ok=True):
        process = subprocess.run(["bash", "scripts/update-crates.sh", *args],
                                 cwd=self.workspace, env=self.env,
                                 capture_output=True, text=True)
        self.assertEqual(process.returncode == 0, ok, process.stderr)
        return process

    def test_exact_checkout_and_record(self):
        self.snapshot("--locked", "-n")
        self.assertEqual(list(self.crates.iterdir()), [])
        self.snapshot("--locked")
        self.assertEqual((self.crates / "oxideav/Cargo.toml").read_text(), "v1")
        self.snapshot("--record")
        self.assertEqual(self.lock.read_text().splitlines()[-1], f"oxideav {self.pinned}")
        self.snapshot("--locked")
        self.assertFalse((self.workspace / "docs").exists())

    def test_no_reset_or_overwrite(self):
        self.snapshot("--locked")
        self.lock.write_text(f"oxideav {self.tip}\n")
        self.snapshot("--locked", ok=False)
        manifest = self.crates / "oxideav/Cargo.toml"
        self.assertEqual(manifest.read_text(), "v1")
        manifest.write_text("local")
        self.snapshot("--locked", ok=False)
        self.snapshot("--record", ok=False)
        self.assertEqual(manifest.read_text(), "local")
        self.assertIn(self.tip, self.lock.read_text())

    def test_bad_pins_and_extra_members(self):
        valid = self.lock.read_text()
        for bad in ("", valid * 2, "oxideav master\n",
                    f"../docs {self.tip}\n", f"oxideav-cli {self.tip}\n"):
            self.lock.write_text(bad)
            self.snapshot("--locked", ok=False)
        self.lock.write_text(valid)
        (self.crates / "oxideav-unpinned").mkdir()
        self.snapshot("--locked", ok=False)


if __name__ == "__main__":
    unittest.main()
