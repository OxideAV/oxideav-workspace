"""Record clean sibling heads or materialize the exact public source snapshot."""

import argparse
import concurrent.futures
from pathlib import Path
import re
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CRATES = ROOT / "crates"
LOCK = ROOT / "crates.lock"
NATIVE = {"oxideav-cli", "oxideav-tests", "oxideplay"}


def git(directory, *args):
    command = ["git", "-C", str(directory), *args]
    result = subprocess.run(command, capture_output=True, text=True)
    if result.returncode:
        raise ValueError(f"{directory.name}: {result.stderr.strip()}")
    return result.stdout.strip()


def check_name(name):
    if name in NATIVE or not re.fullmatch(r"oxideav(?:-[a-z0-9-]+)?", name):
        raise ValueError(f"invalid sibling name {name!r}")


def clean_head(path):
    if (path.is_symlink() or not (path / ".git").exists()
            or not (path / "Cargo.toml").is_file()):
        raise ValueError(f"{path}: expected an independent crate checkout")
    if git(path, "status", "--porcelain"):
        raise ValueError(f"{path.name}: local changes, leave this checkout intact and use a fresh workspace")
    return git(path, "rev-parse", "HEAD")


def read_snapshot():
    pins = {}
    for number, line in enumerate(LOCK.read_text(encoding="utf-8").splitlines(), 1):
        if not line.strip() or line.startswith("#"):
            continue
        fields = line.split()
        if len(fields) != 2 or not re.fullmatch(r"[0-9a-f]{40}", fields[1]):
            raise ValueError(f"invalid crates.lock line {number}")
        name, sha = fields
        check_name(name)
        if name in pins:
            raise ValueError(f"duplicate sibling {name}")
        pins[name] = sha
    if not pins:
        raise ValueError("empty crates.lock")
    return pins


def record(names, dry_run):
    # A partial checkout must never silently drop pins. Remove a retired
    # crate explicitly from the lock before refreshing it.
    missing = set(read_snapshot()) - names if LOCK.exists() else set()
    if missing or "oxideav" not in names:
        raise ValueError(f"incomplete checkout, missing {sorted(missing or {'oxideav'})}")
    lines = ["# OxideAV public siblings. Refresh with scripts/update-crates.sh --record"]
    for name in sorted(names):
        check_name(name)
        lines.append(f"{name} {clean_head(CRATES / name)}")
    content = "\n".join(lines) + "\n"
    if dry_run:
        print(content, end="")
    else:
        with tempfile.NamedTemporaryFile(mode="w", dir=ROOT, delete=False,
                                         encoding="utf-8", newline="\n") as out:
            out.write(content)
        stage = Path(out.name)
        stage.chmod(0o644)
        stage.replace(LOCK)
        print(f"Recorded {len(names)} sibling commits in crates.lock")


def checkout(item):
    name, sha = item
    dest = CRATES / name
    # Build outside the Cargo member glob. Failed downloads leave no
    # half-initialised sibling behind and existing clones are never reset.
    with tempfile.TemporaryDirectory(dir=ROOT) as tmp:
        path = Path(tmp) / name
        path.mkdir()
        git(path, "init", "--quiet")
        git(path, "remote", "add", "origin", f"https://github.com/OxideAV/{name}.git")
        git(path, "fetch", "--quiet", "--depth=1", "--no-tags", "origin", sha)
        git(path, "checkout", "--quiet", "--detach", "FETCH_HEAD")
        if clean_head(path) != sha:
            raise ValueError(f"{name}: fetched commit differs from crates.lock")
        path.rename(dest)


def run(args):
    names = {path.name for path in CRATES.iterdir() if path.is_dir()} - NATIVE
    if args.record:
        record(names, args.dry_run)
        return
    pins = read_snapshot()
    extra = names - pins.keys()
    if extra:
        raise ValueError(f"unrecorded workspace members: {sorted(extra)}")
    for name in sorted(names):
        actual = clean_head(CRATES / name)
        if actual != pins[name]:
            raise ValueError(f"{name}: expected {pins[name]}, found {actual}. Use a fresh workspace.")
    missing = [(name, sha) for name, sha in pins.items() if name not in names]
    if args.dry_run:
        for name, sha in missing:
            print(f"would checkout {name} {sha}")
        print(f"{len(names)} verified, {len(missing)} missing")
        return
    with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
        list(pool.map(checkout, missing))
    print(f"Verified {len(pins)} sibling commits ({len(missing)} fetched)")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--record", action="store_true")
    mode.add_argument("--locked", action="store_true")
    parser.add_argument("-n", "--dry-run", action="store_true")
    try:
        run(parser.parse_args())
    except (OSError, ValueError) as error:
        sys.exit(str(error))
