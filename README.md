# oxideav

[![Donate](https://img.shields.io/badge/Donate-Stripe-635BFF?logo=stripe&logoColor=white)](https://donate.stripe.com/7sY8wPcnS9dO2Dqgvg4gg01)

OxideAV is a Rust framework for reading, transforming, playing and writing media.
Use the `oxideav` command for file conversions or embed individual codecs in a
Rust application. The software codecs are written in Rust. Optional backends
use the operating system’s hardware acceleration APIs.

## Download the converter and player

[Workspace releases](https://github.com/OxideAV/oxideav-workspace/releases)
bundle `oxideav` and `oxideplay` together. Extract the archive for your
machine, then run `oxideav convert photo.png photo.jpg` or `oxideplay song.flac`.
Older releases have fewer targets. The current release workflow builds these packages.

| Archive suffix | Use it for |
| --- | --- |
| `linux-x86_64-fullrust`, `linux-arm64-fullrust` | Static Linux binaries with no shared libraries, terminal video and OSS audio |
| `linux-x86_64` | Linux desktop with windowed video, system audio and optional hardware acceleration |
| `windows-x86_64`, `windows-arm64` | Native Windows on AMD64 or ARM64 |
| `macos-universal` | A single download for Intel and Apple silicon |

The fullrust builds use software codecs and omit HTTP, Blu-ray and
desktop drivers. For silent terminal playback use
`oxideplay --vo ansi --ao none movie.mp4`. Sound requires an OSS
`/dev/dsp` device. For a headless decoding check, run
`oxideplay --vo hash --ao hash movie.mp4`.

To preview the packages, run [Release](https://github.com/OxideAV/oxideav-workspace/actions/workflows/release.yml)
with the tag field blank and download the artifacts from that run. See
[the release procedure](guides/maintenance.md#workspace-binaries) for publishing.

## Build and try the CLI

Install Git, Bash, Python 3.9 or newer and a Rust toolchain with Cargo
(Rust 1.95 or newer). Run these commands in Bash, including Git Bash on
Windows. The checkout script fetches the public sibling crates. Cargo then
builds the CLI and desktop player with their default codec registry.

```sh
git clone https://github.com/OxideAV/oxideav-workspace.git
cd oxideav-workspace
./scripts/update-crates.sh --locked
cargo build --locked -p oxideav-cli -p oxideplay
./target/debug/oxideav --no-hwaccel convert xc:red -resize '64x48!' input.png
./target/debug/oxideav probe input.png
```

The last command should report a 64 × 48 PNG. Try `oxideav list` to see
registered codecs and containers, or `oxideav info wavpack` for the available
backends of one codec. The examples below assume `target/debug` is on
your `PATH`.

**Before contributing, read the [clean-room policy](#workspace-policy-clean-room-no-external-code).**
Only the CLI, player and integration harness live in this repository.
The facade, registry and format crates each have their own Git history.

## Where to go next

| Goal | Guide |
| --- | --- |
| Convert, inspect or remux a file | [CLI options and examples](crates/oxideav-cli/README.md) |
| Run a job with several outputs | [JSON jobs and input sources](guides/usage.md#json-job-graph) |
| Use a codec from Rust | [Direct G.711 example](guides/architecture.md#using-a-codec-directly-no-containers-no-pipeline) or [facade setup](https://github.com/OxideAV/oxideav#readme) |
| Choose a subset of codecs | [Registry features and exclusions](https://github.com/OxideAV/oxideav-meta#readme) |
| Check format coverage | [Container, codec and hardware support](guides/formats.md) |
| Work with images | [Image API and feature boundaries](IMAGE_CRATE_API.md) |
| Play media or inspect a scene | [oxideplay](crates/oxideplay/README.md) |
| Navigate the code | [Workspace layout and core types](guides/architecture.md) |
| Check examples, links and format support | [Maintaining public documentation](guides/maintenance.md) |
| Work with a licensed Windows codec | [VfW adapter and debugger](guides/windows-codecs.md) |

Most image crates provide standalone pixel APIs with default features
disabled. HEIF and AVIF keep the container model and inspection functions
in that configuration. Enable `registry` for pixel decoding and encoding.
JPEG XL supports both lossless Modular and lossy VarDCT encoding.

## Work with the repositories

`crates.lock` pins each sibling commit. `Cargo.lock` records Cargo's
dependency resolution. CI and releases use both. A locked checkout
fetches missing siblings at detached commits, verifies existing
checkouts and stops on changes or mismatched commits. It needs no
access to the separate reference repositories. Start a branch inside a
sibling before editing a detached checkout.

For development at the current branch tips, use a fresh workspace with
the GitHub CLI (`gh auth login`) and `jq`. Run `./scripts/update-crates.sh`
without flags to clone and fast-forward the repositories you can access.
Use `-n` to preview. The scheduled integration job also checks current tips.

After committing and pushing the sibling changes, refresh the snapshot
from a complete set of clean checkouts and verify the pair of lockfiles.

```sh
./scripts/update-crates.sh --record
cargo check --workspace --all-targets
./scripts/update-crates.sh --locked
cargo clippy --locked --workspace --all-targets --no-deps --keep-going -- -D warnings
cargo test --locked -p oxideav -p oxideav-meta -p oxideav-cli -p oxideplay -p oxideav-tests
```

Commit both lockfiles with the workspace integration changes. Run
`git -C crates/oxideav-pipeline status`, for example, to inspect a
sibling separately. The parent Git repository ignores these checkouts.

Run `./scripts/check-ci.sh --failing-only` with an authenticated GitHub
CLI to list failing, pending and unchecked default branches. The summary
excludes Release-plz jobs. Check the release PR and publication workflow
separately before relying on a new crate version.

Run `cargo test --locked -p oxideav-cli --test media_seek` to check seeking
and packet timestamps on generated files. For independent comparisons,
install FFmpeg 6 or newer with libx264 and libopus, and make
`ffprobe` available. Build the CLI with `cargo build --locked -p oxideav-cli`,
then run `python3 scripts/check_media.py target/debug/oxideav` to check
timing, decoded pixels, surround channel order and output safety.

The optional `docs/` checkout contains acquired specifications and
fixtures. Cite editions and sections when referencing them. Most of this
material cannot be redistributed. Keep it out of public commits and
release archives. Public references have their own
[opendocs repository](https://github.com/OxideAV/opendocs).

Run `python3 scripts/check_corpus.py --strict` with the reference fixtures
and FFmpeg installed. Use `-p oxideav-flac` to select one crate. Without
`--strict`, the runner reports missing corpus directories as skips.
Missing files in a staged directory and failed comparisons still fail the run.
The full run currently fails the two EVC reference sets. See the
[EVC conformance results](https://github.com/OxideAV/oxideav-evc#isoiec-23094-4-conformance).

## Workspace policy: clean-room, no external code

This is the **strict and universal rule** every contributor and every automated agent must follow. It is not a list of named libraries — it is a categorical prohibition:

> **No external library source code may be consulted, quoted, paraphrased, or used as a cross-check oracle while implementing any codec, container, protocol, or filter in this workspace.**

The rule applies to **every** external implementation, not a specific blocklist. That includes (but is in no way limited to): `ffmpeg` / `libav*`, `x264`, `x265`, `libvpx`, `libaom`, `dav1d`, `SVT-AV1`, `libvorbis`, `libopus`, `libspeex`, `fdk-aac`, `LAME`, `libjxl`, `jxlatte`, `jxl-rs`, `FUIF`, `brunsli`, `OpenJPEG`, `OpenJPH`, `Kakadu`, `schroedinger`, `xeve` / `xevd`, `VTM`, `JM`, `mp4v2`, every reference implementation distributed alongside a spec, and every third-party Rust crate that wraps or implements the same format (`lewton`, `claxon`, `image`'s codec submodules, `png`, `jpeg-decoder`, anything else of similar shape).

**"Cross-checking" counts.** Reading an external implementation "just to verify a table value" or "just to see how they handle this edge case" still contaminates the code. If you couldn't have written it without that reference, the resulting code is no longer clean-room.

**Allowed references:**
- Spec PDFs (ISO, ITU, ATSC, ETSI, RFC, IETF drafts, Annex documents)
- Clean-room behavioural-trace docs commissioned for this project (these are explicitly source-quote-free; the strict-isolation cleanroom workspace pattern at `docs/video/msmpeg4/`, `docs/video/magicyuv/`, `docs/audio/tta-cleanroom/` is the bar — Specifier role never reads the reference implementation source. Earlier behavioural-trace doc-only formats were retired 2026-05-06 under fruits-of-poisonous-tree)
- Reverse-engineered docs derived from disassembly of binary codecs whose source is unavailable (see `docs/video/msmpeg4/spec/01..13`)
- Public test corpora (raw fixture files: `.jxl`, `.j2k`, `.opus`, `.flac` etc.)

**Allowed validators (black-box only):** Decoder/encoder binaries — `ffmpeg`, `cjxl` / `djxl`, `ojph_compress` / `ojph_expand`, `opusdec`, etc. — may be invoked as opaque processes for output comparison. Feed input, compare output bytes. Their **source** stays off-limits.

**What to do when stuck:** If the spec PDF is ambiguous and no clean-room trace doc covers your case, the right move is to **ask the docs collaborator to commission a behavioural-trace writeup**, not to peek at the reference implementation. Park the work and document the gap.

This policy exists for legal and provenance reasons. Violations have to be expunged from history (force-push), not just reverted, because git blame would still tie the contaminated commit to the project.

## License

MIT — see [`LICENSE`](LICENSE). Copyright © 2026 Karpelès Lab Inc.
