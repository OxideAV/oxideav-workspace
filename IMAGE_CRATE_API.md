# The OxideAV image-crate API contract

**Status: ACCEPTED 2026-10-03 (revision 3).** Every `oxideav-<format>` crate that decodes or encodes still pictures
follows this contract, and a new image-format crate implements it
before its first release.

The raw surface is deliberately small: **RGB8 and RGBA8 in and out**,
plus the format's native layout for those who want it. Every other
conversion (16-bit, float, YCbCr re-layouts, resizing) is the job of
`oxideav-image` with `oxideav-pixfmt` underneath, not of the format
crates.

## Two layers

Video and audio codec crates in this workspace are framework-only:
they register into the `oxideav-core` registry and expose
`make_decoder` / `make_encoder` factories; they never offer a "decode
this file" document API. Image formats are the deliberate exception,
with two layers:

1. **The per-crate standalone layer.** `oxideav-png`, `oxideav-mjpeg`,
   `oxideav-heif`, … each expose the same small vocabulary at their
   root, usable with `default-features = false` and no `oxideav-core`.
   HEIF and AVIF expose inspection and the container model in this mode.
   Enable `registry` for their pixel encoders and decoders.
   For standalone pixel codecs the API returns a `Vec<u8>` plus width, height and a
   pixel-format tag, which is what Rust image consumers expect from the
   `png`, `jpeg-decoder` or `image` crates. No shared types crate is
   needed; consistency comes from every crate using the same names and
   shapes.
2. **The gateway: `oxideav-image`.** A framework-side crate (depends on
   `oxideav-core`) that opens any image file through the registry,
   whatever image crates the application registered (normally all of
   them via `oxideav-meta`), and hands back frames with image-oriented
   helpers: raw bytes, RGBA8, metadata, save-as-another-format. It is
   how an application that already uses OxideAV reads "an image"
   without naming the format.

## Layer 1 — the per-crate standalone API

### In one screen

```rust
// Cargo.toml: oxideav-png = { version = "…", default-features = false }

let bytes = std::fs::read("in.png")?;
if oxideav_png::probe(&bytes) {
    let info  = oxideav_png::info(&bytes)?;         // header only: width, height, format, frames
    let img   = oxideav_png::decode(&bytes)?;       // PngImage, native layout
    let rgba: Vec<u8> = img.to_rgba8();             // tightly packed RGBA, 4 * width bytes per row
    let (w, h) = (img.width(), img.height());

    let opts = oxideav_png::EncodeOptions::default().with_level(2);
    let out: Vec<u8> = oxideav_png::encode_rgba8(w, h, &rgba, &opts)?;
    std::fs::write("out.png", out)?;
}
```

A consumer who only wants bytes never touches a planar type, a colour
matrix or the framework.

### Root items, with these exact names

| Item | Signature | Notes |
|---|---|---|
| `probe` | `fn probe(bytes: &[u8]) -> bool` | Signature sniff; no allocation, no panic, `false` on short input. |
| `info` | `fn info(bytes: &[u8]) -> Result<ImageInfo, Error>` | Header only: dimensions, native `PixelFormat`, `frames`, alpha, metadata presence. |
| `decode` | `fn decode(bytes: &[u8]) -> Result<XxxImage, Error>` | Primary / first image, native layout, colour + metadata filled. |
| `decode_with` | `fn decode_with(bytes: &[u8], opts: &DecodeOptions) -> Result<XxxImage, Error>` | Limits (max dimensions / pixels / bytes) and strictness. `decode` uses `DecodeOptions::default()`. |
| `decode_rgb8` / `decode_rgba8` | `fn decode_rgb8(bytes: &[u8]) -> Result<RgbImage, Error>`, `fn decode_rgba8(bytes: &[u8]) -> Result<RgbaImage, Error>` | The one-call raw paths: `RgbImage { width, height, data: Vec<u8> }` (3 bytes/pixel) and `RgbaImage` (4 bytes/pixel), tightly packed, row-major. Alpha is dropped / set opaque as appropriate. |
| `decode_all` | `fn decode_all(bytes: &[u8]) -> Result<Vec<Frame>, Error>` | Only for formats with several images (APNG, GIF, WebP, HEIF sequences and bursts, TIFF pages, ICO entries). `Frame { image: XxxImage, delay: Option<Duration>, … }`. |
| `decode_from` | `fn decode_from<R: Read>(r: R) -> Result<XxxImage, Error>` | Reads to end; genuinely streaming decoders may specialise. |
| `encode` | `fn encode(image: &XxxImage, opts: &EncodeOptions) -> Result<Vec<u8>, Error>` | Writes the image as given; `Error::Unsupported` for a layout the format cannot carry, never a silent conversion. |
| `encode_rgb8` / `encode_rgba8` | `fn encode_rgb8(width: u32, height: u32, rgb: &[u8], opts: &EncodeOptions) -> Result<Vec<u8>, Error>`, `fn encode_rgba8(width, height, rgba: &[u8], opts) -> …` | The one-call raw paths; the crate picks its natural native layout (PNG: `Rgb24` / `Rgba`; JPEG/HEIF/AVIF/WebP-lossy: 4:2:0 with the format's default colour signalling, alpha as the format's alpha mechanism or `Error::Unsupported` if it has none — documented per crate). |
| `encode_to` | `fn encode_to<W: Write>(image: &XxxImage, opts: &EncodeOptions, w: W) -> Result<(), Error>` | Streaming variant. |
| `XxxImage` | struct, `#[non_exhaustive]` | See below. |
| `RgbImage`, `RgbaImage` | `struct RgbImage { pub width: u32, pub height: u32, pub data: Vec<u8> }`, same for `RgbaImage` | Tightly packed, row-major, 3 / 4 bytes per pixel. Same definition in every crate (a copy, not a shared dependency), with `into_raw() -> Vec<u8>` and `as_bytes()`. |
| `PixelFormat` | `pub enum XxxPixelFormat` + `pub type PixelFormat = XxxPixelFormat` | Variant names mirror `oxideav_core::PixelFormat` exactly (`Gray8`, `Rgb24`, `Rgba`, `Rgb48Le`, `Yuv420P`, `YuvJ420P`, `Yuv420P10Le`, `Gbrp`, `GrayF32Le`, `RgbF32Le`, `RgbaF32Le`, …). Only the variants the format can produce or accept. |
| `EncodeOptions` | struct, `#[non_exhaustive]`, `Default`, `with_*` | Quality / level / filter / chroma layout / which metadata to embed. One struct; behaviour variants are fields, never function suffixes. |
| `DecodeOptions` | struct, `#[non_exhaustive]`, `Default`, `with_*` | `max_width: Option<u32>`, `max_height: Option<u32>`, `max_pixels: Option<u64>`, `max_bytes: Option<u64>` (`None` = unlimited), `strict: bool`, plus format extras. |
| `ImageInfo` | struct, `#[non_exhaustive]` | `width`, `height`, `format`, `frames`, `has_alpha`, `color`, `has_icc`, `has_exif`, `has_xmp`. |
| `Error` | `pub enum XxxError` + `pub type Error = XxxError` | `std::error::Error` + `Display`; variants at least `InvalidData`, `Unsupported`, `LimitExceeded`, `Io(std::io::Error)`. Never a bare `enum Error`. |

The format name is in the crate path (`oxideav_png::decode`), never in
the function name (`decode_png`). Format-specific depth stays under its
own names (`oxideav_heif::HeifFile`, `oxideav_png::PngMetadata`,
`oxideav_tiff::Page`, …); the contract is the common floor, not a
ceiling.

### The image type

The following sketch omits argument types and method bodies.

```text
#[non_exhaustive]
pub struct PngImage {           // same shape in every crate
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,     // native layout
    pub planes: Vec<Plane>,      // packed layouts: exactly one plane
    pub color: ColorInfo,        // range + H.273 primaries / transfer / matrix (u8 code points)
    pub metadata: Metadata,      // icc / exif / xmp as Option<Vec<u8>>, gamma: Option<f32>
    pub palette: Option<Palette>,// indexed formats
}
pub struct Plane { pub stride: usize, pub data: Vec<u8> }

impl PngImage {
    pub fn new(width, height, format, planes) -> Self;              // + with_color / with_metadata / with_palette
    pub fn from_rgb8(width, height, data: Vec<u8>) -> Self;         // packed Rgb24, stride 3 * width
    pub fn from_rgba8(width, height, data: Vec<u8>) -> Self;        // packed Rgba, stride 4 * width
    pub fn width(&self) -> u32;  pub fn height(&self) -> u32;  pub fn format(&self) -> PixelFormat;
    pub fn as_bytes(&self) -> Option<&[u8]>; // Some for packed layouts (the single plane); None for planar — use into_raw
    pub fn into_raw(self) -> Vec<u8>;       // packed: the plane; planar: planes concatenated in order, strides as reported
    pub fn to_rgb8(&self) -> Vec<u8>;       // always available: exact integer kernels, palette expanded, deep/float sources tone-scaled to 8-bit
    pub fn to_rgba8(&self) -> Vec<u8>;      // alpha opaque when the source has none
    // nothing else: 16-bit, float and re-layouts belong to oxideav-image / oxideav-pixfmt
}
```

`to_rgba8` is implemented inside each crate for its own native layouts
(a JPEG crate converts its 4:2:0 YCbCr with the colour it signalled; a
GIF crate expands its palette). This keeps the standalone crate free of
`oxideav-pixfmt`, which stays the fast, complete converter for
framework users. `ColorInfo`, `Metadata`, `Palette`, `Plane` are small
per-crate structs with identical fields across crates.

### Features

```toml
[features]
default  = ["registry"]
registry = ["dep:oxideav-core", …]   # framework integration
```

- `default-features = false` gives Layer 1 and nothing else; it must
  build and pass its tests on CI (inline `ci-standalone` job).
- With `registry`: `register(&mut RuntimeContext)`, `make_decoder` /
  `make_encoder`, `From<XxxImage> for VideoFrame` and back (the
  pixel-format enums map 1:1 by name), and the framework `Decoder` /
  `Encoder` that call the Layer-1 functions. One implementation; the
  registry path is a thin adapter.
- HEIF and AVIF use the registry for HEVC or AV1 pixel coding. Their
  standalone APIs expose `probe`, `info` and the container model. The
  `decode*` and `encode*` pixel functions require `registry`.
- For embedded payloads such as PNG in ICO or JPEG in TIFF, check
  the payload-specific features in the format crate.
- The `oxideav-core` dependency is optional throughout the standalone
  layer, including JPEG XL, IFF and SVG.

### Behaviour

- Hostile input: every function returns `Error`, never panics; limits
  are enforced before allocation; the fuzz targets cover `probe`,
  `info`, `decode`.
- `decode` returns the native layout; `decode_rgba8` / `to_rgba8` are
  the convenience path. Encoders never convert silently.
- `color` is filled from the file (ICC, nclx, cICP, JFIF/Adobe,
  gAMA/cHRM) with the format's documented default when absent.
- Lossless formats: `decode(encode(img)) == img` for planes and
  metadata, pinned by a test.
- `#[non_exhaustive]` + constructors on every public record; parser
  plumbing is `pub(crate)` or `#[doc(hidden)]`.

### README order every crate follows

*Standalone use* (the one-screen example), *Framework use* (`register`,
factories), *Supported layouts* (decode / encode tables), *Options*,
*Metadata and colour*, *Limits*, then format-specific material.

## Rulings (2026-10-03, after wave 1)

Questions the wave-1 seats raised, decided here so every crate matches.
These are part of the contract.

- **`ColorInfo`** is exactly `{ range: ColorRange, primaries: u8, transfer: u8, matrix: u8 }` with `pub enum ColorRange { Unspecified, Limited, Full }` (never a `bool`).
- **`Metadata`** is exactly `{ icc: Option<Vec<u8>>, exif: Option<Vec<u8>>, xmp: Option<Vec<u8>>, gamma: Option<f32> }`.
- **`Palette`** is `{ entries: Vec<[u8; 4]> }` (RGBA, alpha 255 when the format has none). A crate whose format has no palette omits the `palette` field entirely (JPEG) — it is not an error to lack it.
- **`Plane`** is `{ stride: usize, data: Vec<u8> }`. A crate that depends on another image crate (avif on heif) may re-export that crate's `Plane`, `ColorInfo`, `Metadata`, `Palette` instead of copying them; the shape is identical either way.
- **`ImageInfo.frames`** is `u32`. Format extras (bit depth, interlace, JPEG process flags, HEIF primary item id, WebP loop count, …) are allowed as additional fields.
- **`DecodeOptions` limits** are `max_width: Option<u32>`, `max_height: Option<u32>`, `max_pixels: Option<u64>`, `max_bytes: Option<u64>`, `strict: bool`; `None` means unlimited; `Default` sets sane finite limits (reference: 1 GiB of decoded bytes) and `strict = false`. Format extras (tone mapping, layer / item selection, external tables, thread budget) are additional fields.
- **`Error::Io`** carries `std::io::Error` — never a `String` or an `ErrorKind` pair — with `impl From<std::io::Error>`. Error enums therefore do not derive `Clone` / `PartialEq`; tests match on variants or `Display`.
- **`to_rgb8` / `to_rgba8`** are infallible on any image the crate's own decoder produced. For caller-assembled images, `new(..)` validates plane geometry and returns `Result`, so an invalid image cannot exist; crates may additionally offer `try_to_rgb8` / `try_to_rgba8` for defensive callers.
- **`encode` of a layout the format cannot carry:** when the format has a natural layout for the input's colour model (RGB input into a YCbCr-only format such as JPEG / HEIF / AVIF / lossy WebP), `encode` converts to that layout exactly as `encode_rgb8` would and the README says so; `Error::Unsupported` is for inputs the format cannot represent at all (float into JPEG, 16-bit into GIF, alpha into a format with no alpha mechanism when the caller did not ask for it to be dropped — JPEG's `encode_rgba8` drops alpha and documents it).
- **Frame bridge under `registry`:** `From<XxxImage> for VideoFrame` and `XxxImage::from_video_frame(&VideoFrame, &CodecParameters) -> Result<XxxImage, Error>` (dimensions and format come from the parameters), plus `TryFrom<(&VideoFrame, &CodecParameters)>`.
- **Depth APIs keep their names.** Sub-format or depth entry points (`decode_apng`, `HeifFile`, `AvifFile`, `inspect`, Motion-JPEG and RTP surfaces) are not renamed to the contract verbs; the contract verbs are the common floor.
- **JPEG colour:** every YCbCr JPEG is full range (T.871), so its native format is the `YuvJ*` family regardless of JFIF presence, and the default code points are sYCC (primaries 1, transfer 13, matrix 5) per T.871 Note 3. Formats without normative colour defaults document the convention they chose.
- **Lossy animation encode** may be `Error::Unsupported` where the crate's encoder has no lossy animation path (WebP); the README says so.

### Rulings added after wave 2 (2026-10-04)

- **Constructors are fallible.** `XxxImage::new(..)`, `from_rgb8(..)`, `from_rgba8(..)` (and `packed(..)` where offered) return `Result<Self, Error>` and reject geometry / length mismatches with `InvalidData`. Crates that shipped infallible `from_rgb8` / `from_rgba8` in waves 1–2 convert in the fleet sweep after wave 5 (one commit per crate; the old signature is not kept).
- **`from_video_frame` returns the crate's `Error`**, not `oxideav_core::Error`; the registry adapter maps it.
- **`strict` may be a documented no-op** for formats that have nothing to be strict about (QOI); it must still exist.
- **Colour-signal side-channel** on registry frames: stamped whenever the file carries colour information (always for formats that always signal, e.g. QOI's colourspace byte; only when present for PNG/BMP).
- **Registry adapter output is the native layout** with the palette / colour-signal side-channels (`Pal8` + palette for indexed formats, as png does), never a pre-converted `Rgba`. bmp and tga currently emit `Rgba` from their framework `Decoder`; they switch in the fleet sweep after wave 5 (umbrella CLI pins re-checked by the parent).
- **`decode_all` frames may use a different layout than `decode`** when composition requires it (GIF: `decode` is the first frame as `Pal8`, `decode_all` frames are composited `Rgba`); the README states it.
- **Names reused by the contract cannot keep deprecated aliases** (`GifImage`, `Frame`, `AvifImage` changed meaning; `register(codecs, containers)` → `register_registries`); the CHANGELOG "Removed"/"Changed" entry is the migration note.
- **`Metadata.gamma`** is the file's single encoding gamma as an exponent (PNG `gAMA` semantics, e.g. 0.45455 for sRGB-like), only when the format expresses gamma that way; formats with per-channel curves (BMP V4) leave it `None` and surface the curve through a depth record.
- **Float and deep layouts decode natively** when core has the layout (`Gray16Le`, `Rgb48Le`, `GrayF32Le`, `RgbF32Le`, `RgbaF32Le` — little-endian `f32` samples, one packed plane); tone-scaling happens only inside `to_rgb8` / `to_rgba8` (float: clamp [0, 1] then ×255, documented). tiff currently tone-scales float on decode; it moves to native float in the fleet sweep.
- **Frame extras for paged formats** (`index`, `page_number`, `new_subfile_type` for TIFF) are fine.
- **Internal records in `pub mod`s** (e.g. a JPEG-in-TIFF `jpeg::Plane`) fall under the hygiene rule: `pub(crate)` or `#[doc(hidden)]`, never a second public type with a contract name.

### Rulings added after wave 3 (2026-10-04)

- **Float layout names** are core's: `GrayF32Le`, `RgbF32Le`, `RgbaF32Le` (little-endian `f32` samples). Earlier text saying `Rgb96F` was wrong and is corrected above.
- **Colour-signal stamping, refined:** the registry frame carries a colour signal when the FORMAT defines colour semantics (Radiance HDR = linear light; QOI's colourspace byte; JPEG = sYCC) or the FILE carries them (PNG/BMP/TIFF chunks). A convention a crate merely assumes (farbfeld, Netpbm, TGA, PCX) stays on the standalone `ColorInfo` as a documented default and is NOT stamped on the frame. (farbfeld currently stamps; fixed in the fleet sweep.)
- **Format-defined colour defaults are followed as written** (Netpbm: BT.709 primaries and transfer per its own definition; Radiance: linear, primaries `2` when the file has none — no "closest" code point is invented).
- **`info` may succeed on geometry that cannot be allocated** (it is header-only); the decode functions then fail with `Unsupported` when `width × height × bytes_per_pixel` overflows the platform's `usize`, and with `LimitExceeded` when a configured limit is hit.
- **Streaming decoders (`decode_from`) may stop at the announced body** and ignore trailing bytes where the format has no end marker; `decode(&[u8])` on the full buffer still rejects trailing garbage under `strict`.
- **Multi-image encode is `encode_all(&[Frame], &EncodeOptions) -> Result<Vec<u8>, Error>`**, the mirror of `decode_all`, on every format that has several images (APNG, GIF, WebP animation, TIFF pages, HEIF/AVIF sequences and bursts, DCX, WBMP frames). Format-specific names (`encode_apng`, `encode_animation`, `encode_frames`, `encode_tiff_multi`, `encode_sequence`) remain as depth aliases. Applied in the fleet sweep.
- **Single-encoding formats need no `rle` option** (PCX defines encoding 1 only); options exist only for choices the format actually offers.
- **Palettes read back padded** to the geometry's table length (PCX 16 / 256) are an accepted deviation from strict `decode(encode(img)) == img`, documented per crate.
- **Container-style multi-image files** (DCX, multi-page TIFF): `probe` accepts them, `decode` returns the first page, `decode_all` the rest.
- **Format extras in the raw surface** (`encode_gray8`, `decode_rgba16`, polarity selection on `DecodeOptions`) are allowed alongside the contract functions as long as the contract set is complete.
- **Every published crate sets `exclude = ["/tests", "/fuzz"]`** in `Cargo.toml` (crates.io 10 MiB cap); checked in the fleet sweep.

### Rulings added after wave 4 (2026-10-04)

- **Decode-only and encode-only variants** in a crate's `PixelFormat` are fine (PICT decodes `Rgba`, accepts `Rgb24` for encode; PCX accepts `Rgba` for encode only); the README's layout table marks the direction.
- **Composed-alpha formats** (ICO/CUR XOR+AND masks) decode to `Rgba`, never to an indexed layout: a per-pixel mask cannot ride on `Pal8`. Entry depth / sub-format extras keep re-encode faithful.
- **`info` returns `Unsupported`** naming the stored layout when a file's layout has no contract `PixelFormat` (DDS UINT/SINT/depth/YUV, EXR parts without an RGB(A)/Y view); the depth header API covers inspection of those files.
- **`decode_all` may skip images that have no contract view** (EXR deep / AOV-only parts), leaving gaps in `Frame.index`; `strict` turns the skip into an error; a file with no viewable image at all is `Unsupported`.
- **Two-channel layouts widen to RGBA with B = 0, A = 1** (the D3D missing-component convention) where core has no two-channel layout; `A8`-only decodes to `Rgba [0, 0, 0, a]`.
- **Depth-specific core labels** (`Gray10Le`, `Gray12Le`, `Gbrp10Le`, …) are used when the sample depth matches exactly; other depths ride the wider label (`Gray16Le`) with the significant-bits extra. `Gbrp` and `Gbrp8` both exist in core; use the one core maps to the crate's 8-bit planar RGB (check `format.rs`).
- **`encode_all` may derive container shape from `Frame` extras** (DDS mip level / face / slice; EXR part names) rather than from option fields.
- **Depth entry points with per-channel or arbitrary-layout power** (EXR `parse_exr -> ExrPart`, `encode_exr_scanline` with named channels) stay undeprecated when the contract `encode`/`decode` cannot express what they do; wrappers that merely duplicate the contract are deprecated.
- **Per-opcode or per-chunk internal budgets** (PICT's 256 MiB raster cap) may stay fixed even when `DecodeOptions.max_bytes` is `None`, as long as the README states the cap.
- **Workspace compression goes through `compcol`** (openexr moved off `flate2`); compressed-bytes pins are replaced by decoded-pixel pins when the deflate output changes.

### Rulings added after wave 5 (2026-10-04) — Layer 1 complete on all 25 image crates

- **Decoder-only crates** (JPEG XL today) expose the full `encode*` vocabulary returning `Error::Unsupported` with an empty `#[non_exhaustive] EncodeOptions`, and their `PixelFormat` lists only the layouts the decoder can produce (no speculative float variants); the README's layout table says "decode only".
- **Vector crates** (SVG) are conformant when `probe` / `info` work standalone, `decode*` / `encode*` return `Unsupported` AFTER parsing and limit checks (so `InvalidData` / `LimitExceeded` surface first), and `parse` / `write` are the real pair; `info` reports CSS pixels at 96 dpi and `0×0` when the document has no intrinsic size.
- **Component sets with no core layout** (JPEG 2000 signed / mixed-depth / ≥5 components, JPEG XS CFA / 2-component) are `Unsupported` on the contract surface and reachable through the crate's depth API; a crate does not invent non-core layout names. Two-component codestreams are read as grey + alpha (`Ya8` / `Ya16Le`) where the format gives no other meaning.
- **Fourth components are alpha** (`Gbrap*` / `Yuva*` / `Rgba`) unless the format's channel-definition box says otherwise.
- **Unsignalled YCbCr codestreams** are labelled `Yuv*` (range-neutral) with the range on `ColorInfo`; `to_rgb8` uses the format's documented default matrix and range (JPEG 2000: sYCC full range; JPEG XS: BT.709 limited) — stated per crate.
- **Depth entry points that never changed shape stay undeprecated** (IFF's `parse_ilbm` / `encode_ilbm`); a `#[deprecated]` wrapper is only for a replaced or renamed entry.
- **Palette-free encodes of alpha input into alpha-less formats** either drop alpha with a documented statement (JPEG, HDR) or refuse with `Unsupported` when the format offers an alpha mechanism the caller could have chosen (IFF: `form = Deep` / masking); the README says which.
- **Profile-level resource bounds** (JPEG XL Annex M) default to the lowest level and widen only when the file signals a higher one (`jxll`).
- **Framework demuxers of indexed formats** keep emitting what they emit today until the fleet sweep flips bmp / tga / iff to native `Pal8` + palette side-channel together, so umbrella pins change once.

Layer 1 status: waves 1–5 done 2026-10-04 — png, mjpeg, heif, avif, webp, gif, tiff, bmp, qoi, tga, pcx, pbm, farbfeld, wbmp, hdr, openexr, dds, ico, pict, icer, jpeg2000, jpegxs, jpegxl, iff, svg. jpegxl, iff and svg build without `oxideav-core` for the first time. The fleet sweep (round 470) applied the deferred items. The standalone build check covers the APIs available with default features disabled, including the HEIF and AVIF exceptions above.

### Rulings added after the fleet sweep (round 470, 2026-10-04)

- **Fallible constructors apply to the contract image type** (`PngImage`, `JpegImage`, `HeifImage`, …) and to `RgbImage` / `RgbaImage` where they offer `new`. Depth types that users never assemble pixel-by-pixel (`ApngImage`, HEIF `DecodedImage` / `LinearRgbImage`, AVIF `StillImage` / `OverlayLayerImage`, SVG `FilterImage`) keep whatever constructor shape fits them; the gate only checks `impl XxxImage` blocks.
- **`encode_all` is universal** on the multi-image formats (png APNG, gif, webp, tiff, heif, avif, pcx DCX, wbmp, openexr, dds, ico, iff, icer). Where a format has several multi-image mechanisms the crate picks from the frames: HEIF/AVIF write an item burst when no frame carries a delay and a timed sequence track otherwise; WebP writes a single still for one delay-less frame; DCX and Netpbm concatenate. The README states the choice.
- **A `Frame` extra the encoder needs may be mandatory** when the crate offers `Frame::from_image(image)` that synthesises it (Netpbm `header`); callers then never hand-build the record.
- **`from_video_frame` returns the crate Error everywhere** — the wave-2 ruling is now applied to gif and qoi as well; the registry adapter maps it.
- **Registry output of indexed formats is native** (`Pal8` + palette side-channel) in bmp, tga and iff from this sweep on; umbrella pins were re-checked once.
- **tiff decodes float natively** (`GrayF32Le` / `RgbF32Le` / `RgbaF32Le`); tone-scaling lives only in `to_rgb8` / `to_rgba8`.
- **farbfeld no longer stamps** its sRGB convention on registry frames (wave-3 ruling applied); a caller-set `color` still travels.
- **`oxideav-meta` wires every image crate.** bmp, ico and tiff were missing and are added (features of the same name in the `image` group); a new image crate is not done until its meta row exists.
- **Contract type aliases are accepted by the gate** (`pub type Plane = AvifPlane;`) as long as the aliased struct has the contract fields.
- **`exclude = ["/tests", "/fuzz"]`** is present on all 25 crates (gate-checked).
- **A vector crate has no contract image type**, so a depth record that happens to carry the `XxxImage` name (`oxideav_svg::image::SvgImage`, the `<image>` element) keeps it; the hygiene rule targets plumbing, not named model records.
- **Colour-signal stamping needs a real signal**: a wrapper box that merely restates the layout default (JPEG XS non-CICP `colr`) is not one; only CICP / ICC / format-defined semantics stamp.
- **16-bit packed RGB with no core name** (BMP `Rgb555` / `Rgb565`) widens to `Rgb24` on the registry frame and in `decode`; the stored layout stays on the crate's depth record / `PixelFormat` so re-encode is faithful.
- **Registry stills vs animations may differ in layout** the same way `decode` and `decode_all` do (GIF: a single-image file decodes to native `Pal8` + palette, an animation to composited `Rgba`); the README states it.

## Layer 2 — `oxideav-image`, the gateway

A new crate depending on `oxideav-core` (not on any format crate). The
application registers formats itself, normally
`oxideav_meta::register_all(&mut ctx)`; `oxideav-image` only consumes
the registry, so it stays publishable (`oxideav-meta` resolves only in
the umbrella).

This pseudocode sketches the intended API for the gateway.

```text
let mut ctx = oxideav_core::RuntimeContext::new();
oxideav_meta::register_all(&mut ctx);                       // or register the few crates you want

let file  = oxideav_image::open(&ctx, "photo.heic")?;       // probe → demuxer → decoder, via the registry
let img   = file.primary()?;                                // oxideav_image::Image (wraps a VideoFrame + params)
let rgba: Vec<u8> = img.to_rgba8()?;                        // through oxideav-pixfmt, fast
let (w, h, fmt) = (img.width(), img.height(), img.format());// oxideav_core::PixelFormat
img.metadata().icc(); img.color_signal();                   // from the container / codec
for frame in file.frames()? { … }                           // sequences, bursts, pages, animations

oxideav_image::save(&ctx, &img, "out.png", &SaveOptions::default().with_quality(90))?;
let bytes = oxideav_image::encode(&ctx, &img, "avif", &SaveOptions::default())?;  // by format name
```

- `Image` wraps the framework's `VideoFrame` + `CodecParameters`; it
  adds `to_rgb8`, `to_rgba8`, `to_rgba16`, `to_format(PixelFormat)`
  (every conversion `oxideav-pixfmt` knows), `into_raw` (planes
  concatenated), `crop`, `metadata()`, `color_signal()`, and
  `into_video_frame()` for users who continue in the pipeline.
- `open` / `decode_bytes` pick the demuxer and decoder through the
  registry's probe and priority rules (the same resolution every
  framework path uses); `save` / `encode` pick the encoder and muxer by
  extension or explicit format name and map `SaveOptions` onto the
  encoder's declared options schema.
- `oxideav-io`'s image half (`RgbaImage`, open/save) moves here;
  `oxideav-cli-convert` and `oxideav-render` drop their private
  `RgbaImage` copies in favour of this crate.

### Layer 2 status (round 471, 2026-10-05)

`oxideav-image` 0.0.1 exists (repo `OxideAV/oxideav-image`; umbrella patch
table + `oxideav-tests/tests/image_gateway.rs`). Gaps the gateway exposed,
in the order they should be closed:

1. **Nine image crates register a codec but no container** (gif, webp, qoi,
   openexr, pict, icer, jpeg2000, jpegxs, jpegxl), so the registry cannot
   open their files: each needs the farbfeld-style single-packet
   demuxer/muxer declaring the native layout (contract: *with `registry`:
   `register` installs codec AND container*). Alternatively core releases
   `Decoder::output_pixel_format` so a codec-only fallback can label frames.
2. **heif demuxer exposes only the primary item**; bursts are reachable
   through Layer 1 `decode_all` but not through the framework.
3. **Metadata carriage**: `VideoFrame` / `CodecParameters` carry no ICC /
   Exif / XMP blobs; Layer 1 keeps them on the standalone type. Needs a core
   side-channel record (palette-style stride tag) or a `CodecParameters`
   extras list before `Image::metadata()` can exist.
4. Per-crate defects found by the gateway suite: mjpeg never attaches its
   `quality` option schema and labels Adobe RGB JPEGs `Yuv444P` while the
   decoder emits packed RGB; heif `mode=pcm` RGB round trip is off by up to
   22 under its own nclx; gif encoder returns `InvalidData` instead of
   `NeedMore`/`Eof` when drained; png muxer hard-codes APNG ticks at 1/100 s
   instead of the stream time base.
5. Consumer migration after the first release: `oxideav-io` image half,
   `oxideav-cli-convert` / `oxideav-render` private `RgbaImage` copies.

### Rulings added in round 472 (2026-10-05)

- **Untimed multi-image streams** (HEIF bursts, EXR parts, ICER bands, TIFF
  pages) use `pts` = index with a `1/1` time base and `duration` 1; the
  gateway reports `delay() == None` for pictures on a `1/1` stream — a `1/1`
  time base means "not timed", never "one second".
- **Lossless RGB into a YCbCr codec** (HEIF `mode=pcm` / AV1 lossless) codes an
  identity-matrix 4:4:4 item (`Gbrp8` / `Gbrap8`, nclx matrix 0, full range)
  so the round trip is exact; lossy encodes keep BT.601 4:2:0. The crate
  README states that `encode_rgb8` under lossless settings decodes as planar
  GBR, not 4:2:0.
- **Demuxers label what the decoder emits**, per stream, for every process /
  colour case (mjpeg: Adobe transform-0 → `Rgb24`, YCbCr → `YuvJ*`, 12-bit →
  `*12Le`, lossless → `Gray16Le` / `Gbrp*` / `Rgb48Le`); an unsupported layout
  opens with `pixel_format = None` and the decoder returns `Unsupported`.
- **Container timing is the stream's time base**, in both directions: the
  muxer converts `duration × time_base` into the format's tick (APNG `fcTL`
  fraction, GIF centiseconds, WebP milliseconds), the demuxer reports
  `duration` in a tick that represents every delay exactly (lcm of the
  denominators where the format mixes them).
- **Joint-transform multi-image formats** (ICER-3D cubes) keep the cube as
  ONE packet and the decoder emits one frame per band (`pts` = packet pts +
  band); the gateway accepts several frames per packet. Formats whose images
  are separable (EXR parts, HEIF items) emit one packet per image.
- **Ambiguous extensions** (`.pic` is both Radiance HDR and QuickDraw PICT)
  are decided by the content probe; the extension hint only lifts a
  structural probe's score and never selects a container on its own.
- **Muxers are chunk-level and may be more capable than the encoder**: the
  WebP muxer assembles lossy or mixed ANMF packets even though Layer 1
  `encode_animation` is `Unsupported` for lossy input (that is an encoder
  limit, not a container one); the README says which side refuses.
- **Keyframe flags on animation packets** are `true` only for a frame that
  decodes without the previous canvas (first frame; a full-canvas opaque
  frame with blend = source); dependent frames are `keyframe = false`
  (gif, webp). png currently marks every APNG frame a keyframe — align it
  when png is next touched.
- **Animation frames that are not independently decodable** (JPEG XL) ride
  the stream as a first packet holding the whole file plus zero-length
  *pacing packets* carrying `pts` / `duration` for the following frames,
  with the decoder told (`pacing=packet` option) to emit one frame per
  packet; formats whose frames can be re-wrapped standalone (GIF, WebP)
  emit real per-frame packets instead. Both satisfy the gateway.
- **Wrapper extensions name containers, not codecs**: `.jp2` / `.jph` →
  container `jp2`, `.jxs` → container `jxs`, bare codestreams → the codec-named
  container (`jpeg2000`, `jpegxs`); muxers unwrap or wrap accordingly.
- **A signalling system with no "unspecified" range** (JPEG XS CICP) makes an
  unsignalled stream read back as the format's documented default
  (`Limited`) after a wrap; the README states it.
- **Multi-part files with differing part layouts** (EXR) declare one video
  stream per distinct (geometry, layout, colour signal) in first-appearance
  order; same-layout parts share a stream; every frame is checked against its
  own stream's `plane_dimensions`.
- **Every image crate's `register` installs a container**, not only a codec
  and an extension — a decoder-only crate installs the demuxer alone and
  says why there is no muxer.

### Rulings added in round 473 (2026-10-07)

- **Carriage in core (0.1.40, unreleased):** indexed layouts carry alpha in a
  second palette side-channel record (`VideoFrame::set_palette_alpha` /
  `palette_rgba` / `set_palette_rgba`); opaque metadata rides as named
  `MetadataBlob`s (`BlobKind::ICC / EXIF / XMP / IPTC / COVER_ART` + custom)
  on `CodecParameters` (stream) and as a `VideoFrame` record (per picture).
  Adoption order once core publishes: gif / png / tga / bmp palette alpha,
  pixfmt `Pal8` → RGBA through `palette_rgba`, the image crates' registry
  adapters push blobs, then `oxideav_image::Image::metadata()`.
- **4:4:0 full-range YCbCr** (JPEG XL recompression of 4:4:0 JPEGs) is
  labelled `Yuv440P` with the range on `ColorInfo` / the colour signal —
  core has no `YuvJ440P`; adding one is a core ask, not a crate decision.
- **oxideav-io rides the gateway**; its allow / deny container and codec
  lists are enforced before the gateway runs. The gateway should grow
  `allow_containers / deny_containers / allow_codecs / deny_codecs` on
  `OpenOptions`, checked between `probe_input` and `first_decoder`, so one
  header parse suffices (oxideav-image follow-up).
- **A codec crate's limits surface through the container**: HEIF VVC items
  are 8-bit 4:2:0 with 64-aligned geometry because `oxideav-h266`'s encoder
  is; the HEIF README states the limit and the h266 seat owns it (non-64
  pictures produce undecodable streams, 7×5 panics, no lossless, no VUI).

### Rulings added in round 474 (2026-10-13)

- **Consumers ride the gateway, format crates become dev-dependencies.**
  `oxideav-io` (r473), `oxideav-cli-convert` and `oxideav-render` (r474) open
  and save stills only through `oxideav-image`; a consumer keeps a direct
  format-crate dependency only for a shape the gateway cannot express today
  (cli-convert keeps `oxideav-ico` for multi-geometry icons) and says why in
  its `Cargo.toml`.
- **Pixel-format ladder: colour before grey.** When an encoder declares no
  accepted layouts, the gateway must try the colour YUV layouts
  (`Yuv444P` / `Yuv422P` / `Yuv420P`) and RGB before `Gray8`; the r474
  cli-convert seat found an RGB picture sent to such an encoder arriving
  grey. oxideav-image fixes the ladder; until then cli-convert probes in
  ImageMagick order itself.
- **Gateway follow-ups (oxideav-image seat):** `encode_frames` with
  per-frame geometry (ICO), a public `can_encode(ctx, ext)` /
  `resolve_target`, allow / deny lists on `OpenOptions` (r473 ruling), a
  lossless 16-bit decoded-pixels variant for texture consumers.
- **Registration outside the umbrella is a meta bug, not a consumer bug.**
  The published `oxideav-meta` 0.0.2 `build.rs` line-parses the *normalized*
  `Cargo.toml`, so `register_all` is empty for crates.io consumers; meta must
  read the dependency tables (or `Cargo.toml.orig`). Consumers do not work
  around it.
- **A codec crate's limits surface through the container (continued).**
  HEIF AVC items are 8-bit 4:2:0 because `oxideav-h264`'s encoder is; HEIF
  VVC items widen to 4:0:0 / 4:2:2 / 4:4:4, 10-bit and lossless once
  `oxideav-h266` 0.0.10 (r474 encoder work) is released and adopted.
- **Packed `cfen` region geometry** follows the clause's own partition
  sentence (`image_width / (num_cols_minus1 + 1)`); the printed formula is
  a typo (#443). CMYK channels (Amd 2 Table 2, 7 = K) have no defined
  colour signalling — composition of CMYK `cfen` waits on the docs ask
  (#446), it is not guessed.

### Rulings added in round 475 (2026-10-15)

- **Ladder order above the source.** When the gateway must step a YCbCr
  source UP in fidelity, the closest rung comes first (4:2:0 → 4:2:2 before
  4:4:4); below the source, decreasing fidelity; the other colour family
  next; grey only for grey sources or when nothing colour is accepted.
  Declared `accepted_pixel_formats` sets are sorted by the same rule.
- **Allow / deny lists live on the gateway now** (`OpenOptions::with_allow_*`
  / `with_deny_*`, `ImageError::Restricted`; containers checked after the
  probe, codecs from the stream table before the first decoder). `oxideav-io`
  hands its lists through instead of its own header parse (io seat).
- **`can_encode(ctx, format)` / `resolve_target`** answer "will this save?"
  without touching pixels; consumers ask the gateway, not the registries.
- **Mixed-geometry `encode_frames`**: one stream per distinct picture size;
  a multi-stream muxer writes the set, a single-geometry target refuses by
  type (`Unsupported`, geometries named), never a silent resize.
- **16-bit views are exact**: `to_rgb16` / `to_gray16` keep 16-bit sources
  bit-exact, widen 8-bit as `s × 257`, and route deep sources through
  16-bit pivots only (pixfmt's `Gray16Le ↔ Rgb48Le` / `Yuv*16Le → Gray16Le`
  stages pivot through `Gray8` today — a pixfmt follow-up).
- **HEIF stream order through the framework.** The composed primary still
  is video stream 0 on every HEIF-family file; image-sequence tracks follow
  it (also on sequence-brand `msf1` / `hevc` / `avis` files). The gateway's
  `ImageFile::primary()` ("the first decoded frame") and `max_frames(1)`
  rely on it. A consumer that wants the sequence picks the first *timed*
  stream by shape (cli-convert `image_sink::fanout_stream`: not a 1/1
  time base with one tick), never by index; a still output picks the
  first still stream the same way (`still_stream`). The r475 heif seat's
  tracks-first reorder was reverted for this reason.
- **The meta registration bug is closed** (r475): `oxideav-meta` parses the
  normalized manifest and proves it off-umbrella in CI; consumers on
  crates.io get a populated `register_all` from meta 0.0.3.
- **A codec crate's limits surface through the container (continued).**
  HEIF AVC items widen to 8/10/12-bit 4:2:2 / 4:4:4 + lossless once
  `oxideav-h264` 0.1.9 (r475 registry encoder) is released and adopted;
  the heif muxer's `idr_pic_id` rewrite goes away at the same time.

### Rulings added in round 476 (2026-10-17)

- **The requested format name picks the codec on a multi-brand container, and one codec id has one owner.** `encode(img, "avif")` resolves to the heif container by extension; when a registered encoder id equals the requested name (`avif`) the gateway selects it before the container's default (`heif` → HEVC). The `avif` codec id belongs to `oxideav-avif` (it already registered it); the heif muxer passes an `avif` still stream through unchanged. A second crate registering an existing id is a defect — the registry's first-match pick made every option of heif's short-lived duplicate silently ignored in the umbrella; check `register!` ids across the fleet before adding one. `EncodeTarget::format()` is the requested name, `codec()` the chosen id.
- **`quality` governs every codec behind a container encoder.** A multi-codec encoder maps the framework's `quality` 0..=100 onto each codec's native quantiser when the caller gave no explicit `qp` (heif: HEVC / VVC / AVC via a documented monotone mapping, 100 = lossless where the codec has it). Identical bytes at quality 100 / 90 / 50 are a defect.
- **Encoders declare their accepted input layouts.** `CodecCapabilities::accepted_pixel_formats` is the contract the gateway's ladder reads; an encoder that declares nothing gets whatever the source decoded to and must not fail with a plane-count message. `oxideav-mjpeg` declares 19 layouts (8/12-bit YCbCr, grey 8–16, RGB-coded, Gbrp, CMYK/YCCK) with coded-label output and typed refusals; registry and contract paths produce identical bytes for the same request.
- **Metadata through the gateway (core 0.1.40 blobs).** `ImageFile` carries stream-level blobs, each `Image` its frame blobs; a frame blob overrides a stream blob of the same kind; `OpenOptions` / `SaveOptions` strip rules; `encode` hands stream blobs on the encoder's `CodecParameters` and per-picture blobs on the frames. The gateway names them `blobs()` (`ImageFile::metadata()` already means string pairs). Survey: 0 of 25 image crates push blobs through the registry yet — adopting them is the per-crate ask (png first: demuxer pushes ICC/Exif/XMP, decoder attaches the tRNS alpha record, encoder reads blobs and the record).
- **Palette alpha.** `Image::has_alpha()` is true for a palette with any non-255 entry; RGBA views expand through `palette_rgba` (transparent → 0, uncovered → 255); RGB / grey views drop alpha without compositing; the ladder ranks alpha-capable rungs first for such a source; `crop` keeps the record. A gateway-written PNG comes back opaque until `oxideav-png`'s encoder reads the record.
- **Route-depth invariant (pixfmt).** No conversion route narrows an intermediate below `min(src, dst)` bits per channel, drops alpha both endpoints have, or pivots through a palette; the all-pairs audit is a permanent test at zero. Deep grey ↔ RGB48 / RGBA64 / YUV(A) 10–16-bit / float are direct; 16-bit ramps round-trip exactly, luma within 1 LSB of an f64 reference. Over-range words (a 10-bit plane carrying 1284) are masked, never a panic.
- **Hardware decoders label what they emit.** A VideoToolbox decode frame carries the layout VT produced (negotiated per session), never the demuxer's label; JPEG 4:4:4 / 4:2:2 / 4:4:0 / CMYK sources fall back to the pure-Rust decoder (VT decodes every JPEG at 4:2:0).
- **HEIF-family brands at quality 100.** An HEVC still coded losslessly is written under `heix` (profile beyond Main); consumers accept `heic` and `heix` alike.

### Rulings added in round 477 (2026-10-18)

- **Blob adoption wave, first six crates.** tiff, mjpeg (JPEG still + MJPEG), jpegxl, gif, tga and iff now push ICC / Exif / XMP (tiff also IPTC) through the registry as core 0.1.40 blobs — stream-level from the demuxer (the first picture's), per picture on the frame record (pages / frames may differ) — and their registry encoders write them back with the frame blob overriding the stream blob of the same kind. The standalone `Metadata { icc, exif, xmp }` and the blobs are one source of truth (`Metadata::to_blobs` / `from_blobs` or equivalent). Payload shapes: ICC = the raw profile (APP2 / `iCCP` / tag 34675 chunks reassembled in order), Exif = the TIFF-structured block starting at the byte-order mark (`Exif\0\0` and the HEIF 4-byte offset header stripped), XMP = the packet bytes. Format-native metadata that is not a well-known kind rides as a custom kind named `<crate>-<chunk>` (`gif-comment`, `tga-extension-area`, `tga-developer-area`, `iff-anno` … `iff-dest`, `iff-camg`, `iff-aspect`) — never as a container string pair, because `Muxer` has no metadata hook.
- **Palette-alpha record adoption.** gif (Transparency Index), tga (16/32-bit colour maps) and iff (masking-2 colour key) attach the core palette-alpha record and stay `Pal8`; their encoders map a record back by one documented rule each (gif: first entry with alpha < 128 becomes the transparent index; iff: one transparent entry → transparent colour, several → mask plane; tga: 32-bit map). An encoder that cannot carry alpha refuses a non-opaque `Rgba` by type instead of dropping it silently (iff).
- **`quality` only where the format has a knob.** gif: a colour-table budget (`round(256·q/100)`, only when `max_colors` is absent); tiff: JPEG compression only (1–99 DCT, 100 = lossless SOF3) — it must never switch a lossless save to JPEG; jpegxl: lossless at 100, quantised residual ladder below; tga / iff: undeclared.
- **Multi-page carriers through the registry.** A multi-page TIFF is one frame per page on one stream, pages' blobs on their frames; the muxer writes mixed-geometry pages in write order. A multi-page file is not a timed sequence (shape ruling pending).
- **JPEG marker order.** Writers emit `SOI, APP1 Exif | APP0 JFIF, APP1 XMP, APP2 ICC chunks (≤ 255 × 65 519), other segments`; the Exif-first slot means a JFIF-and-Exif file is written Exif-first unless `jfif=always`; oversize payloads are typed refusals (Extended XMP awaits the docs).
- **One-call opener (`oxideav-io`).** `RgbaImage` carries the resolved blobs (frame over stream) and composites palette alpha; `Opened` does not carry metadata of its own. Restrictions and strip rules on `OpenOptions` are handed to the gateway unchanged; `ImageError::Restricted` maps to a typed io error.
- **`convert` defaults.** The CLI picks the codec through `resolve_target` (the requested name), applies `-quality` only when the encoder's schema declares it, carries source blobs by default (`-strip` withholds them), writes `.avif` at quality 60 because the avif encoder's own default is lossless, and codes packed-RGB JPEG as 4:2:0 below quality 90 and 4:4:4 from 90.
- **VVC on the registry.** h266's decoder streams Annex B or `vvcC` length-prefixed packets with POC output order; its encoder declares 8/10-bit 4:0:0–4:4:4 and hands a `vvcC` record as extradata under `format=vvcc`, mirroring h264's `avcC` and h265's `hvcC`.
- **HEIF writer truthfulness.** `miaf` and the Annex A profile brands are claimed only after a header-only probe of the written layout satisfies them; padding and caller crops fold into one exact `clap`, companions (thumbnail / depth / gain map) carry the orientation only; re-muxing keeps items byte for byte.

### Rulings added in round 478 (2026-10-21)

- **Execution budget through the gateway.** `OpenOptions` / `SaveOptions` carry an `ExecutionContext` (`with_execution_context`, `with_threads`, `serial()`; default `auto()`); the gateway calls `set_execution_context` on every decoder / encoder before the first packet or frame and also forwards the budget as the `threads` option where a schema declares one. A caller-set `threads` option is the budget when none is explicit. Consumers (`convert`, io) forward their thread flag here instead of per-format options.
- **Ladder order.** Candidates rank by colour-model distance first (source model → other additive model → CMYK → palette rung → grey), then bit tier, then real transparency, chroma fidelity and packing. Transparency is decided by scanning the samples and the palette record (`Image::is_opaque`), so an all-opaque `Rgba` is offered `Rgb24` before itself; a translucent one keeps `Rgba` first.
- **Decoder labels over container claims.** `Decoder::output_pixel_format` returning `Some` is fact: the gateway labels the opened image with it, and an unlabelled stream still opens when the decoder knows its output. Filters label their registry ports the same way.
- **Blobs replace at both levels.** `SaveOptions::blobs` drops every kind it sets from the frame records handed to the encoder as well as from the stream; strip rules apply at both levels too.
- **Registry support survey.** `support(ctx)` / `can_open` / `codec_only_formats` report what the registered set can actually open; a container that registers a codec without a demuxer is "codec-only". None of the 25 image crates is codec-only; the umbrella asserts the list stays empty.
- **Core additions (0.1.40 line, no bump).** Twelve packed 16-bit (`Rgb555Le/Be`, `Bgr555Le/Be`, `Rgb565Le/Be`, `Bgr565Le/Be`; name = components MSB-down, suffix = byte order, the 5-5-5 top bit is padding, never alpha) and padded 32-bit (`Rgbx`, `Bgrx`, `Xrgb`, `Xbgr`; `X` = padding) labels for tga / bmp / pixfmt to adopt; `Muxer::set_metadata(&[(String, String)])` + `carries_metadata_key` as the container string-pair hook (called before `write_header`; `gif-comment`, tga author / comment and iff NAME / AUTH / ANNO move there in their next seats, with one key vocabulary to settle in the gateway — tga says `author`, iff says `artist`); `CodecCapabilities::embedded_blob_kinds` (empty = undeclared → the gateway's `PassThrough`; populated = `Declared`, a promise both ways); the `<producer>-<chunk>` blob naming rule is now in core's `blob` docs with `BlobKind::format_native` / `producer` / `follows_naming_rule` — per-format constants deliberately stay out of core.
- **Frame contract for filters.** A filter gates layouts by type (`Unsupported` names the layout), validates planes (`InvalidData`), strips side-channel records before the kernel and re-attaches them by one rule afterwards; geometry runs natively on every byte-addressable layout, pointwise filters take `Pal8` through the palette and packed RGB through an 8-bit hop; a deep input on a filter without a deep path is a typed refusal, never a silent narrowing.
- **AVIF encoder defaults.** Framework quality defaults to 60 (the lossless default wrote 12 MP as 20 MB); pictures above 4 MP are coded as a 512-px grid under the thread budget (AV1 encoder state scales with coded-item area); `params.blobs` are written; `prem` is carried; a reader's 100-box `ipco` cap means the heif writer should share one `av1C` across identical items (follow-up) rather than every writer capping its tile count.
- **HEIF sequence metadata.** Whole-sequence Exif / XMP are items of the master track's `MetaBox`; per-picture metadata is a timed `Exif` / `metx` track linked with `cdsc`; sequence files are laid out `ftyp`, `meta`, `moov`, `mdat`. Through the registry the demuxer surfaces them as stream blobs, `exif` / `xmp` data streams and per-frame blobs on the composed stream, and the muxer takes every form back. `tili` is written only on request (`tiling=tili`) until a third-party reader opens the 2026 item type; an item's `iloc` extents are bounded by their source.

### Rulings added in round 479 (2026-10-22)

- **Packed 16-bit words: widen by replication, narrow by truncation.** `oxideav-pixfmt` widens 5/6-bit components to 8 by bit replication (`(v << 3) | (v >> 2)`, `(v << 2) | (v >> 4)`) and narrows 8 → 5/6 by truncation (`v >> 3`, `v >> 2`); the 5-5-5 top bit and the padding byte of `Rgbx`-family layouts are written 0 and never read; a relayout between two packed words is byte-identical to the staging path. Core's variant docs are silent on the rounding rule — this is the fleet convention until core rules otherwise (ask filed as a docs follow-up). Producers that hold a 16-bit or padded buffer (tga, bmp) emit the matching label and let pixfmt expand; the gateway ladder treats the twelve as native layouts.
- **Property pools in HEIF-family writers.** An `ipco` holds every distinct property box once, keyed by its serialized bytes — decoder configurations included; items index the shared entry. A master and its alpha with different parameter-set ids keep separate `hvcC`s because the bytes differ, not by rule. Reader limits to design against are the 100-child `ipco` and the 1 000-item `iloc` / stream ceilings; an AVIF grid policy should be set by those ceilings, not by a per-writer tile cap (`AUTO_GRID_MAX_TILES` goes once heif 0.0.14 is the floor).
- **No degenerate items.** A writer refuses an empty coded / metadata / tone-map / tiled body at write time (a 0-length `iloc` extent means "to the end of the source", 14496-12 §8.11.3.2.4.3), a grid outside 1..=256 rows / columns or with a zero canvas, and an overlay without inputs. The cover-alias placeholder is the one carve-out.
- **String metadata carriage is spec-defined or nothing.** HEIF sequences take `Muxer::set_metadata` keys `copyright` / `copyright:<lang>` as `moov`/`udta`/`cprt` (and track-level `cprt`, 14496-12 §8.10.2); no free-form key vocabulary is invented for a container that defines none. The demuxer reports what it finds under the same keys (`track:<id>:copyright[:<lang>]` for a track).
- **VUI bounds are declarations, not decoding inputs.** An H.265 `bitstream_restriction` block whose values break their §E.3.1 bounds is carried as coded and reported (`BitstreamRestriction::range_violation` / `is_conformant`), never a refusal: §E.1 says VUI parameters are not required for constructing the samples. A non-base SPS that arrives before its VPS is parked until the VPS activates (§7.4.2.4.2), which is how `lhvC` arrays are ordered in the conformance suite.
- **Encoder memory is a window.** A still encoder keeps the resident set at the window its stages need (row-window elections, banded apply, lazily materialised per-block grids, source views over the picture) rather than a copy of the picture per stage; the floor that cannot be windowed (frame recon before the post-filter chain, committed trees until the last re-emission, one picture of tile state across workers) is stated in the crate README with numbers. Bytes must stay identical at every worker budget.
- **CLI filter planning on declared layouts.** `convert` pairs every op with its typed filter and inserts one conversion only where `accepted_pixel_formats` refuses the current layout; the sink is picked from the chain's output label. 16-bit stays 16-bit through geometry ops, a palette source keeps its palette through pointwise ops. Gateway side channels take the caller's `ExecutionContext`; a CLI never pins an encoder's default quality (it reads the schema).

## Rollout

1. Document (this file) + umbrella README section.
2. Layer 1 in waves of five crates, one seat per crate, old functions
   kept as `#[deprecated]` thin wrappers for one release so in-workspace
   consumers migrate without a cascade:
   - wave 1: png, mjpeg, heif, avif, webp (the production-HEIF path) — done 2026-10-04
   - wave 2: gif, tiff, bmp, qoi, tga — done 2026-10-04
   - wave 3: pcx, pbm, farbfeld, wbmp, hdr — done 2026-10-04
   - wave 4: openexr, dds, ico, pict, icer — done 2026-10-04
   - wave 5: jpeg2000, jpegxs, jpegxl, iff/ilbm, svg (core made optional)
3. Bootstrap `oxideav-image` (new repo per the new-crate rules) after
   wave 1, so its first tests run against conforming crates; migrate
   `oxideav-io` / cli-convert / render onto it.
4. Umbrella README: an "Image formats" section pointing here; per-crate
   rows carry a contract badge once conformant.

## Checklist for a new image-format crate

- [ ] `oxideav-core` optional behind default-on `registry`; builds and
      tests with `--no-default-features` on CI
- [ ] root: `probe`, `info`, `decode`, `decode_with`, `decode_rgb8`,
      `decode_rgba8`, `decode_from`, `encode`, `encode_rgb8`,
      `encode_rgba8`, `encode_to`, `XxxImage`, `RgbImage`, `RgbaImage`,
      `PixelFormat` alias, `ImageInfo`, `EncodeOptions`,
      `DecodeOptions`, `XxxError` + `Error` alias
- [ ] `decode_all` / `encode_all` if the format has multiple images
- [ ] `Cargo.toml` `exclude = ["/tests", "/fuzz"]`
- [ ] `XxxImage::{to_rgb8, to_rgba8, into_raw, from_rgb8, from_rgba8}`
- [ ] with `registry`: `register`, `make_decoder`, `make_encoder`,
      frame conversions; the registry path calls the standalone fns
- [ ] native layouts decoded, `color` + `metadata` filled, encoder
      refuses unsupported layouts with `Error::Unsupported`
- [ ] lossless round-trip test; fuzz on `probe` / `info` / `decode`;
      hostile inputs never panic
- [ ] `#[non_exhaustive]` + constructors on public records; plumbing
      hidden
- [ ] README in the contract's section order
