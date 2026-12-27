# oxideplay

The [OxideAV player](https://github.com/OxideAV/oxideav-workspace/releases)
decodes media with the same registry as the converter. Run `oxideplay --vo help`
and `oxideplay --ao help` to see which outputs your binary includes.

The desktop build defaults to winit/wgpu video and native system audio.
It can load SDL2 at runtime as an alternative for either output. Building
with `cargo build --locked -p oxideplay` needs no SDL2 development package.

On Linux the separate static fullrust build draws true-color video in
the terminal and sends stereo PCM directly to the OSS device `/dev/dsp`.
Use `--ao none` on machines without OSS, or choose the desktop build
for regular system audio. Set `COLUMNS` and `LINES` to adjust the terminal
image size. Ctrl+C stops playback. Interactive controls and the graphical
overlay belong to the desktop build.

## Usage

```sh
cargo run -p oxideplay -- path/to/file.flac
cargo run -p oxideplay -- --dry-run path/to/file.mp4   # probe & exit
cargo run -p oxideplay -- --no-video path/to/file.mp4  # audio only
cargo run -p oxideplay -- --vo hash --ao hash file.mkv # headless: hash every frame / sample
cargo run -p oxideplay -- --hwaccel file.mp4           # hardware decoders first, for every codec
cargo run -p oxideplay -- --no-hwaccel file.mp4        # pure-Rust decoders only
cargo run -p oxideplay -- --surfaces=off file.mp4      # hardware pictures copied into memory
cargo run -p oxideplay -- https://example.com/live/master.m3u8  # HLS, on disk or over HTTP
```

Plain `oxideplay file` maps the first audio and the first video
stream the registry can decode and nothing else: timecode, chapter,
subtitle and other data tracks are never sent to a decoder, and a
video track without a decoder is skipped with a note while the audio
still plays (`--vo none` / `--ao none` / `--no-video` drop a kind
explicitly). Which decoder gets a stream is described under
[Hardware decoding](#hardware-decoding). `--vo hash --ao hash` opens no device and prints
an FNV-1a digest plus the frame / sample count at exit — the sinks
the playback corpus in `crates/oxideav-tests/corpus/` drives.
A mid-stream shape change (picture size / pixel format, sample rate /
channels) re-plans the output where it takes effect — the renderer
when the first picture of the new shape is presented, the audio
routing / resampler before the first samples of the new rate are
queued; the hash sinks report it as `hash:vo-shape:` /
`hash:ao-shape:` lines.
Decoders run on every logical CPU but one (that core stays with the
window / audio output); `--threads N` sets the budget explicitly
(`1` = serial).

### HLS

An HTTP Live Streaming playlist plays like a file, from disk or over
`http(s)://`, whether it is a Multivariant Playlist or a Media Playlist
([`oxideav-hls`](https://github.com/OxideAV/oxideav-hls#readme)). It
is recognised by its content as well as by the `.m3u8` extension.

- **What is played**: the variant with the highest `BANDWIDTH` whose
  `CODECS` this build can decode, and its default audio rendition
  (interleaved with the video when it is a playlist of its own).
  Segments are fragmented MP4, MPEG-2 transport streams or packed
  audio; `AES-128` is decrypted. The variant does not change during
  playback.
- **Fetching**: one plain `GET` per playlist, key and segment, on a
  thread of its own, one segment ahead of the one being decoded.
  Redirects are followed.
- **Seeking**: by time, as in a file. The demuxer goes to the start of
  the segment holding the target — a key frame — and the steps under
  [Seeking](#seeking) do the rest, so playback resumes at the target
  and not at the segment boundary.
- **Live**: a playlist without `EXT-X-ENDLIST` has no duration (the
  position shows `/ ?`). Playback starts three target durations from
  its end, or where `EXT-X-START` says; the playlist is reloaded as
  segments run out and playback ends when the stream does.

### Hardware decoding

`--hwaccel=MODE` sets the order decoders are tried in:

| Mode | Order |
| --- | --- |
| `auto` (default) | macOS: the video chip first for H.264, HEVC, VP9, ProRes and AV1, pure-Rust decoders first for every other codec. Other systems: the same as `software-first`. |
| `on`, or `--hwaccel` alone | Hardware decoders (VideoToolbox, Vulkan Video, VAAPI ...) first for every codec they register, pure-Rust decoders behind them. |
| `off`, or `--no-hwaccel` | Pure-Rust decoders only. |
| `software-first` | Pure-Rust decoders first; a hardware decoder only for a stream none of them takes. The default before `auto` existed. |

`hardware-first` and `software-only` are accepted for `on` and `off`.
A value needs the `=`: `--hwaccel file.mp4` is `--hwaccel=on` and an
input.

In every mode but `off` a decoder that refuses a stream, when it is
built or on any packet before its first picture, hands the packets it
was given to the next decoder in the order, so playback still starts at
the first picture of the file.

Under `auto` on macOS, VideoToolbox is asked for a session that requires
hardware (`options["hardware"] = "require"` of `oxideav-videotoolbox`).
It then decodes on the chip or refuses: interlaced H.264, AV1 on a Mac
without an AV1 decoder and profiles the chip does not have go to the
pure-Rust decoder, never to the system's software decoders. `on` leaves
that choice to VideoToolbox, as before. MPEG-2, MPEG-4 part 2, MJPEG
and VVC start with the pure-Rust decoder in `auto`.

Processor time (user + system, whole process) of
`oxideplay --vo hash --ao none` on 10 s of 30 fps video, Apple M5 Max,
with the picture digest equal in the two columns:

| Clip | `software-first` | `auto` |
| --- | --- | --- |
| H.264 1920 x 1080 | 5.00 s | 0.94 s |
| H.264 3840 x 2160 | 20.31 s | 3.75 s |
| HEVC 1920 x 1080 | 4.60 s | 1.01 s |
| HEVC 3840 x 2160 | 16.58 s | 3.78 s |

Most of what is left under `auto` is the digest itself, and the time
VideoToolbox's own service spends is not part of these figures.

On the same machine the chip's pictures were also those of the pure-Rust
decoders for 10-bit and 4:4:4 H.264, 10-bit HEVC, VP9 and AV1. ProRes is
the exception: of a 10-bit 4:2:2 clip the chip returns 10-bit pictures
and the pure-Rust decoder 8-bit ones; rounded to 8 bits, 1.1 % of the
chip's samples differ from it, by 1.

### Surfaces: pictures that stay in the decoder's buffer

A hardware decoder writes each picture into a buffer of its own that the
graphics processor can read as it is. `--surfaces=MODE` says what
becomes of it:

| Mode | Pictures of a hardware decoder |
| --- | --- |
| `auto` (default) | Stay in the decoder's buffer wherever the video output can draw them from there; copied into memory for every other output. |
| `off` | Copied into memory by the decoder, always. |

Today one combination draws from the buffer: VideoToolbox on macOS with
the winit output (`--vo winit`, which `--vo auto` picks first). The two
planes of the picture's `IOSurface` are bound as Metal textures and
drawn by the shader that draws pictures from memory, with the stream's
range, matrix, bit depth, crop, orientation and tone mapping; no byte of
the picture is copied on the way. `hash`, `ansi`, `sdl2` and every
system without such a pair get their pictures in memory exactly as with
`off`, so `--vo hash` prints the same digest in both modes.

| Video output | `auto` asks the decoders for | Pictures arrive as |
| --- | --- | --- |
| `winit` (and `auto`) on macOS | `cv-pixel-buffer` | the decoder's buffer from VideoToolbox, memory from every other decoder |
| `winit` elsewhere, `sdl2`, `ansi`, `hash` | nothing | memory |

Where `auto` asks, the startup banner says what was asked for
(`surfaces: ...`), and one line on stderr says how the pictures of the
stream do arrive once the first one has:

```text
oxideplay: video path: surface (cv-pixel-buffer): drawn from the decoder's buffers, no copy
oxideplay: video path: memory (the decoder returns pictures in memory)
```

The decoders are built before the window is, so the request goes by the
`--vo` named on the command line. Should the output that comes up not
draw from the buffer after all (`--vo auto` fell back to SDL2, wgpu is
not on Metal, the buffer has a layout with no two-plane texture), the
picture is read back into memory and shown from there — `video path:
surface (...) read back into memory` — never dropped. A job with a
filter or a conversion on its video track gets pictures in memory too:
the executor only asks a decoder whose pictures go straight to the
display.

A picture left in its buffer keeps the decoder from reusing that buffer,
so the ones waiting are counted: the presentation queue holds them to
the same 240 frames or 512 MiB as pictures in memory, with the size of
the buffer as the size of the picture; at most four more wait between
the executor and the player, and the executor keeps four of its own. A
seek, the end of the file and quitting give every one of them back. The
buffer of the picture on screen is held until the GPU has finished
drawing the picture that replaces it.

What it saves, measured without a window: decoding 20 s of video with
the video chip and doing for every picture what showing it costs (hand
it to the GPU, draw it at its own size into a Metal texture), as fast as
it goes, on an Apple M5 Max. Processor time is user + system of the
whole process, the best of three runs; the time VideoToolbox's own
service spends is not part of it.

| Clip | Processor time, `off` | `auto` | Peak resident memory, `off` | `auto` |
| --- | --- | --- | --- | --- |
| H.264 1920 x 1080, 8-bit, 600 pictures | 0.40 s | 0.19 s | 66 MB | 41 MB |
| HEVC 1920 x 1080, 8-bit, 600 pictures | 0.40 s | 0.19 s | 52 MB | 40 MB |
| HEVC 1920 x 1080, 10-bit, 600 pictures | 0.65 s | 0.19 s | 65 MB | 40 MB |
| H.264 3840 x 2160, 8-bit, 1200 pictures | 2.30 s | 0.46 s | 156 MB | 43 MB |
| HEVC 3840 x 2160, 8-bit, 1200 pictures | 2.23 s | 0.47 s | 90 MB | 41 MB |
| HEVC 3840 x 2160, 10-bit, 1200 pictures | 4.20 s | 0.48 s | 138 MB | 41 MB |

The measurement is the test `showing_a_clip_without_a_window` of
`src/drivers/yuv_pass.rs`, which says how to run it. It holds one
picture at a time; the player's queue of pictures in memory adds its
512 MiB to the `off` column, while buffers left with the decoder are
`IOSurface` memory that the process's resident size does not show.

At 10 bits a picture drawn from its buffer is also filtered more finely
than one uploaded from memory: the buffer has its samples in the top
bits of 16-bit texels, the upload in the low bits, where the GPU's
filter has less than one code of headroom between two samples. Scaled
HDR pictures differ between the two modes for that reason, by up to 16
of 255 display codes in the dark parts of a test pattern; unscaled, and
at 8 bits, they are the same within one code.

### Desktop keyboard controls

| Key | winit window or terminal | SDL2 window |
| --- | --- | --- |
| `q`, `Esc` | Quit | Quit |
| `space` | Pause or resume | Pause or resume |
| `←` / `→` | Seek 10 seconds | Seek 5 seconds, or 30 with Shift |
| `↓` / `↑` | Seek 1 minute | Adjust volume by 5% |
| `PgDn` / `PgUp` | Seek 10 minutes | — |
| `/` / `*` | Adjust volume by 5% | — |

An interactive terminal shows a one-line status bar. When stdout is
piped, the player sends periodic progress messages to stderr.

### Errors

When the input cannot be read to its end (a truncated download, a disk
or network error), what could be read is played. Then, or when nothing
at all could be decoded of one of the tracks, a message on stderr says so
and the exit status is 1. Other packets that cannot be decoded are
skipped and counted.

Decoded pictures wait in a queue of at most 240 frames or 512 MiB.

## Picture path (winit + wgpu)

Planar YUV pictures go to the GPU as they leave the decoder: each plane
is uploaded from the frame's own buffer at its own stride, 8-bit planes
into `R8Unorm` textures and 10 / 12 / 16-bit ones into `R16Unorm` when
the adapter can filter it. RGB, palette and semi-planar pictures, and
those larger than the adapter's texture limit, are converted to 8-bit
4:2:0 first.

The shader applies the range and matrix the stream signals
(`CodecParameters::color_signal`, or the frame's own record). What the
stream leaves open is resolved as limited range (full for the `YuvJ*`
labels) and BT.601 up to 1024 x 576, BT.709 above.

The picture is shown the way `CodecParameters::geometry` says: the clean
aperture is cut out, the pixel aspect ratio scales its width, and the
display matrix turns or mirrors it. The window opens at that upright
size, or at 90 % of what the monitor holds when the picture is larger.
The overlay is drawn afterwards and stays upright. SDL2 does the same for
quarter turns and mirrors.

PQ and HLG pictures are tone-mapped to SDR BT.709 in the shader: the
BT.2100 curve gives linear light, the primaries become those of BT.709,
and SDR white stands for the 203 cd/m2 reference white of BT.2408.
Highlights up to 1000 cd/m2 are rolled off with the BT.2390 EETF;
anything brighter is white, because `CodecParameters` does not carry the
mastering or content light level yet. SDR BT.2020 and P3-D65 only have
their primaries converted, and other SDR pictures are left alone. SDL2
does none of this.

## Seeking

A seek starts playback at the time asked for. The demuxer can only land
on a key frame, often seconds earlier, so the engine takes these steps:

1. `ExecutorHandle::seek_with_generation(...)` is issued. From here on
   the position display and the overlay show the target, and further key
   presses count from it.
2. Frames still in flight are dropped until the matching
   `BarrierKind::SeekFlush` arrives; the audio queued from the old
   position goes with it.
3. Frames before the target are decoded and dropped. The old picture
   stays up, and audio from the target on waits.
4. Once the picture of the target is there it is shown, also while
   paused, and the clock is anchored at the target.

Seeking keeps working after the file has been read to its end, which on
a short clip is almost at once.

Only one seek is in flight at a time. While a key is held the newest
target replaces the ones not issued yet, and a seek overtaken this way
shows the picture it got to, if that is nearer to the new target than the
one on screen.

## Audio / video sync

The clock is the number of samples the audio device has played, less the
latency its backend reports (`oxideav_sysaudio::Stream::latency`; with
SDL2 the size of SDL's own buffer). For that to be the stream's time,
every audio frame is queued where its timestamp says:

- a track that starts late and holes in it are filled with silence;
- what comes twice is dropped, and so is what comes before 0, where
  containers put the codec's priming samples;
- offsets up to 40 ms while playing are left alone, as containers round
  their timestamps;
- timestamps a decoder makes up by counting samples are recognised and
  replaced by a count from where the demuxer is;
- a step of more than 10 s with no picture to go with it is a new
  timeline, which the clock follows.

Playback starts at the first timestamp of any track, which is shown as
0. While there is no audio to play the clock follows the wall clock.
`--ao hash` takes the frames as the decoder emits them, untrimmed.

## On-screen overlay (winit + wgpu)

When the `winit` feature is on (default), the wgpu video output draws an
[egui](https://docs.rs/egui)-based control overlay on top of the video:
play / pause toggle, draggable seek bar with hover preview, MM:SS time
display, volume slider + mute button, ±10 s skip, and a stats panel
(toggled with the `i` button) showing resolution, codec, and duration.

The overlay auto-hides ~3 s after the cursor stops moving during active
playback, fades back in on cursor motion, and stays visible while paused
(VLC-style). Click the seek bar to jump anywhere in the timeline, drag
the volume slider to set absolute volume, click the speaker to toggle
mute. The keyboard shortcuts above continue to work alongside the
mouse UI.

## 3D model viewer

Any file whose extension a registered `oxideav-mesh3d` decoder claims
(`.glb`, `.gltf`, `.obj`, `.stl`, `.fbx`, `.usdz`, and new formats as
they register) opens an interactive viewer instead of the media
pipeline. `--dry-run` prints the scene's mesh / triangle / animation
counts.

```sh
oxideplay model.glb            # winit window, GPU render when available
oxideplay --vo sdl2 part.stl   # SDL2 window, software render
```

| keys | action |
|---|---|
| left drag | orbit (elevation clamped to ±89°) |
| right / middle drag | pan (1:1 with the cursor) |
| Shift+drag, or `L` then drag | move the light |
| wheel, `+` / `-` | zoom (also in orthographic) |
| `R` / Home | reset view (orbit, zoom, pan, light) |
| `1`–`7` / `M` | flat / gouraud / phong / pbr / wireframe / normals / depth |
| `P` | perspective / orthographic |
| `A` | anti-aliasing |
| `[` / `]` / `0` | exposure down / up / reset |
| `T` | tone map (clamp / reinhard / aces) |
| `G` | path tracers (CPU and GPU): global illumination on / off (direct light only) |
| `,` / `.` | ambient (sky) radiance down / up |
| `B` | cycle backend: GPU raster → GPU path trace → scanline → raycast → CPU path trace (the GPU entries only when a GPU is available) |
| space | play / pause the animation (turntable if the scene has none) |
| `O` | turntable |
| `H` / F1 | HUD |
| `F` | fullscreen |
| `Q` / Esc | quit |

Backends: with the `viewer-gpu` feature (default; requires `winit`)
`oxideav-render-vulkan` draws on the window's own wgpu device with no
readback. The software renderers from `oxideav-render` work with every
window output. They run on a worker thread, render at reduced
resolution while you drag, and refine to full resolution and AA once
the view is idle. Textures decode through the framework's image codecs on
every backend that samples them.

The GPU path tracer (`viewer-gpu`) runs on the window's own device:
the first time it's selected, its compute kernel compiles in the
background (the HUD says "compiling shaders…"). It then refines a few
samples per frame, adapting the per-frame sample count to the frame
time, and draws straight to the screen with no readback, up to 1024
samples per pixel. A drag restarts the accumulation at full
resolution.

The CPU `pathtrace` backend refines progressively: while you drag it shows
1-sample-per-pixel previews at reduced resolution, and once idle it
accumulates at full resolution up to 1024 samples per pixel, updating
the picture as it goes. The HUD (or the SDL window title) shows the
sample count and progress. Camera, light, shading and GI changes
restart the accumulation; exposure and tone-map changes don't. Scenes
without lights use the default directional light plus the ambient sky.

## System "Now Playing" integration (`media-controls`)

Optional, off by default. When built with `--features media-controls`,
oxideplay publishes the current track's title / artist / album /
artwork / duration / position to the OS's media widget and accepts
the system's media-key + lock-screen + Touch-Bar commands back into
the engine.

| Platform | Status |
| --- | --- |
| macOS | Implemented. Uses `MPNowPlayingInfoCenter` + `MPRemoteCommandCenter` from `MediaPlayer.framework`, all loaded at runtime via `dlsym` so the binary's `LC_LOAD_DYLIB` list is unchanged. Verify with `otool -L target/release/oxideplay \| grep MediaPlayer` (no output expected). |
| Linux (MPRIS over D-Bus) | TODO — follow-up will runtime-load `libdbus-1.so.3`. |
| Windows (SMTC via `combase.dll`) | TODO. |

Build + run on macOS:

```sh
cargo build -p oxideplay --features media-controls --release
./target/release/oxideplay path/to/cyber.mod
# Open Control Center / Touch Bar — "cyber" appears as the title.
```

Out-of-the-box this surfaces:

- MOD / S3M / IT / XM (oxideav-mod) — title only (the format carries no
  artist/album/cover).
- MP3 (oxideav-id3) — title, artist, album, genre, cover art.
- FLAC (oxideav-flac) — Vorbis comments + `METADATA_BLOCK_PICTURE`.
- MP4 / M4A (oxideav-mp4) — `©nam` / `©ART` / `©alb` + `covr` atoms.
- Ogg/Vorbis — Vorbis comments.

Headphone play/pause, Touch Bar buttons, lock-screen scrub, and the
Now Playing widget all route into the player as `TogglePause` /
`SeekAbsolute` engine events.
