"""Small, offline fixtures for the public documentation checks."""

from pathlib import Path
import tempfile
import unittest

if __package__:
    from . import check_docs as docs
else:
    import check_docs as docs


class MarkdownTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()

    def write(self, name, markdown):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(markdown, encoding="utf8")
        return docs.read_page(path)

    def test_rendered_links_and_fragments(self):
        page = self.write("README.md", """\
[details][ref] and [`code`](sub/file%20name.md#custom)
![image](sub/picture.png)
[online](https://example.org/)

[ref]: sub/file%20name.md#an-api-1

`[fake](absent)`

```text
[fake](absent)
```
""")
        self.write("sub/file name.md", """\
# An `API`
# An `API`
<a id="custom"></a>
""")
        (self.root / "sub/picture.png").touch()
        self.assertEqual([], docs.check_links([page], self.root))
        self.assertEqual(4, len(page.links))

    def test_missing_file_anchor_and_optional_checkout(self):
        page = self.write("README.md", """\
[missing](missing.md)
[anchor](#no-such-heading)
<a href="docs/spec.pdf">optional</a>
[traversal](../)
""")
        (self.root / "docs").mkdir()
        (self.root / "docs/spec.pdf").touch()
        errors = docs.check_links([page], self.root)
        self.assertEqual(4, len(errors))
        for line in range(1, 5):
            self.assertIn(f"README.md:{line}:", errors[line - 1])

    def test_examples_reveal_setup_skip_ignore_and_never_run(self):
        page = self.write("README.md", """\
~~~rust,no_run
# let x = 42;
##[allow(unused_variables)]
let y = x;
std::fs::read("absent")?;
Ok::<(), std::io::Error>(())
~~~

```rust,ignore
invalid rust
```

```rust
fn main() { panic!("compile only") }
```
""")
        self.assertEqual(1, page.ignored)
        self.assertEqual(2, len(page.examples))
        for example in page.examples:
            self.assertIsNone(docs.compile_example(example, {}, [], self.root))

    def test_snippet_error_points_to_markdown_line(self):
        page = self.write("README.md", "# Intro\n\n```rust\nlet n: u8 = true;\n```")
        error = docs.compile_example(page.examples[0], {}, [], self.root)
        self.assertIn("README.md:4:", error)
        self.assertIn("E0308", error)


LIST = """\
Containers:
  Name   Caps
  ────   ────
  wav    DM

Video codecs:
  Codec   Backend   Caps   HW   Prio
  ─────   ───────   ────   ──   ────
  video   hw        DE     ✓    5
          software  D.     .    100
  onlyhw  hw        DE     ✓    5

Audio codecs:
  audio   dec       D.     .    100
          enc       .E     .    100
"""

TABLE = """\
| Container | Demux | Mux | Seek |
|-----------|-------|-----|------|
| WAV <!-- support: wav --> | ✅ | ✅ | — |

| Codec | Decode | Encode |
|-------|--------|--------|
| Group <!-- support: video:D audio --> | ✅ | 🟡 |
| Video <!-- support: video E=oxideav_video::Encoder --> | ✅ | ✅ *direct* |
| Planned <!-- support: stub --> | — | — |
"""


class CapabilitiesTest(unittest.TestCase):
    def setUp(self):
        self.registry = docs.parse_registry(LIST)

    def test_software_only_and_partial_direct_support(self):
        self.assertNotIn("onlyhw", self.registry["codec"])
        errors, probes, count = docs.compare_capabilities(TABLE, self.registry)
        self.assertEqual([], errors)
        self.assertEqual(4, count)
        self.assertEqual([(8, "use oxideav_video::Encoder as _;")], probes)

    def test_detects_drift_and_missing_annotations(self):
        for old, new in [
            ("wav -->", "missing -->"),
            ("✅ | ✅ | —", "✅ | — | —"),
            ("video:D", "video"),
            ("<!-- support: wav -->", ""),
            ("*direct*", ""),
            ("stub --> | —", "stub --> | 🚧"),
            ("🟡", "unknown"),
        ]:
            with self.subTest(new=new):
                errors, _, _ = docs.compare_capabilities(TABLE.replace(old, new), self.registry)
                self.assertTrue(errors)
                self.assertIn("guides/formats.md:", errors[0])

    def test_rendered_rows_with_optional_outer_pipes(self):
        content = TABLE + "Extra | ✅ | —\n"
        errors, _, count = docs.compare_capabilities(content, self.registry)
        self.assertEqual(5, count)
        self.assertIn("Extra needs a support annotation", errors[0])

    def test_empty_or_changed_output_fails(self):
        with self.assertRaises(ValueError):
            docs.parse_registry("")
        with self.assertRaises(ValueError):
            docs.parse_registry(LIST.replace("D.", "XX"))
        self.assertTrue(docs.compare_capabilities("no tables", self.registry)[0])


if __name__ == "__main__":
    unittest.main()
