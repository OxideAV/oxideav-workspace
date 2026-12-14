"""Prepare the Cargo.lock copy in a fullrust checkout before cargo build --locked."""

from pathlib import Path
import re

# The pinned fullrust image supplies this exact version as a path dependency.
# Keep its dependency graph and all other packages (including checksums) locked.
lock = Path("Cargo.lock")
text, matches = re.subn(
    r'(?m)^(name = "getrandom"\nversion = "0\.2\.17"\n)'
    r'source = "registry\+https://github\.com/rust-lang/crates\.io-index"\n'
    r'checksum = "[0-9a-f]{64}"\n',
    r"\1",
    lock.read_text(),
)
if matches != 1:
    raise SystemExit("Review the fullrust getrandom patch against the current Cargo.lock")
lock.write_text(text)
