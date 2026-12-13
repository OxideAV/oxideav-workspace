#!/usr/bin/env python3
"""Check public Markdown against this workspace checkout. See guides/maintenance.md."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from functools import lru_cache
from html.parser import HTMLParser
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
from urllib.parse import unquote, urlsplit

try:
    from markdown_it import MarkdownIt
except ImportError:
    raise SystemExit("Install the Markdown checker with python3 -m pip install 'markdown-it-py>=4,<5'")

if __package__:
    from .snapshot import NATIVE, ROOT, read_snapshot
else:
    from snapshot import NATIVE, ROOT, read_snapshot


@dataclass
class Page:
    path: Path
    anchors: set = field(default_factory=set)
    links: list = field(default_factory=list)
    examples: list = field(default_factory=list)
    ignored: int = 0


class HtmlLinks(HTMLParser):
    def __init__(self, page, line):
        super().__init__()
        self.page = page
        self.line = line

    def handle_starttag(self, tag, attrs):
        for key, value in attrs:
            if not value:
                continue
            if key == "id" or (tag == "a" and key == "name"):
                self.page.anchors.add(value)
            if (tag, key) in (("a", "href"), ("img", "src")):
                self.page.links.append((self.line + self.getpos()[0] - 1, value))


def read_page(path):
    """Use rendered link destinations, including definitions, images and inline HTML."""
    page = Page(path)
    tokens = MarkdownIt("commonmark").enable("table").parse(path.read_text(encoding="utf8"))
    for index, token in enumerate(tokens):
        line = token.map[0] + 1 if token.map else 1
        if token.type == "heading_open":
            title = "".join(t.content for t in tokens[index + 1].children
                            if t.type in ("text", "code_inline"))
            slug = re.sub(r"[^\w -]", "", title.lower()).replace(" ", "-")
            anchor = slug
            suffix = 0
            while anchor in page.anchors:
                suffix += 1
                anchor = f"{slug}-{suffix}"
            page.anchors.add(anchor)
        if token.type == "html_block":
            HtmlLinks(page, line).feed(token.content)
        if token.type == "inline":
            for child in token.children:
                if child.type in ("hardbreak", "softbreak"):
                    line += 1
                if child.type in ("link_open", "image"):
                    page.links.append((line, child.attrGet("href" if child.type == "link_open" else "src")))
                if child.type == "html_inline":
                    HtmlLinks(page, line).feed(child.content)
        if token.type == "fence":
            tags = re.split(r"[,\s]+", token.info.strip())
            if tags[0] in ("rust", "no_run", "ignore"):
                if "ignore" in tags:
                    page.ignored += 1
                else:
                    page.examples.append((path, line, token.content))
    return page


def public_pages():
    paths = [*ROOT.glob("*.md"), *(ROOT / "guides").rglob("*.md")]
    members = NATIVE | set(read_snapshot())
    members.update(p.parent.name for p in (ROOT / "crates").glob("*/Cargo.toml"))
    for name in sorted(members):
        base = ROOT / "crates" / name
        if not (base / "README.md").is_file():
            raise ValueError(f"{base}/README.md missing. Run ./scripts/update-crates.sh --locked")
        paths.extend(p for p in base.glob("*.md") if p.name != "CHANGELOG.md")
    return [read_page(path) for path in sorted(paths)]


def check_links(pages, root):
    index = {p.path: p for p in pages}
    errors = []
    checked = 0
    for page in pages:
        for line, url in page.links:
            parts = urlsplit(url)
            if parts.netloc or parts.scheme in {"http", "https", "mailto", "tel"}:
                continue
            checked += 1
            path = unquote(parts.path)
            target = (page.path.parent / path).resolve() if path else page.path
            context = f"{page.path.relative_to(root)}:{line}: {url!r}"
            if parts.scheme or not url or url == "#":
                errors.append(f"{context} is not a valid public link")
            elif (not target.is_relative_to(root)
                  or target.relative_to(root).parts[:1] in (("docs",), ("opendocs",))):
                errors.append(f"{context} points outside the public checkout")
            elif not target.exists():
                errors.append(f"{context} has a missing target")
            elif parts.fragment and target.suffix.lower() == ".md":
                if target not in index:
                    index[target] = read_page(target)
                if unquote(parts.fragment) not in index[target].anchors:
                    errors.append(f"{context} has a missing Markdown anchor")
    print(f"Checked {checked} local links across {len(pages)} public documents")
    return errors


def rust_source(code):
    """Reveal rustdoc setup lines and wrap statement snippets for type checking."""
    code = re.sub(r"^([ \t]*)#(?: |$|(?=#))", r"\1", code, flags=re.M)
    if re.search(r"^[ \t]*fn\s+main\s*\(", code, re.M):
        return code, 0
    # A trailing Ok::<_, E>(()) gives the closure its concrete error type.
    if re.search(r"Ok\s*::[^\n]*\s*$", code):
        return "fn main() { let _ = (|| {\n" + code + "\n})(); }\n", 1
    tail = "" if re.search(r"Ok\(\(\)\)\s*$", code) else "\nOk(())"
    return "fn main() -> Result<(), Box<dyn std::error::Error>> {\n" + code + tail + "\n}\n", 1


@lru_cache(maxsize=1)
def cargo_metadata():
    """Use Cargo's exact artifacts and dependency directories, even with a warm cache."""
    command = ["cargo", "check", "--workspace", "--lib", "--locked",
               "--features", "oxideav-dvd/mkv-output", "--message-format=json-render-diagnostics"]
    result = subprocess.run(command, cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True)
    libraries = {}
    search = set()
    for record in map(json.loads, result.stdout.splitlines()):
        if record["reason"] != "compiler-artifact":
            continue
        target = record["target"]
        for path in map(Path, record["filenames"]):
            if path.suffix in (".rmeta", ".rlib", ".so", ".dylib", ".dll"):
                search.add(path.parent)
                if "lib" in target["kind"] and target["name"].startswith("oxide"):
                    libraries[target["name"]] = path
    if not libraries:
        raise ValueError("cargo check returned no OxideAV libraries")
    return libraries, [f"-Ldependency={p}" for p in sorted(search)]


def compile_example(example, libraries, search, root):
    path, line, code = example
    source, offset = rust_source(code)
    names = sorted(set(re.findall(r"\boxide\w*\b", source)).intersection(libraries))
    externs = [f"--extern={name}={libraries[name]}" for name in names]
    with tempfile.TemporaryDirectory() as tmp:
        # Metadata-only compilation checks types without running or linking snippets.
        result = subprocess.run(
            ["rustc", "--edition=2024", "--emit=metadata", "--out-dir", tmp,
             "--error-format=short", "-Awarnings", *search, *externs, "-"],
            text=True, input=source, capture_output=True, cwd=root)
    if result.returncode:
        location = path.relative_to(root)
        diagnostics = re.sub(r"<anon>:(\d+):",
                             lambda m: f"{location}:{line + int(m[1]) - offset}:",
                             result.stderr)
        return f"{location}:{line}: Rust example failed\n{diagnostics.strip()}"


def check_examples(pages):
    # Historical investigation logs contain code diffs, not public API examples.
    snippets = [example for page in pages
                if page.path.parent.parent != ROOT / "crates"
                or page.path.name in ("README.md", "ENGINEERING.md", "BENCHMARKS.md")
                for example in page.examples]
    if not snippets:
        raise ValueError("No Rust examples found")
    libraries, search = cargo_metadata()
    with ThreadPoolExecutor(max_workers=4) as pool:
        results = pool.map(lambda e: compile_example(e, libraries, search, ROOT), snippets)
        errors = [message for message in results if message]
    print(f"Type-checked {len(snippets)} Rust examples, "
          f"skipped {sum(p.ignored for p in pages)} marked ignore")
    return errors


def parse_registry(output):
    """Combine software backends (including separate encoder/decoder rows)."""
    registry = {"container": {}, "codec": {}}
    group = name = None
    for line in output.splitlines():
        if line == "Containers:":
            group = "container"
            continue
        if line.endswith(" codecs:"):
            group, name = "codec", None
            continue
        fields = line.split()
        if not fields or fields[0] in ("Name", "Codec") or fields[0].startswith("─"):
            continue
        if group == "container" and len(fields) == 2 and re.fullmatch("[D.][M.]", fields[1]):
            name, caps = fields
        elif group == "codec" and len(fields) in (4, 5) and re.fullmatch("[D.][E.]", fields[-3]):
            if len(fields) == 5:
                name = fields[0]
            if not name:
                raise ValueError(f"Missing codec ID in {line!r}")
            caps = fields[-3]
            if fields[-2] == "✓":
                continue
            if fields[-2] != ".":
                raise ValueError(f"Unknown hardware indicator in {line!r}")
        else:
            raise ValueError(f"Unrecognized oxideav list row {line!r}")
        registry[group].setdefault(name, set()).update(set(caps) - {"."})
    if not all(registry.values()):
        raise ValueError("No containers or software codecs in oxideav list")
    return registry


def capability_rows(markdown):
    """Use rendered table cells so escaped pipes and code fences are harmless."""
    group = fields = None
    for token in MarkdownIt("commonmark").enable("table").parse(markdown):
        if token.type == "table_open":
            group = None
        elif token.type == "tr_open":
            fields, line = [], token.map[0] + 1
        elif token.type == "inline" and fields is not None:
            fields.append(token.content.strip())
        elif token.type == "tr_close":
            if fields[1:3] == ["Demux", "Mux"]:
                group = "container"
            elif fields[1:3] == ["Decode", "Encode"]:
                group = "codec"
            elif group:
                yield line, group, fields[:3]
            elif "<!-- support:" in fields[0]:
                raise ValueError(f"guides/formats.md:{line}: unsupported table header")
            fields = None


def compare_capabilities(markdown, registry):
    errors, probes = [], []
    count = 0
    for line, group, (label, first, second) in capability_rows(markdown):
        count += 1
        context = f"guides/formats.md:{line}: {label.split('<!--')[0].strip()}"
        metadata = re.search(r"<!-- support: (.+?) -->$", label)
        if not metadata:
            errors.append(f"{context} needs a support annotation (see guides/maintenance.md)")
            continue
        flags = "DM" if group == "container" else "DE"
        direct, actual, expected = set(), set(), set()
        names = {}
        for item in metadata[1].split():
            if item == "stub" and metadata[1] == "stub":
                continue
            if re.fullmatch(r"[DME]=oxideav_\w+(?:::\w+)+(?:\(\))?", item):
                flag, symbol = item.split("=")
                if flag not in flags or flag in direct:
                    errors.append(f"{context} invalid direct flag {flag}")
                direct.add(flag)
                probe = f"let _ = {symbol[:-2]};" if symbol.endswith("()") else f"use {symbol} as _;"
                probes.append((line, probe))
            else:
                name, _, override = item.partition(":")
                if name not in registry[group]:
                    errors.append(f"{context} unknown software {group} ID {name!r}")
                    continue
                if name in names or not set(override) <= set(flags):
                    errors.append(f"{context} invalid or repeated ID {item!r}")
                names[name] = override
                actual.update(registry[group][name])
        for flag, cell in zip(flags, (first, second)):
            if cell.startswith(("✅", "🟢", "🟡", "🚧")):
                expected.add(flag)
            elif not cell.startswith("—"):
                errors.append(f"{context} unknown status for {flag}: {cell[:30]!r}")
            if ("*direct*" in cell) != (flag in direct):
                errors.append(f"{context} {flag} needs matching *direct* marker and API path")
        for name, override in names.items():
            wanted = set(override) if override else expected - direct
            found = registry[group][name]
            if found != wanted:
                errors.append(f"{context} expects {name} {sorted(wanted)}, found {sorted(found)}")
        if actual | direct != expected or actual & direct:
            errors.append(f"{context} documents {sorted(expected)}, "
                          f"registry has {sorted(actual)}, direct APIs cover {sorted(direct)}")
    if not count:
        errors.append("guides/formats.md: no capability rows found")
    return errors, probes, count


def check_formats():
    command = ["cargo", "run", "--locked", "-p", "oxideav-cli", "--", "--no-hwaccel", "list"]
    result = subprocess.run(command, cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True)
    path = ROOT / "guides" / "formats.md"
    errors, probes, count = compare_capabilities(path.read_text(encoding="utf8"),
                                                  parse_registry(result.stdout))
    if probes:
        libraries, search = cargo_metadata()
        for line, code in probes:
            failure = compile_example((path, line, code), libraries, search, ROOT)
            if failure:
                errors.append(failure)
    print(f"Checked {count} capability rows and {len(probes)} direct API references")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--only", choices=("links", "examples", "formats"))
    only = parser.parse_args().only

    def report(errors):
        for message in errors:
            print(message, file=sys.stderr)
        return len(errors)

    failures = 0
    if only != "formats":
        pages = public_pages()
        if only != "examples":
            failures += report(check_links(pages, ROOT))
        if only != "links":
            failures += report(check_examples(pages))
    if only in (None, "formats"):
        failures += report(check_formats())
    return 1 if failures else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.CalledProcessError) as exc:
        sys.exit(str(exc))
