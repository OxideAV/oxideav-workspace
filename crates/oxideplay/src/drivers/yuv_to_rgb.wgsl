// Planar and two-plane YUV → RGB for every subsampling and bit depth.
//
// The three planes are separate single-channel textures at their own
// size; `textureSample` with linear filtering handles the chroma
// upsampling. The range, matrix and bit depth are folded into one 3×4
// matrix on the CPU (see `yuv_color.rs`), so the shader has no
// per-format branches.
//
// The fragment stage maps its place in the window back to the picture
// with one affine map that holds the letterbox, the pixel aspect ratio
// and the display orientation (see `placement.rs`), and paints whatever
// falls outside the shown part of the picture black.

struct Uniforms {
    // Rows of the (x, y, 1) → u / v map from the window (0..1, y down) to
    // the shown part of the picture (0..1, y down).
    to_u: vec4<f32>,
    to_v: vec4<f32>,
    // Shown part of the picture (the clean aperture), as shares of it:
    // .xy = top-left corner, .zw = size.
    crop: vec4<f32>,
    // chroma_scale.xy = share of the chroma planes the picture covers:
    //   below 1 when an odd luma size rounds the chroma grid up.
    chroma_scale: vec4<f32>,
    // Rows of the (y, cb, cr, 1) → R / G / B matrix.
    to_r: vec4<f32>,
    to_g: vec4<f32>,
    to_b: vec4<f32>,
    // Rows of the linear-light matrix to BT.709 primaries (.xyz).
    gamut_r: vec4<f32>,
    gamut_g: vec4<f32>,
    gamut_b: vec4<f32>,
    // .x = curve (`tone_map::Curve`), .y = light where the roll-off
    // starts, .z / .w = PQ signal of the picture's peak / of SDR white.
    // Light is in units of SDR white.
    tone: vec4<f32>,
}

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var u_tex: texture_2d<f32>;
@group(0) @binding(2) var v_tex: texture_2d<f32>;
@group(0) @binding(3) var samp:  sampler;
@group(0) @binding(4) var<uniform> uni: Uniforms;

struct VsOut {
    @builtin(position) pos:      vec4<f32>,
    @location(0)       viewport: vec2<f32>,  // 0..1 over the window
}

// Full-screen triangle — three vertices covering the clip-space
// square. Vertex index 0 → (-1,+1), 1 → (+3,+1), 2 → (-1,-3).
// Viewport-space UVs are (0,0)..(2,2); fragments outside (0..1) get
// clipped naturally by the window.
@vertex
fn vs(@builtin(vertex_index) i: u32) -> VsOut {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var o: VsOut;
    o.pos      = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    o.viewport = vec2<f32>(x, y);
    return o;
}

// SDR white in cd/m² (BT.2408), and the two scales in units of it.
const WHITE: f32 = 203.0;
const PQ_TOP: f32 = 10000.0 / WHITE;
const HLG_TOP: f32 = 1000.0 / WHITE;

// PQ (BT.2100 Table 4).
const M1: f32 = 0.1593017578125;
const M2: f32 = 78.84375;
const C1: f32 = 0.8359375;
const C2: f32 = 18.8515625;
const C3: f32 = 18.6875;

fn pq_light(signal: vec3<f32>) -> vec3<f32> {
    let e = pow(signal, vec3<f32>(1.0 / M2));
    let y = max(e - C1, vec3<f32>(0.0)) / (C2 - C3 * e);
    return PQ_TOP * pow(y, vec3<f32>(1.0 / M1));
}

fn pq_signal(light: f32) -> f32 {
    let y = pow(light / PQ_TOP, M1);
    return pow((C1 + C2 * y) / (1.0 + C3 * y), M2);
}

// HLG (BT.2100 Table 5): inverse OETF, then the OOTF of a 1000 cd/m²
// display.
fn hlg_light(signal: vec3<f32>) -> vec3<f32> {
    const A: f32 = 0.17883277;
    const B: f32 = 0.28466892;
    const C: f32 = 0.55991073;
    let scene = select(
        (exp((signal - C) / A) + B) / 12.0,
        signal * signal / 3.0,
        signal <= vec3<f32>(0.5),
    );
    let y = dot(scene, vec3<f32>(0.2627, 0.6780, 0.0593));
    return HLG_TOP * pow(max(y, 1e-9), 0.2) * scene;
}

// BT.2390 EETF, for a light above the knee.
fn roll_off(light: f32) -> f32 {
    let peak = uni.tone.z;
    let max_lum = uni.tone.w / peak;
    let ks = 1.5 * max_lum - 0.5;
    let t = (min(pq_signal(light) / peak, 1.0) - ks) / (1.0 - ks);
    let t2 = t * t;
    let t3 = t2 * t;
    let e = (2.0 * t3 - 3.0 * t2 + 1.0) * ks
        + (t3 - 2.0 * t2 + t) * (1.0 - ks)
        + (3.0 * t2 - 2.0 * t3) * max_lum;
    return pq_light(vec3<f32>(e * peak)).x;
}

// R'G'B' of the stream → R'G'B' of an SDR BT.709 display. The steps and
// their sources are in `tone_map.rs`.
fn to_display(rgb: vec3<f32>) -> vec3<f32> {
    let signal = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    var light: vec3<f32>;
    if (uni.tone.x == 1.0) {
        light = pow(signal, vec3<f32>(2.4));
    } else if (uni.tone.x == 2.0) {
        light = pq_light(signal);
    } else {
        light = hlg_light(signal);
    }
    light = max(
        vec3<f32>(
            dot(uni.gamut_r.xyz, light),
            dot(uni.gamut_g.xyz, light),
            dot(uni.gamut_b.xyz, light),
        ),
        vec3<f32>(0.0),
    );
    let top = max(light.r, max(light.g, light.b));
    if (top > uni.tone.y) {
        light *= roll_off(top) / top;
    }
    return pow(min(light, vec3<f32>(1.0)), vec3<f32>(1.0 / 2.4));
}

// SDR BT.709 is what the display expects already. This has its own entry
// point, not a branch: software rasterizers run both sides of one.
@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    return vec4<f32>(picture(in.viewport), 1.0);
}

@fragment
fn fs_tone_mapped(in: VsOut) -> @location(0) vec4<f32> {
    return vec4<f32>(to_display(picture(in.viewport)), 1.0);
}

// The same two for a picture in two textures: luma in `y_tex`, chroma as
// (Cb, Cr) pairs in the red and green channels of `u_tex` (`v_tex` is
// bound but not read).
@fragment
fn fs_biplanar(in: VsOut) -> @location(0) vec4<f32> {
    return vec4<f32>(picture_biplanar(in.viewport), 1.0);
}

@fragment
fn fs_biplanar_tone_mapped(in: VsOut) -> @location(0) vec4<f32> {
    return vec4<f32>(to_display(picture_biplanar(in.viewport)), 1.0);
}

fn picture_biplanar(viewport: vec2<f32>) -> vec3<f32> {
    let place = vec3<f32>(viewport, 1.0);
    let shown = vec2<f32>(dot(uni.to_u.xyz, place), dot(uni.to_v.xyz, place));
    let uv = uni.crop.xy + shown * uni.crop.zw;
    let chroma_uv = uv * uni.chroma_scale.xy;
    let yuv = vec4<f32>(
        textureSample(y_tex, samp, uv).r,
        textureSample(u_tex, samp, chroma_uv).rg,
        1.0,
    );
    if (any(shown < vec2<f32>(0.0)) || any(shown > vec2<f32>(1.0))) {
        return vec3<f32>(0.0);
    }
    return vec3<f32>(dot(uni.to_r, yuv), dot(uni.to_g, yuv), dot(uni.to_b, yuv));
}

// R'G'B' of the stream at a place in the window.
fn picture(viewport: vec2<f32>) -> vec3<f32> {
    let place = vec3<f32>(viewport, 1.0);
    let shown = vec2<f32>(dot(uni.to_u.xyz, place), dot(uni.to_v.xyz, place));
    let uv = uni.crop.xy + shown * uni.crop.zw;
    let chroma_uv = uv * uni.chroma_scale.xy;
    let yuv = vec4<f32>(
        textureSample(y_tex, samp, uv).r,
        textureSample(u_tex, samp, chroma_uv).r,
        textureSample(v_tex, samp, chroma_uv).r,
        1.0,
    );
    // Bars: outside the shown part → black.
    if (any(shown < vec2<f32>(0.0)) || any(shown > vec2<f32>(1.0))) {
        return vec3<f32>(0.0);
    }
    return vec3<f32>(dot(uni.to_r, yuv), dot(uni.to_g, yuv), dot(uni.to_b, yuv));
}
