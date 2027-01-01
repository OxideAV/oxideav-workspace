# oxideav-cli

[![CI](https://github.com/OxideAV/oxideav-workspace/actions/workflows/ci.yml/badge.svg)](https://github.com/OxideAV/oxideav-workspace/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](../../LICENSE)

Command-line frontend for oxideav

Part of the [oxideav](https://github.com/OxideAV/oxideav-workspace) framework — a
pure-Rust media transcoding and streaming stack. Every codec, container, and
filter is implemented from the spec — no C codec libraries linked or wrapped,
no `*-sys` crates. The optional hardware-acceleration crates
(`oxideav-videotoolbox` / `-audiotoolbox` / `-vaapi` / `-vdpau` / `-nvidia` /
`-vulkan-video`) bridge to OS-provided HW engines via `dlsym` (runtime-
loaded, no compile-time link). The pure-Rust decoder of a codec is
tried first; a hardware bridge is only a fallback for codecs the
library does not implement. Pass `--hwaccel` to prefer the hardware
backends, or `--no-hwaccel` to keep them out entirely.

## Usage

Build the `oxideav` binary with `cargo build --locked -p oxideav-cli`
after [checking out the workspace snapshot](../../README.md#build-and-try-the-cli).
The CLI uses the default [registry presets](https://github.com/OxideAV/oxideav-meta#readme).
Use `oxideav list` and `oxideav info <codec>` to check which operations
and backends are available in your build. A standalone crate can expose
additional functionality outside the registry.

| Subcommand | What it does |
|---|---|
| `list` | compiled-in containers (D = demux, M = mux) and codec backends |
| `probe <input> [--decode]` | container, metadata and per-stream layout; `--decode` also decodes every audio / video stream and lists frame counts, the decoded shape and each mid-stream shape change (frame index + pts) |
| `info <codec>` | every backend of a codec: sides, flags, limits, option schemas |
| `remux <in> <out>` | stream copy into another container |
| `transcode <in> <out> [--codec-video X] [--codec-audio Y]` | decode → re-encode per stream |
| `convert <in> [-ops …] <out>` | ImageMagick-style image / media conversion (`oxideav-cli-convert`) |
| `run` / `validate` / `dry-run` | JSON-described pipeline jobs |
| `bench <codec>` | encode / decode throughput per backend |

With or without `-o KEY=VALUE`, `transcode` negotiates the encoder
input format and drains delayed frames at EOF. For H.264 in MP4 it
selects `format=avcc` by default. For example, both commands keep
the input video's timing and include pictures buffered by the decoder.

```sh
oxideav transcode input.mp4 output.avi --codec-video mjpeg -o quality=85
oxideav transcode input.mp4 output.mp4 --codec-video h264
```

When the stream changes shape during decoding, the encoder receives
a `Frame::StreamParams` event. H.264 and MJPEG can adapt to resolution
changes. Muxers receive one audio format at open. If the output audio
format changes or an encoder cannot adapt, the command exits with code 4
and reports both shapes.

Global `--threads N` sets the thread budget of every decoder / encoder
a subcommand builds (`transcode`, `convert`, `run`, `bench`): `0` or
absent = one worker per logical CPU, `1` = serial. Output is identical
at every budget. In a run with a video stream the video codecs get the
whole budget and audio codecs run serial; for `run`, a job's own
`threads` key is used when the flag is absent.

### Codec benchmarks

`oxideav bench` times each backend separately. Decoders share a stream
prepared by the first encoder that accepts the input. Use `--no-hwaccel`
for a software-only comparison. `--duration` is the target in seconds
per backend and side. The final drain counts toward elapsed time.

```sh
oxideav --threads 1 --no-hwaccel bench png --pixel-format rgb24 --width 640 --height 360 --prep-frames 8
oxideav bench flac --sample-rate 44100 --sample-format s16 --channels 1 --side decode --json > flac.json
```

`--json` writes one object containing `system`, `options` and `results`
to stdout. Progress goes to stderr. Each row records the actual dimensions
after alignment, device, frame count, elapsed and media seconds, fps and
realtime ratio. Audio duration uses the decoded sample count and rate.
Check `error` before comparing rows. An unsupported format or unavailable
device leaves the throughput fields null. Use `--prep-frames` to control
memory use, especially with large RGB inputs.

### HLS inputs

An HTTP Live Streaming playlist is an input like a file, on disk or
over `http(s)://`: `probe`, `remux`, `transcode`, `convert` and the
inputs of a `run` job take a Multivariant Playlist or a Media Playlist
and read the presentation it describes
([`oxideav-hls`](https://github.com/OxideAV/oxideav-hls#readme)). A
playlist is recognised by its content (`#EXTM3U`) as well as by the
`.m3u8` extension.

```sh
oxideav probe https://example.com/live/master.m3u8
#   Format: hls
#   Duration: 00:10:00.00
#     Stream #0 [Video]  codec=h264  ...  video 1920x1080  [Yuv420P]
#     Stream #1 [Audio]  codec=aac  ...  audio 2ch @ 48000 Hz
oxideav remux https://example.com/vod/master.m3u8 episode.mkv   # packets copied
oxideav transcode ladder/master.m3u8 out.mp4 --codec-video h264
oxideav probe ladder/master.m3u8 --hls-max-bandwidth 2500000
oxideav transcode ladder/master.m3u8 captions.srt --hls-subtitle-language de-CH,en
oxideplay --hls-max-resolution 1280x720 --hls-audio-language ja,en ladder/master.m3u8
```

Both tools accept the following input preferences for HLS, including inputs
opened by jobs. Selection stays fixed during playback or conversion.

| Option | Effect |
| --- | --- |
| `--hls-max-resolution WIDTHxHEIGHT` | Prefer variants that fit both dimensions. Unknown sizes qualify. |
| `--hls-max-bandwidth BPS` | Prefer a peak bitrate at or below this value in bits per second. Applied after resolution. |
| `--hls-variant INDEX` | Prefer a zero-based playlist entry. Replaces the two limits. A missing or unplayable entry falls back to automatic selection. |
| `--hls-audio-language TAG[,TAG…]` | Try each language in order, preferring an exact tag then its primary language. Can be repeated. |
| `--hls-honor-start` | Begin a completed presentation at the segment containing its `EXT-X-START` offset. |

Each limit applies only when at least one remaining variant fits it.

For captions, `oxideav` accepts a WebVTT media playlist directly. Use
`--hls-subtitle-language TAG[,TAG…]` on a multivariant playlist to include
one WebVTT track. Tags follow the audio language rules above. Without this
option, separate subtitle playlists are left alone. Use `transcode` with
`.vtt` or `.srt` to extract the selected track. Builds without the
`convert` feature need `--codec-subtitle subrip` for SRT output.
`oxideplay` does not render captions.

- Segments can be fragmented MP4, MPEG-2 transport streams, packed
  audio or WebVTT. `AES-128` segments are decrypted (the key is fetched once).
  `SAMPLE-AES` and other key formats are reported as unsupported.
- By default, the variant with the highest `BANDWIDTH`
  whose `CODECS` all have a decoder in this build is read, with its
  default audio rendition. Variants nothing here can decode are never
  fetched.
- Over HTTP every playlist, key and segment is one plain `GET` (with a
  `Range` field for `EXT-X-BYTERANGE` segments; a server that ignores
  it is fine), so playlist and key endpoints that answer neither `HEAD`
  nor range requests work. Redirects are followed, and the URIs inside
  a redirected playlist are resolved against the place it was found.
- A live playlist has no duration: `probe` prints none, and `remux` /
  `transcode` follow it, reloading on the schedule of RFC 8216 §6.3.4,
  until the playlist ends (`EXT-X-ENDLIST`).

### Images: HEIF / HEIC / AVIF

`.heic` / `.heif` / `.heics` / `.avif` files resolve to the `heif`
container (ISO/IEC 23008-12 via `oxideav-heif`; HEVC and AV1 items
decode through `oxideav-h265` / `oxideav-av1`). Files from Apple
ImageIO, libheif, ImageMagick and the AVIF muxer of the black-box
video tool — grids, alpha, 10/12-bit, 4:0:0–4:4:4, thumbnails,
rotation, image sequences — decode sample-exact with the library and
within each reader's own rounding of that reader's render (matrix in
[`crates/oxideav-tests/README.md`](../oxideav-tests/README.md#heif--heic--avif-through-the-cli-r463)).

```sh
# Layout: brands, primary item, the still stream + any image-sequence track
oxideav probe photo.heic
#   Format: heif
#   Metadata:
#       major_brand       : heic
#       compatible_brands : mif1,MiPr,miaf,MiHB,heic
#       primary_item_id   : 5
#       primary_item_type : grid
#     Stream #0 [Video]  codec=heif  ...  video 4032x3024  [Yuv420P]

# HEIC / AVIF → PNG (alpha, grayscale, >8-bit and Apple grids included);
# the PNG is sample-exact with the library decode after the pipeline's
# pixel-format step, in the lossless-narrowest layout the source needs:
# RGB (not RGBA) for opaque sources, RGBA when an alpha item is present,
# 16-bit PNG for 10/12-bit sources unless `-depth 8`. Netpbm targets
# pick their family from the extension (.ppm colour / .pgm grey / .pbm
# bilevel / .pam any layout).
oxideav convert photo.heic photo.png
oxideav convert photo.heic -depth 8 photo8.png
oxideav convert photo.heic -resize 1024x768 photo.jpg

# Same through an explicit JSON job (name the layout `convert` picks)
oxideav run --inline '{"photo.png": {"video": [{"convert": "rgb24",
    "input": {"from": "photo.heic"}, "codec": "png"}]}}'

# A sequence may include both a cover still and a timed track.
# Use probe to check the stream indices. A single PNG takes the cover
# and a numbered template writes the pictures of the timed track.
oxideav probe burst.heics
oxideav convert burst.heics cover.png
oxideav convert burst.heics frame_%d.png

# A timed input produces an AV1 track in .avifs (major brand avis)
# and an HEVC track in .heics or .heifs.
oxideav convert input.mp4 burst.avifs
oxideav transcode input.mp4 burst.avifs --codec-video heif

# Still images use HEVC for .heic and AV1 for .avif by default.
oxideav convert photo.png photo.heic
oxideav convert photo.png photo.avif
oxideav transcode photo.png photo.avif --codec-video heif
oxideav run --inline '{"photo.avif":{"video":[{"from":"photo.png","codec":"heif","codec_params":{"codec":"av1"}}]}}'

# Encoder options (`oxideav info heif` lists them): `convert` takes
# repeatable --opt KEY=VALUE (validated against the encoder's declared
# schema); `transcode` takes --codec-option / -o KEY=VALUE
oxideav convert photo.png --opt qp=20 --opt grid=512 photo.heic
oxideav transcode photo.png photo.heic --codec-video heif \
    -o qp=20 -o grid=512 -o thumbnail=320
oxideav transcode photo.png photo.avif --codec-video heif \
    -o codec=av1 -o quality=80 -o speed=balanced
```

#### `heif` encoder options

| option | values | default | meaning |
|---|---|---|---|
| `codec` | `hevc` / `h265` / `av1` | `hevc` (`convert` and `transcode` infer `av1` for AVIF stills) | coded item codec: HEVC → `heic` brand, AV1 → `avif` brand |
| `mode` | `intra` / `pcm` | `intra` | HEVC: CABAC intra at `qp`, or PCM (lossless). AV1: `pcm` = lossless |
| `qp` | `0..=51` | `26` | HEVC intra quantiser (lower = better) |
| `quality` | `0..=100` | `60` | AV1 quality for `mode=intra` (`100` = lossless) |
| `speed` | `fast` / `balanced` / `thorough` | `fast` | AV1 search effort |
| `rd` | `0..=2` | encoder's still default | HEVC intra mode-decision effort — refused today ("requires the ctb option", which the `heif` encoder does not expose) |
| `tiles` | `CxR`, e.g. `2x2` | none | HEVC tile layout (columns × rows, 1..=8 each, more than one tile) — refused today, same cause as `rd` |
| `grid` | pixels (`0` = single item) | `0` | tile the picture into a `grid` item of this tile size (MIAF 64-px floor; Apple uses 512) |
| `thumbnail` | pixels (`0` = none) | `0` | add a `thmb` item whose largest side is this many pixels |
| `range` | `full` / `limited` | `full` | sample range signalled in `nclx` (and the HEVC VUI) |

Alpha, grayscale, 8/10/12/16-bit RGB and 4:2:0 / 4:4:4 planar inputs
are all accepted; RGB sources are coded as 4:2:0 YCbCr (AV1: 4:4:4),
so even `mode=pcm` / `quality=100` keep the chroma-subsampling
residue (~1/255 mean on the test signal) — there is no identity /
4:4:4 HEVC option yet. The item's `colr` is `nclx` full-range BT.601
(sRGB) unless `range=limited`. `convert` forwards encoder options
through `--opt KEY=VALUE` (validated at plan time against the
encoder's declared schema; an unknown key is a typed error listing
the known ones); `transcode … --codec-option` and a `run` job
(`"codec_params"`) are the other two channels.

Decoded planes of full-range 8-bit files are labelled `YuvJ420P` /
`YuvJ444P`; identity-matrix (GBR) items — libheif `-L` lossless files
— are labelled `Gbrp8` / `Gbrap8` / `Gbrp10Le`; and every frame
carries the file's range and H.273 triple as a `ColorSignal` record,
which the pixel-format step honours, so alpha, >8-bit and odd-sized
4:2:0 / 4:2:2 pictures all render exactly as the third-party readers
do (the round-462 decode-side gaps are closed; the matrix fails on
any of them now).

### Exit codes

Commands exit with `0` on success. Errors include an
`oxideav: <error>` diagnostic on stderr.

`transcode`, `remux`, `run` and the pipeline and frame writer in
`convert` check input/output aliases and stage file outputs in the
destination directory. A `run` job finishes all processing and writes
every trailer before replacing any destination. A processing failure
leaves existing files untouched. Each final rename is atomic, so a
failure during a later rename can leave earlier files in place.

| code | meaning |
|---|---|
| `0` | success |
| `1` | any other failure (`Error::Other`, an unexpected end of stream) |
| `2` | command-line usage error |
| `3` | invalid or truncated input data; a refused option value (`Error::InvalidData`) |
| `4` | unsupported feature or refused option (`Error::Unsupported`) |
| `5` | no container matched — unknown output extension or unprobeable input (`Error::FormatNotFound`) |
| `6` | no such codec / no usable backend (`Error::CodecNotFound`) |
| `7` | a decoder limit or pool cap fired (`Error::ResourceExhausted`) |
| `8` | input not found |
| `9` | permission denied on an input or output |
| `10` | any other I/O failure |

Whether a refused encoder option is `3` or `4` follows the codec
crate's own classification (an out-of-range enum is invalid data; a
layout the encoder cannot honour is unsupported).
`crates/oxideav-cli/tests/heif_failures.rs` pins the table on the
built binary; `tests/heif_hostile.rs` drives the heif fuzz corpus plus
truncated / bit-flipped producer files through `probe` and `convert`
and requires a typed exit (never a panic, abort or hang) for each.

## License

MIT — see [LICENSE](https://github.com/OxideAV/oxideav-workspace/blob/master/LICENSE).
