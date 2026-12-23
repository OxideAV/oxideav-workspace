// Planar YUV → RGB for every subsampling and bit depth.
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

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    let place = vec3<f32>(in.viewport, 1.0);
    let shown = vec2<f32>(dot(uni.to_u.xyz, place), dot(uni.to_v.xyz, place));
    let uv = uni.crop.xy + shown * uni.crop.zw;
    let chroma_uv = uv * uni.chroma_scale.xy;
    let yuv = vec4<f32>(
        textureSample(y_tex, samp, uv).r,
        textureSample(u_tex, samp, chroma_uv).r,
        textureSample(v_tex, samp, chroma_uv).r,
        1.0,
    );
    // Bars: outside the shown part → opaque black.
    if (any(shown < vec2<f32>(0.0)) || any(shown > vec2<f32>(1.0))) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    return vec4<f32>(dot(uni.to_r, yuv), dot(uni.to_g, yuv), dot(uni.to_b, yuv), 1.0);
}
