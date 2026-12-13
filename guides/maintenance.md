# Maintaining public documentation

The [public documentation workflow](../.github/workflows/docs.yml) checks the
workspace and its public siblings at the revisions in `crates.lock`. The
reference checkouts `docs/` and `opendocs/` are optional. Refer to files
there with inline code paths so readers without those checkouts can
identify the reference.

## Running the checks

Use the stable Rust toolchain and Python 3.10 or later. The optional
documentation checker uses the `markdown-it-py` parser. From a fresh
workspace, run

```sh
./scripts/update-crates.sh --locked
python3 -m venv /tmp/oxideav-docs-venv
. /tmp/oxideav-docs-venv/bin/activate
python3 -m pip install 'markdown-it-py>=4,<5'
python3 -B -m unittest discover -s scripts -p test_check_docs.py
CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=4 python3 -B scripts/check_docs.py
```

When editing local siblings, skip the checkout command. The checks read
your working tree. Use `--only links`, `--only examples` or `--only formats`
for a narrower run. Cargo uses `--locked`. After the dependencies are
cached you can also set `CARGO_NET_OFFLINE=true`.

## Local links

The checker reads the workspace Markdown files, guides, and top-level
Markdown in each crate except generated changelogs. It checks relative
links and images, including reference-style links, and common GitHub
heading fragments and explicit HTML anchors. External URLs are skipped.
Use a relative path within a repository or an absolute public URL for a
different repository. The [main CI workflow](../.github/workflows/ci.yml)
checks rustdoc links separately.

## Rust examples

Use `rust` or `rust,no_run` fences in the workspace docs, guides and crate
`README.md`, `ENGINEERING.md` and `BENCHMARKS.md` files. The checker also
accepts `no_run`. Historical investigation notes may contain patches or
partial expressions and only participate in link checks. Use `text` for
pseudocode. The checker counts explicitly ignored examples (`ignore` or
`rust,ignore`) separately.

Each example is type-checked independently against workspace libraries with
unified features, including `oxideav-dvd/mkv-output` for the DVD example.
The checker uses Cargo's reported library artifacts and invokes `rustc`
with Rust 2024 and metadata-only output. Examples never run. File reads
and calls to services inside an example need no runtime fixtures. This
check cannot confirm runtime output or that a particular published
version and feature selection suffice.

Supply a complete `fn main()` or write statements. The checker wraps
statements in a function returning `Result<(), Box<dyn std::error::Error>>`
and accepts a trailing `Ok::<(), ErrorType>(())` to set a different error
type. It recognizes rustdoc's `# ` setup lines and `##` escapes. Diagnostics
point back to the source Markdown.

## Format tables

The [format guide](formats.md) summarizes software support. The checker
runs `oxideav --no-hwaccel list` with the default CLI features, combines
separate decoder and encoder registrations, and skips hardware backends.
It compares the Demux/Mux and Decode/Encode columns. A check mark,
colored circle or construction sign indicates some support, and an em
dash indicates none. Percentages, seek behavior, performance, hardware
support and conformance still require manual review.

Add a `support` comment inside the first cell of each format row. Find the
registry IDs with `cargo run --locked -p oxideav-cli -- --no-hwaccel list`.

- `<!-- support: mp3 -->` checks the matching container or codec ID.
- `<!-- support: dirac:D vc2 -->` checks a group. Each ID must match the
  row unless a suffix specifies its own directions. Here `dirac` only
  decodes. The union of directions must still match the row. Use `D` for
  demux or decode, `M` for mux and `E` for encode.
- `<!-- support: cinepak E=oxideav_cinepak::CinepakEncoder -->` checks the
  registered decoder and a public standalone encoder. Mark the encoder
  cell `✅ *direct*`. A row may use API paths for both directions.
  Each path must compile as an import. Append `()` for an associated
  function whose name should resolve as a value. The probe checks symbol
  availability. Functional coverage belongs in codec tests.
- `<!-- support: stub -->` is reserved for rows with no support in either
  direction. Explain the missing implementation in the row.

When changing a sibling README, commit and push that repository's files
before refreshing the workspace snapshot.
