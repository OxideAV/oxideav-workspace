# Media operations and jobs

[OxideAV workspace](../README.md)

## Pixel formats + conversion

The `oxideav-pixfmt` crate is the shared conversion layer for video
codecs. The `PixelFormat` enum covers ~30 first-tier formats (ffmpeg
equivalent names in parentheses):

- RGB family: `Rgb24`, `Bgr24`, `Rgba`, `Bgra`, `Argb`, `Abgr`, plus
  16-bit-per-channel `Rgb48Le` / `Rgba64Le`.
- YUV planar: `Yuv420P` / `Yuv422P` / `Yuv444P` at 8 / 10 / 12-bit,
  plus JPEG-full-range variants (`YuvJ420P`, `YuvJ422P`, `YuvJ444P`).
- YUV semi-planar: `Nv12`, `Nv21`. YUV packed: `Yuyv422`, `Uyvy422`.
- Grayscale: `Gray8`, `Gray10Le`, `Gray12Le`, `Gray16Le`.
- Alpha-bearing: `Ya8`, `Yuva420P`.
- Palette: `Pal8`. 1-bit: `MonoBlack`, `MonoWhite`.

Pass the source format and dimensions alongside the frame. For example,
`let src_info = oxideav_pixfmt::FrameInfo::new(src_format, width, height);`
describes the input to
`oxideav_pixfmt::convert(src, src_info, dst_format, &opts)`, where `opts`
is a `ConvertOptions` value. The converter handles
the live conversion matrix (RGB all-to-all swizzles, YUV↔RGB under
BT.601 / BT.709 × limited / full range, NV12/NV21 ↔ Yuv420P, Gray ↔
RGB, Rgb48 ↔ Rgb24, Pal8 ↔ RGB with optional dither). Palette
generation via `generate_palette()` offers MedianCut and Uniform
strategies. Dither options: None, 8×8 ordered Bayer, Floyd-Steinberg.

Codecs declare `accepted_pixel_formats` on their `CodecCapabilities`;
the job graph (below) auto-inserts conversion when the upstream
format doesn't match.

## JSON job graph

The JSON job graph (executed by `oxideav-pipeline` via `oxideav run`;
the former `oxideav-job` crate was folded into the pipeline) is a
declarative way to describe multi-output transcode pipelines. A job is a JSON object: keys are output
filenames (or reserved sinks like `@null` / `@display`), values
describe tracks grouped by `audio` / `video` / `subtitle` / `all`,
and each track carries a recursive input tree of source refs and
filter / convert nodes.

After the [first run](../README.md#build-and-try-the-cli), save this as
`job.json`. It reads the generated input and writes a PNG plus a JPEG.
Use one input discriminator per node. A conversion wraps a nested source.

```json
{
  "threads": 2,
  "@in": {"all": [{"from": "input.png"}]},
  "out.png": {"video": [{"convert": "rgba", "input": {"from": "@in"}, "codec": "png"}]},
  "preview.jpg": {"video": [{"from": "@in", "codec": "mjpeg", "codec_params": {"quality": 85}}]}
}
```

```sh
oxideav validate job.json
oxideav dry-run job.json
oxideav --no-hwaccel run job.json
```

The plan for the PNG should show decoding, pixel conversion and encoding.
The CLI stages file outputs until all tracks finish. Each completed file
is renamed independently, so an error during the final renames can leave
earlier completed files in place.

The executor has two modes: **serial** (`threads == 1`) runs one
packet at a time; **pipelined** (`threads ≥ 2`, default when
`available_parallelism()` ≥ 2) spawns one worker thread per stage
per track connected by bounded channels. Sink overrides must be `Send`. Both modes produce byte-identical output for deterministic
jobs.

`Decoder` / `Encoder` trait hook: `set_execution_context(&ExecutionContext)`
(default no-op) lets codecs opt into slice- / GOP-parallel work later
without trait churn.

Explicit pixel-format conversion nodes (`{"convert": "yuv420p",
"input": ...}`) fit anywhere in the input tree; the resolver also
auto-inserts a `PixConvert` stage between Decode and Encode when a
codec's `accepted_pixel_formats` list excludes the upstream format.

## Input sources

The source layer decouples I/O from container parsing. Container
demuxers receive an already-opened `Box<dyn ReadSeek>` and never touch
the filesystem directly. The `SourceRegistry` resolves URIs to readers:

| Scheme | Driver | Shape | Notes |
|--------|--------|-------|-------|
| bare path / `file://` | built-in | bytes | `std::fs::File` |
| `http://` / `https://` | `oxideav-http` (opt-in) | bytes | `ureq` + `rustls`, Range-request seeking |
| `rtmp://` | `oxideav-rtmp` (opt-in) | packets | Listener accepts one publisher; FLV-shaped tags → `Packet` (time_base 1/1000); skips the demux layer (executor branches via `SourceOutput::Packets`) |
| `generate://...` | `oxideav-generator` (opt-in) | frames | Synthetic audio / image / video; emits decoded `Frame`s directly (executor branches via `SourceOutput::Frames`) |

The HTTP and RTMP drivers are off by default in the library (`http` /
`rtmp` cargo features) and on by default in `oxideav-cli`. `oxideplay`
keeps `http` on; RTMP isn't player-relevant.

Plain `oxideplay` playback shares one open input between track selection,
media controls and the playback engine. For seekable byte inputs,
`--buffer-mib` sets the prefetch window (64 MiB by default, capped at
the file size). Use `--buffer-mib 0` for direct reads. The dry run uses
at most 1 MiB of read-ahead. HLS segment prefetch has its own switch.

```
$ oxideav probe https://download.blender.org/peach/bigbuckbunny_movies/BigBuckBunny_320x180.mp4
Input: https://download.blender.org/peach/bigbuckbunny_movies/BigBuckBunny_320x180.mp4
Format: mp4
Duration: 00:09:56.46
  Stream #0 [Video]  codec=h264  video 320x180
  Stream #1 [Audio]  codec=aac  audio 2ch @ 48000 Hz
```

## Playback

Choose video and audio outputs independently. Run `oxideplay --vo help`
and `oxideplay --ao help` to see what the build includes. The desktop
build supports winit and SDL2 video, plus system audio and SDL2 audio.
SDL2 loads at runtime.

```sh
cargo run -p oxideplay -- /path/to/file.mkv
cargo run -p oxideplay -- https://example.com/video.mp4
cargo run -p oxideplay -- --subtitles movie.vtt --subtitle-delay -150 movie.mp4
```

Use `oxideplay --dry-run movie.mkv` to list stream numbers and language
tags. For instance, `oxideplay --audio-stream 2 --video-stream 0 movie.mkv`
plays streams 2 and 0. Numbers refer to the whole file. Alternatively,
`--audio-language jpn` chooses the first decodable audio track tagged
`jpn`. Tags match exactly apart from letter case. A missing or undecodable
selection stops playback with an error. Add `--dry-run` to check the
selection without opening an output device.

Press `Space` to pause, `q` to quit, left or right to seek 10 seconds,
up or down to seek one minute, and Page Up or Page Down to seek ten
minutes. Use `*` and `/` to adjust volume.

### Native audio devices

Run `oxideplay --list-audio-devices` or `--list-audio-devices=json` to
find an output ID. For example, `oxideplay --audio-device alsa:default
--audio-buffer-ms 5 track.wav` requests 221 frames at 44.1 kHz or 240
at 48 kHz. Use `--audio-buffer-frames 256` to request a fixed frame
count instead. These options select native system audio. The driver
may adjust the buffer size, and total playback latency also depends
on the device and the player queue.

### 3D models

Open a local model with `oxideplay cube.stl`. Use `--renderer` to pick
the initial renderer. `auto` prefers GPU rasterisation when available.
The winit window can use `gpu` or `gpu-pathtrace` with the `viewer-gpu`
feature. Both winit and SDL2 can use `scanline`, `raycast` or `pathtrace`
for CPU rendering.

`oxideplay --vo sdl2 --renderer scanline cube.stl` starts in the CPU
rasteriser. Press `B` to cycle through the available renderers, `H` to
toggle the overlay, `R` to reset the camera and `Q` to quit.

### Subtitles and window controls

`--subtitles` selects winit and loads a local SRT, WebVTT, ASS/SSA,
TTML or SAMI file. The player displays plain text with line breaks.
It ignores styling and positioning. Glyph coverage depends on the
bundled fonts. A positive `--subtitle-delay` in milliseconds shows
text later. The example above shows it 150 ms earlier.

Press `C` or click **CC** to hide or restore subtitles. Press `G` to
show them 100 ms earlier or `H` to show them 100 ms later, even while
paused. `R` restores the starting delay. The window briefly shows the
new offset after each change.

Press `F` for fullscreen. Moving the mouse reveals the seek bar, volume and
playback controls. The controls stay visible while paused.

## CLI

`oxideav` command-line verbs: `list`, `probe`, `remux`, `transcode`,
`run`, `validate`, `dry-run`, `convert`. Inputs can be local paths or
HTTP(S) URLs.

```
$ oxideav list                           # print registered codecs + containers
$ oxideav probe song.flac
$ oxideav probe --json --count-packets movie.mkv
$ oxideav probe --json --show-packets --max-packets 25 live.m3u8
$ oxideav probe --json --decode --threads 2 movie.mp4
$ oxideav transcode song.flac song.wav
$ oxideav remux input.ogg output.mkv
$ oxideav probe https://example.com/video.mp4

# JSON job graph
$ oxideav run job.json
$ oxideav run - < job.json
$ oxideav run --inline '{"out.mkv":{"audio":[{"from":"in.mp3"}]}}'
$ oxideav run --threads 4 job.json        # override thread budget
$ oxideav validate job.json               # check without running
$ oxideav dry-run job.json                # print the resolved DAG

# ImageMagick-style convert (chains filters; accepts generator shorthands)
$ oxideav convert in.png -resize 800x600 out.jpg
$ oxideav convert "xc:red" red.png                      # solid colour
$ oxideav convert "label:Hello world" greeting.png      # text → image
$ oxideav convert "gradient:red-blue" gradient.png

# PDF input + page selectors + Scene-aware fan-out (printf template)
$ oxideav convert -density 300 in.pdf -background white \
                  -alpha remove -alpha off page-%03d.png
$ oxideav convert in.pdf[0] cover.png                   # single-page extraction
$ oxideav convert in.pdf[2-5] excerpt.pdf               # page-range slice (vector preserved)
$ oxideav convert in.pdf      page-%d.svg               # one SVG per page

# 3D scene conversion via oxideav_meta::populate_mesh3d_registry
$ oxideav convert in.obj  out.gltf                      # OBJ → glTF
$ oxideav convert cube.stl cube.obj                     # STL → OBJ
$ oxideav convert scene.gltf scene.glb                  # JSON glTF → binary .glb

# Throughput bench across HW + SW backends (1080p default; --all walks every codec)
$ oxideav bench h264 --duration 3
$ oxideav bench --all --width 1280 --height 720 --side encode
```

### HLS playback and conversion

`oxideav` and `oxideplay` normally fetch one segment ahead per track.
Use `--hls-read-ahead 0` for on-demand reads or choose up to 32 segments.
Plain `probe` and `oxideplay --dry-run` skip prefetch. With
`probe --max-packets`, prefetch is off unless you request it explicitly. For a live playlist,
`--hls-live-timeout 15` gives up after 15 seconds without an update.
The default is 60 seconds.

### Inspect a file or playlist

`probe --json` prints one document with the format, ordered metadata,
attached picture descriptions and streams. Unknown values are `null`.
The container duration is in microseconds. Each stream has a rational
`time_base` in seconds per tick for its timestamps and duration.

- `--select-stream 2` restricts stream headers, packet listings, counts
  and decoding to stream 2. Repeat the flag or list numbers with commas.
  The file metadata, original packet indices and input-wide packet limit
  stay the same. Unknown stream numbers fail before output starts.
- `--count-packets` reads to the end and reports packet count, flagged
  keyframes and payload bytes per stream. It can run without a decoder.
- `--show-packets` lists individual packets in demux order and includes
  counts. In JSON the top-level `packets` array is streamed first. Each
  entry has its own `time_base`, `pts`, `dts` and `duration` in ticks,
  a zero-based index, stream index, flags and payload size. No payload
  bytes are printed. Pair it with `--max-packets` for a live feed.
- `--show-packets --show-nals` inspects H.264, HEVC and VVC without
  decoding. In each packet's `nal_units` array, `offset` points to the
  NAL header within the packet and `size_bytes` excludes the prefix.
  For SEI messages, `rbsp_offset` counts from the unescaped data after
  the NAL header and `size_bytes` counts payload bytes. The probe uses
  the stream's configured length width or scans for Annex B start codes.
  It reports framing errors inline and does not join split units across
  packet boundaries. Other codecs omit `nal_units`.
- `--show-packets --keyframes-only` lists packets marked as keyframes.
  The counts and decoder still see all selected packets.
- `--max-packets 100` counts up to 100 packets across all streams.
  Combine it with `--decode` to drain decoded frames for that prefix.
  In JSON, `scan.packets_read` is the total scanned. `scan.stop_reason`
  is `limit`, `eof` or `demux_error`. At the limit the probe makes no
  extra read to test for EOF, even if the last packet ends the file.
- `--decode` reports the decoded frame count, first output format and
  format changes for each audio and video stream. A change includes
  the zero-based frame index, PTS in ticks when known and new shape.
- Combining both flags scans once. Check `demux_error` and each
  `streams[].decoded.error` before treating counts as complete.

For raw Annex B video, use `.hevc`, `.h265` or `.265` for HEVC and
`.vvc`, `.h266` or `.266` for VVC. The readers buffer one access unit
at a time. Duration and frame rate can be unknown. Pass
`--decoder-option INDEX:KEY=VALUE` with `probe --decode` to override a
setting for one stream. Repeat the option for additional settings.

```sh
oxideav transcode input.y4m output.vvc --codec-video h266
oxideav probe --json --decode --decoder-option 0:output_layer_set=1 layers.vvc
oxideav remux input.vvc copy.266
oxideav remux hevc-video-only.mp4 video.hevc
```

### Diagnostics

These global flags help diagnose startup and codec issues.

- `--debug` enables debug log output to stderr through the `log` facade.
  Every crate that emits `log::debug!` flows through here.
- `--no-hwaccel` skips hardware codec registration and driver probes
  for software-only jobs in both binaries. `oxideav list` and
  `oxideav info` always show the full backend inventory.
- `--debug-output FILE` redirects debug log output to a file instead of
  stderr (implies `--debug`; stderr stays clean).

`oxideplay --job <file>` runs a job where `@display` / `@out` binds
to the SDL2 player sink; other outputs (file paths) write to disk in
the same run.
